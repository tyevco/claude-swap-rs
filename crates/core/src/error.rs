//! The crate's error type.

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Migration(String),

    /// The demo store could not be built (the `demo` feature only).
    #[error("demo: {0}")]
    Demo(String),

    /// A sandboxed [`crate::Env`] refused a write outside its root. Only test
    /// environments are sandboxed, so this always means a test escaped its home.
    #[error("refusing to write outside the sandbox: {}", .0.display())]
    OutsideSandbox(PathBuf),

    /// cswap's own lock is held by another process.
    #[error("{0}")]
    Lock(String),

    /// One of Claude Code's locks stayed held past the wait budget.
    #[error("{0}")]
    ClaudeCodeLockTimeout(String),

    /// A Keychain operation failed for a reason other than "not found".
    #[error("keychain: {0}")]
    Keychain(String),

    /// A Keychain operation did not finish in time (a locked keychain waiting
    /// on an unlock prompt nobody will answer).
    #[error("keychain: {0}")]
    KeychainTimeout(String),

    /// A Keychain read skipped inside the failure cooldown rather than run.
    /// Treated as "unreadable" like [`Error::Keychain`], but not logged as a
    /// new failure each time.
    #[error("keychain: {0}")]
    KeychainBackedOff(String),

    /// A credential operation failed (a strict clear could not assure emptiness).
    #[error("{0}")]
    Credential(String),

    /// A credential could not be read.
    #[error("{0}")]
    CredentialRead(String),

    /// A credential could not be written.
    #[error("{0}")]
    CredentialWrite(String),

    /// A settings value or file that `cswap config` refuses to use.
    #[error("{0}")]
    Config(String),

    /// An identifier names no managed account.
    #[error("{0}")]
    AccountNotFound(String),

    /// An argument cswap refuses before touching anything (a bad alias, a
    /// slot number out of range, swapping an account with itself).
    #[error("{0}")]
    Validation(String),

    /// A value a strict validator refused (Python's `ValueError`), raised
    /// before any write.
    #[error("{0}")]
    InvalidValue(String),

    /// A session-mode Claude Code instance, or what cswap cannot tell about
    /// one, blocks the operation.
    #[error("{0}")]
    Session(String),

    /// A switch, or an account mutation, refused or failed.
    #[error("{0}")]
    Switch(String),

    /// A sign-in run through Claude Code did not produce a usable login.
    #[error("{0}")]
    SignIn(String),

    /// An export or import refused its input or destination (`TransferError`).
    #[error("{0}")]
    Transfer(String),

    /// The background service (`cswap service`) could not be installed,
    /// started, stopped or removed.
    #[error("{0}")]
    Service(String),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
