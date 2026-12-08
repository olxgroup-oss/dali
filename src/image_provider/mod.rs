use std::collections::HashMap;

use async_trait::async_trait;

#[cfg(feature = "reqwest")]
use crate::image_provider::reqwest::client::ReqwestImageProvider;
use crate::{commons::config::Configuration, routes::image::ImageProcessingError};

#[cfg(feature = "s3")]
use self::s3::s3::S3ImageProvider;

pub mod reqwest;
pub mod s3;

#[cfg(not(any(feature = "reqwest", feature = "s3")))]
compile_error!("only 's3' is available as an extra feature for the image storage service");

pub struct ImageResponse {
    pub bytes: Vec<u8>,
    pub response_headers: HashMap<String, Vec<u8>>,
}

const MAX_PREALLOCATED_BYTES: usize = 16 * 1024 * 1024;

pub(crate) fn initial_buffer_capacity(
    declared_length: Option<u64>,
    max_file_size: Option<u32>,
) -> Result<usize, ImageProcessingError> {
    let declared_length = declared_length.unwrap_or(0);
    if let Some(max_size) = max_file_size {
        if declared_length > u64::from(max_size) {
            return Err(ImageProcessingError::FileSizeExceeded(max_size));
        }
    }
    Ok(usize::try_from(declared_length)
        .unwrap_or(usize::MAX)
        .min(MAX_PREALLOCATED_BYTES))
}

#[async_trait]
pub trait ImageProvider: Send + Sync {
    async fn get_file(
        &self,
        resource: &str,
        config: &Configuration,
    ) -> Result<ImageResponse, ImageProcessingError>;
}

#[allow(unreachable_code)]
pub async fn create_image_provider(config: &Configuration) -> Box<dyn ImageProvider> {
    #[cfg(feature = "s3")]
    {
        return Box::new(S3ImageProvider::new(config).await);
    }

    #[cfg(feature = "reqwest")]
    {
        return Box::new(ReqwestImageProvider::new(config).await);
    }
}

#[cfg(test)]
mod tests {
    use super::{initial_buffer_capacity, MAX_PREALLOCATED_BYTES};
    use crate::routes::image::ImageProcessingError;

    #[test]
    fn uses_the_declared_length_when_it_is_small() {
        assert_eq!(
            initial_buffer_capacity(Some(1_024), Some(4_096)).unwrap(),
            1_024
        );
        assert_eq!(initial_buffer_capacity(None, Some(4_096)).unwrap(), 0);
    }

    #[test]
    fn rejects_a_declared_length_above_the_max_file_size() {
        assert!(matches!(
            initial_buffer_capacity(Some(4_097), Some(4_096)),
            Err(ImageProcessingError::FileSizeExceeded(4_096))
        ));
    }

    #[test]
    fn caps_the_reservation_for_a_huge_declared_length() {
        let one_tebibyte = 1u64 << 40;
        assert_eq!(
            initial_buffer_capacity(Some(one_tebibyte), None).unwrap(),
            MAX_PREALLOCATED_BYTES
        );
        assert_eq!(
            initial_buffer_capacity(Some(u64::from(u32::MAX)), Some(u32::MAX)).unwrap(),
            MAX_PREALLOCATED_BYTES
        );
    }
}
