use axum::{
    body::Body,
    extract::{FromRequest, Request, State},
    http::{Response, StatusCode},
    response::IntoResponse,
};
use core::str;
use futures::future::join_all;
use log::{debug, error, warn};
use serde::de::DeserializeOwned;
use serde_json::json;
use std::sync::Arc;
use std::time::SystemTime;
use thiserror::Error;

use crate::{
    commons::{ImageFormat, ProcessImageRequest},
    image_processor,
    routes::metric::FILES_EXCEEDING_MAX_ALLOWED_SIZE,
    AppState,
};

use super::metric::{FETCH_DURATION, INPUT_SIZE, OUTPUT_SIZE};

// The following response headers are determined by Dali as it formats the image dowloaded from the provided source.
// Thus the length and type of the resulted image might be different compared to what the storage engine has returned.
// To match different variations regarding the case (lower/upper) they're specified in lowercase here and we convert
// to lower the other ones that we compare with.
const HEADERS_DETERMINED_BY_DALI: [&str; 2] = ["content-type", "content-length"];

pub struct ProcessImageRequestExtractor<T>(pub T);

impl<S, T> FromRequest<S> for ProcessImageRequestExtractor<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Send,
{
    type Rejection = (StatusCode, String);

    async fn from_request(req: Request, _state: &S) -> Result<Self, Self::Rejection> {
        let query = req.uri().query();
        if let Some(query) = query {
            let extracted_params = serde_qs::from_str(query);
            if extracted_params.is_ok() {
                Ok(Self(extracted_params.unwrap()))
            } else {
                Err((
                    StatusCode::BAD_REQUEST,
                    format!("the provided parameters within the query string aren't valid"),
                ))
            }
        } else {
            Err((
                StatusCode::BAD_REQUEST,
                format!("the provided parameters within the query string aren't valid"),
            ))
        }
    }
}

#[derive(Error, Debug)]
pub enum ImageProcessingError {
    #[error("the provded resource uri is not valid: `{0}`")]
    InvalidResourceUriProvided(String),
    #[error("the download of the image timed out")]
    ImageDownloadTimedOut,
    #[error("received error response `{0}` while attempting to download the image `{1}`")]
    ClientReturnedErrorStatusCode(u16, String),
    #[error("the download of the image has failed")]
    ImageDownloadFailed,
    #[error("failed to join the thread that was doing the processing")]
    ProcessingWorkerJoinError,
    #[error("the image processing with libvips has failed")]
    LibvipsProcessingFailed(libvips::error::Error),
    #[error("the image exceeds the allowed size")]
    FileSizeExceeded(u32),
}

impl ImageProcessingError {
    #[cfg(any(feature = "opentelemetry", test))]
    pub(crate) fn otel_error_type(&self) -> String {
        match self {
            Self::InvalidResourceUriProvided(_) => "invalid_resource_uri".to_owned(),
            Self::ImageDownloadTimedOut => "timeout".to_owned(),
            Self::ClientReturnedErrorStatusCode(status, _) => status.to_string(),
            Self::ImageDownloadFailed => "image_download_failed".to_owned(),
            Self::ProcessingWorkerJoinError => "processing_worker_join_error".to_owned(),
            Self::LibvipsProcessingFailed(_) => "libvips_processing_failed".to_owned(),
            Self::FileSizeExceeded(_) => "file_size_exceeded".to_owned(),
        }
    }

    /// A span status description that never includes the resource URI, object key or any
    /// other request-derived data (signed URLs carry credentials in their query string).
    #[cfg(any(feature = "opentelemetry", test))]
    pub(crate) fn otel_status_description(&self) -> String {
        match self {
            Self::InvalidResourceUriProvided(_) => {
                "the provided resource uri is not valid".to_owned()
            }
            Self::ImageDownloadTimedOut => "the download of the image timed out".to_owned(),
            Self::ClientReturnedErrorStatusCode(status, _) => {
                format!("received error response {status} while attempting to download the image")
            }
            Self::ImageDownloadFailed => "the download of the image has failed".to_owned(),
            Self::ProcessingWorkerJoinError => {
                "failed to join the thread that was doing the processing".to_owned()
            }
            Self::LibvipsProcessingFailed(_) => {
                "the image processing with libvips has failed".to_owned()
            }
            Self::FileSizeExceeded(_) => "the image exceeds the allowed size".to_owned(),
        }
    }
}

#[cfg(test)]
mod error_tests {
    use super::ImageProcessingError;

    const SIGNED_URI: &str = "https://example.com/image?signature=secret";

    #[test]
    fn otel_error_type_does_not_include_resource_uri() {
        let error = ImageProcessingError::ClientReturnedErrorStatusCode(403, SIGNED_URI.to_owned());

        assert_eq!(error.otel_error_type(), "403");
    }

    #[test]
    fn otel_status_description_does_not_include_resource_uri() {
        let errors = [
            ImageProcessingError::ClientReturnedErrorStatusCode(403, SIGNED_URI.to_owned()),
            ImageProcessingError::InvalidResourceUriProvided(SIGNED_URI.to_owned()),
        ];

        for error in errors {
            let description = error.otel_status_description();
            assert!(
                !description.contains("example.com") && !description.contains("signature"),
                "status description leaks the resource uri: {description}"
            );
        }

        assert_eq!(
            ImageProcessingError::ClientReturnedErrorStatusCode(403, SIGNED_URI.to_owned())
                .otel_status_description(),
            "received error response 403 while attempting to download the image"
        );
    }
}

impl IntoResponse for ImageProcessingError {
    fn into_response(self) -> axum::response::Response {
        error!(
            "failed to download the image that requires processing. error: {}",
            self
        );

        let (status, message) = match self {
            ImageProcessingError::ClientReturnedErrorStatusCode(status, resource) => (
                StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
                format!("Received status code '{}' while attemtping to download the image that has to be processed: '{}'", status, resource),
            ),
            ImageProcessingError::LibvipsProcessingFailed(libvips::error::Error::InitializationError(_)) => (
                StatusCode::BAD_REQUEST,
                String::from("The image that was requested to be processed cannot be opened."),
            ),
            ImageProcessingError::ImageDownloadTimedOut => (
                StatusCode::BAD_REQUEST,
                String::from("Downloading the image requested to be processed timed out."),
            ),
            ImageProcessingError::InvalidResourceUriProvided(resource_uri) => (
                StatusCode::BAD_REQUEST,
                format!("The provided resource URI is not valid: '{}'", resource_uri)
            ),
            ImageProcessingError::FileSizeExceeded(max_allowed_size) => {
                FILES_EXCEEDING_MAX_ALLOWED_SIZE.inc();
                (
                StatusCode::BAD_REQUEST,
                format!("The image exceeds the allowed size of {max_allowed_size} bytes. Please ensure the file size is within the permissible limit or adjust the configuration."),
            )},
            _ => (
                StatusCode::INTERNAL_SERVER_ERROR,
                String::from("Something went wrong on our side."),
            ),
        };
        let body = json!({ "error": message }).to_string();
        Response::builder()
            .status(status)
            .header("Content-Type", "application/json")
            .body(body.into())
            .unwrap()
    }
}

pub async fn process_image(
    State(AppState {
        vips_app,
        image_provider,
        config,
        watermark_cache,
    }): State<AppState>,
    ProcessImageRequestExtractor(params): ProcessImageRequestExtractor<ProcessImageRequest>,
) -> Result<Response<Body>, ImageProcessingError> {
    let now = SystemTime::now();
    let main_img = image_provider
        .get_file(&params.image_address, &config)
        .await?;
    let mut total_input_size = main_img.bytes.len();

    let watermarks_futures = params.watermarks.iter().map(|wm| {
        let cache = watermark_cache.clone();
        let provider = image_provider.clone();
        let cfg = config.clone();
        let address = wm.image_address.clone();
        async move {
            // Check cache first
            if let Some(cached) = cache.get(&address).await {
                debug!("watermark cache hit for address: {}", address);
                return Ok(cached);
            }
            debug!("watermark cache miss for address: {}", address);
            // Cache miss — download
            let result = provider.get_file(&address, &cfg).await?;
            let bytes = Arc::new(result.bytes);
            // Store in cache
            cache.insert(address, Arc::clone(&bytes)).await;
            Ok::<Arc<Vec<u8>>, ImageProcessingError>(bytes)
        }
    });
    let watermarks: Vec<Arc<Vec<u8>>> = join_all(watermarks_futures)
        .await
        .into_iter()
        .filter(|r| {
            if r.is_err() {
                warn!(
                    "failed to download watermark with error {}",
                    r.as_ref().err().unwrap()
                );
            }
            r.is_ok()
        })
        .map(|r| {
            let watermark_bytes = r.unwrap();
            total_input_size += watermark_bytes.len();
            watermark_bytes
        })
        .collect();

    if let Ok(elapsed) = now.elapsed() {
        let duration =
            (elapsed.as_secs() as f64) + f64::from(elapsed.subsec_nanos()) / 1_000_000_000_f64;
        FETCH_DURATION.success.observe(duration);
    }

    let format = params.format;

    // processing the image is a blocking operation and originally I've use the tokio::spawn_blocking option to process the image.
    // it was decently performing, but I've benchmarked rayon as well and the performance improved a lot in terms of
    // response time and memory used
    let (send, recv) = tokio::sync::oneshot::channel();
    rayon::spawn(move || {
        let image = image_processor::process_image(main_img.bytes, watermarks, params);
        let _ = send.send(image);
    });
    let processed_image = recv.await.map_err(|e| {
        let error_message = format!("failed to join the thread which process the image. error: {}", e);
        error!("{}", error_message);
        ImageProcessingError::ProcessingWorkerJoinError
    })?
    .map_err(|e| {
        let error_message = format!("the image processing has failed for the resource with the error: {}. libvips raw error is: {}",
            e, vips_app.error_buffer().unwrap_or("").replace("\n", ". "));
        error!("{}", error_message);
        ImageProcessingError::LibvipsProcessingFailed(e)
    })?;

    log_size_metrics(&format, total_input_size, processed_image.len());

    let mut response_builder = Response::builder().status(StatusCode::OK);
    for (key, value) in main_img.response_headers.into_iter() {
        if !HEADERS_DETERMINED_BY_DALI.contains(&key.to_lowercase().as_str()) {
            response_builder = response_builder.header(key, value);
        }
    }

    Ok(response_builder
        .header("Content-Type", format!("image/{}", format))
        .body(Body::from(processed_image))
        .unwrap())
}

fn log_size_metrics(format: &ImageFormat, input_size: usize, response_length: usize) {
    match format {
        ImageFormat::Jpeg => {
            INPUT_SIZE.jpeg.observe(input_size as f64);
            OUTPUT_SIZE.jpeg.observe(response_length as f64);
        }
        ImageFormat::Heic => {
            INPUT_SIZE.heic.observe(input_size as f64);
            OUTPUT_SIZE.heic.observe(response_length as f64);
        }
        ImageFormat::Webp => {
            INPUT_SIZE.webp.observe(input_size as f64);
            OUTPUT_SIZE.webp.observe(response_length as f64);
        }
        ImageFormat::Png => {
            INPUT_SIZE.png.observe(input_size as f64);
            OUTPUT_SIZE.png.observe(response_length as f64);
        }
    }
}
