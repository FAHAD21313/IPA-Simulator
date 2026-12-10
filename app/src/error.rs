use std::fmt;
use std::io;

/// Errors whose display text and exit code are fixed by spec/SPEC.md.
#[derive(Debug)]
pub enum AppError {
    Usage,
    Io { path: String, source: io::Error },
    InvalidZip { path: String },
    NoBundle { path: String },
    UnsupportedBinary { message: String },
    Execution { message: String },
}

impl AppError {
    pub fn exit_code(&self) -> i32 {
        match self {
            AppError::Usage | AppError::Io { .. } => 2,
            AppError::InvalidZip { .. } | AppError::NoBundle { .. } => 3,
            AppError::UnsupportedBinary { .. } => 4,
            AppError::Execution { .. } => 5,
        }
    }

    pub fn unsupported_binary(message: impl Into<String>) -> Self {
        AppError::UnsupportedBinary {
            message: message.into(),
        }
    }

    pub fn execution(message: impl Into<String>) -> Self {
        AppError::Execution {
            message: message.into(),
        }
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AppError::Usage => write!(
                f,
                "usage: ipa-simulator <inspect|run> [--json] [--trace] [--max-calls <n>] [--gui] [--window-smoke] <ipa>"
            ),
            AppError::Io { path, source } => {
                if source.kind() == io::ErrorKind::NotFound {
                    // Deterministic across platforms (Windows' OS text differs).
                    write!(
                        f,
                        "ipa-simulator: {path}: No such file or directory (os error 2)"
                    )
                } else {
                    write!(f, "ipa-simulator: {path}: {source}")
                }
            }
            AppError::InvalidZip { path } => write!(
                f,
                "ipa-simulator: {path}: not a readable IPA package (corrupt ZIP or encrypted variant)"
            ),
            AppError::NoBundle { path } => write!(
                f,
                "ipa-simulator: {path}: no app bundle (Payload/*.app) with Info.plist and executable found"
            ),
            AppError::UnsupportedBinary { message } => write!(f, "ipa-simulator: {message}"),
            AppError::Execution { message } => write!(f, "ipa-simulator: {message}"),
        }
    }
}

impl std::error::Error for AppError {}

pub type AppResult<T> = Result<T, AppError>;

pub fn hex_addr(v: u64) -> String {
    format!("0x{v:x}")
}

pub fn hex_word(v: u32) -> String {
    format!("0x{v:08x}")
}
