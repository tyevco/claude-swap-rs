//! The crate's error type.

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Migration(String),

    /// A sandboxed [`crate::Env`] refused a write outside its root. Only test
    /// environments are sandboxed, so this always means a test escaped its home.
    #[error("refusing to write outside the sandbox: {}", .0.display())]
    OutsideSandbox(PathBuf),

    #[error("keychain: {0}")]
    Keychain(String),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
