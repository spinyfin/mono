//! Client-side building blocks for `boss capture`:
//! - `source`: pin a pushed commit or encode a frozen jj working-copy snapshot.
//! - `download`: confined, verified, atomic artifact downloads.
//! - `local`: explicit `--local` runner installation verification and execution.

pub mod download;
pub mod local;
pub mod source;

pub const EXIT_INVALID: u8 = 2;
pub const EXIT_SOURCE: u8 = 3;
pub const EXIT_BUILD: u8 = 4;
pub const EXIT_CAPTURE: u8 = 5;
pub const EXIT_UNAVAILABLE: u8 = 6;
pub const EXIT_CONFIG: u8 = 7;
pub const EXIT_INCOMPLETE: u8 = 8;
pub const EXIT_CANCELLED: u8 = 130;

#[derive(Debug)]
pub enum CaptureError {
    Exit { code: u8, message: String },
    Internal(anyhow::Error),
}

impl CaptureError {
    pub fn internal(err: impl Into<anyhow::Error>) -> Self {
        Self::Internal(err.into())
    }
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exit { message, .. } => f.write_str(message),
            Self::Internal(err) => write!(f, "{err:#}"),
        }
    }
}

impl std::error::Error for CaptureError {}

pub fn fail(code: u8, message: impl Into<String>) -> CaptureError {
    CaptureError::Exit {
        code,
        message: message.into(),
    }
}
