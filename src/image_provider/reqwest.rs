#[cfg(feature = "reqwest")]
pub mod client {
    use std::io::Write;
    use std::time::Duration;

    use async_trait::async_trait;
    use futures::TryStreamExt;
    use log::error;
    use reqwest::{Client, Url};

    #[cfg(feature = "opentelemetry")]
    use opentelemetry::{
        trace::{FutureExt, TraceContextExt},
        KeyValue,
    };

    use crate::commons::config::Configuration;
    #[cfg(feature = "opentelemetry")]
    use crate::commons::open_telemetry;
    use crate::image_provider::ImageProcessingError::{
        ClientReturnedErrorStatusCode, FileSizeExceeded, ImageDownloadFailed,
        ImageDownloadTimedOut, InvalidResourceUriProvided,
    };
    use crate::image_provider::{initial_buffer_capacity, ImageProvider, ImageResponse};
    use crate::routes::image::ImageProcessingError;

    pub struct ReqwestImageProvider {
        client: Client,
    }

    impl ReqwestImageProvider {
        pub async fn new(config: &Configuration) -> ReqwestImageProvider {
            let reqwest_client = Client::builder()
                .timeout(Duration::from_millis(
                    config.reqwest_timeout_millis.unwrap_or(2_000),
                ))
                .connect_timeout(Duration::from_millis(
                    config.reqwest_connection_timeout_millis.unwrap_or(2_000),
                ))
                .pool_max_idle_per_host(config.reqwest_pool_max_idle_per_host.unwrap_or(512))
                .pool_idle_timeout(Duration::from_millis(
                    config.reqwest_pool_idle_timeout_millis.unwrap_or(90_000),
                ))
                .build();
            match reqwest_client {
                Ok(c) => ReqwestImageProvider { client: c },
                Err(e) => {
                    error!(
                        "failed to instantiate the 'reqwest' client with the error: {}",
                        e
                    );
                    panic!()
                }
            }
        }
    }

    #[async_trait]
    impl ImageProvider for ReqwestImageProvider {
        async fn get_file(
            &self,
            resource: &str,
            config: &Configuration,
        ) -> Result<ImageResponse, ImageProcessingError> {
            let url = Url::parse(resource).map_err(|_| {
                error!(
                    "the provided resource uri is not a valid http url: '{}'",
                    resource
                );
                InvalidResourceUriProvided(String::from(resource))
            })?;

            let request = self.client.get(url.clone()).build().map_err(|error| {
                error!("failed to build the image download request: {error}");
                ImageDownloadFailed
            })?;

            #[cfg(feature = "opentelemetry")]
            let fetch_context = open_telemetry::start_client_span(
                "GET".to_owned(),
                vec![
                    KeyValue::new("http.request.method", "GET"),
                    KeyValue::new(
                        "server.address",
                        url.host_str().unwrap_or_default().to_owned(),
                    ),
                    KeyValue::new("url.scheme", url.scheme().to_owned()),
                ],
            );

            #[cfg(feature = "opentelemetry")]
            let mut request = request;
            #[cfg(feature = "opentelemetry")]
            open_telemetry::inject_http_context(&fetch_context, request.headers_mut());

            let download = async {
                let response = self.client.execute(request).await.map_err(|e| {
                    if e.is_timeout() {
                        error!(
                            "request for downloading the image '{}' timed out. error: {}",
                            resource, e
                        );
                        ImageDownloadTimedOut
                    } else {
                        error!("error downloading the image: '{}'. error: {}", resource, e);
                        ImageDownloadFailed
                    }
                })?;

                let status = response.status();
                #[cfg(feature = "opentelemetry")]
                fetch_context.span().set_attribute(KeyValue::new(
                    "http.response.status_code",
                    i64::from(status.as_u16()),
                ));

                let headers = response
                    .headers()
                    .into_iter()
                    .map(|header| {
                        (
                            String::from(header.0.as_str()),
                            header.1.as_bytes().to_vec(),
                        )
                    })
                    .collect();
                if status.is_success() {
                    let capacity = initial_buffer_capacity(
                        response.content_length(),
                        config.max_file_size,
                    )
                    .inspect_err(|_| {
                        error!(
                            "the image '{}' declares a size above the maximum allowed size of {:?} bytes",
                            resource, config.max_file_size
                        );
                    })?;
                    let mut stream = response.bytes_stream();
                    let mut total_bytes = 0;
                    let mut binary_payload: Vec<u8> = Vec::with_capacity(capacity);
                    while let Some(bytes) = stream.try_next().await.map_err(|e| {
                        error!(
                            "failed to read the binary payload of the image '{}'. error: {}",
                            resource, e
                        );
                        ImageDownloadFailed
                    })? {
                        if let Some(max_size) = config.max_file_size {
                            total_bytes += bytes.len() as u32;
                            if total_bytes > max_size {
                                error!(
                                    "the downloaded image '{}' exceeds the maximum allowed size of {} bytes",
                                    resource, max_size
                                );
                                return Err(FileSizeExceeded(max_size));
                            }
                        }
                        binary_payload.write_all(&bytes).map_err(|e| {
                            error!(
                                "failed to read the response for the file '{}'. error: '{}'",
                                resource, e
                            );
                            ImageDownloadFailed
                        })?;
                    }
                    Ok(ImageResponse {
                        bytes: binary_payload,
                        response_headers: headers,
                    })
                } else if status.is_client_error() {
                    error!(
                        "the requested image '{}' couldn't be downloaded. received status code: {}",
                        resource, status
                    );
                    Err(ClientReturnedErrorStatusCode(
                        status.as_u16(),
                        String::from(resource),
                    ))
                } else {
                    error!(
                        "failed to download the specified resource. received status code: {}",
                        status.as_str()
                    );
                    Err(ImageDownloadFailed)
                }
            };

            #[cfg(feature = "opentelemetry")]
            let result = download.with_context(fetch_context.clone()).await;
            #[cfg(not(feature = "opentelemetry"))]
            let result = download.await;

            #[cfg(feature = "opentelemetry")]
            {
                let error_type = result
                    .as_ref()
                    .err()
                    .map(ImageProcessingError::otel_error_type);
                let status_description = result
                    .as_ref()
                    .err()
                    .map(ImageProcessingError::otel_status_description);
                open_telemetry::finish_client_span(&fetch_context, error_type, status_description);
            }

            result
        }
    }
}
