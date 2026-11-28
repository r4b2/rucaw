use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("{0}")]
    InvalidArgument(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{context}: {} (0x{:08X})", .source.message(), .source.code().0 as u32)]
    Windows {
        context: String,
        #[source]
        source: windows::core::Error,
    },
}

pub type Result<T> = std::result::Result<T, Error>;
