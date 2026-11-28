use thiserror::Error;

/// Errors returned by this crate.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    /// A caller-supplied value was rejected before reaching Windows (range, format, COM apartment).
    #[error("{0}")]
    InvalidArgument(String),
    /// A Windows API call failed. `source` carries the Windows message; the HRESULT is repeated
    /// here in hex for searching.
    #[error("{context} (0x{:08X})", .source.code().0 as u32)]
    Windows {
        context: String,
        #[source]
        source: windows::core::Error,
    },
}

/// `Result` with this crate's [`Error`](enum@Error).
pub type Result<T> = std::result::Result<T, Error>;
