//! Infrastructure errors for the `dot` engine.
//!
//! The CLI exit codes own user failures (`0` success, `1` error/unknown
//! command, `2` usage, `75` lock busy). This type is for infrastructure
//! failures that cannot produce their own structured output.

use std::fmt;
use std::io;

/// Shorthand for fallible engine operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Infrastructure failure kinds.
///
/// Shared by lock, configuration, filesystem, and process boundaries so each
/// caller does not invent its own status vocabulary.
#[derive(Debug)]
pub enum Error {
    /// Caller usage error (shell exit 2): malformed registration input,
    /// bad arity, invalid values. The message is the diagnostic payload;
    /// the CLI maps this variant to exit code 2.
    Usage {
        /// What was wrong, e.g. `pid must be a positive integer`.
        message: &'static str,
    },
    /// Update lock held by another live owner (shell exit 75). The
    /// acquiring side already emitted the warning (cron mode suppresses
    /// it); the CLI maps this variant to exit code 75 WITHOUT printing
    /// again. Display renders the warning text for contexts that did not
    /// go through `update_lock::acquire`.
    LockBusy {
        /// The already-emitted warning, e.g. `  warning: dot update
        /// already running (pid 123)` (two-space `_warn` indent).
        message: String,
        /// What holds the lock, for records that must not parse `message`.
        holder: crate::update_lock::LockHolder,
        /// Process of that operation, when it is known.
        pid: Option<u32>,
    },
    /// Config rejection with the exact shell diagnostic text (without
    /// the `dot: config: ` prefix, which the Display impl adds so every
    /// call site emits byte-identical diagnostics).
    Config {
        /// The shell's `%s` payload, e.g. `duplicate version`.
        message: String,
    },
    /// Filesystem or process I/O failure with context.
    Io {
        /// What the engine was trying to do.
        context: &'static str,
        /// The underlying failure.
        source: io::Error,
    },
    /// An external command exited non-zero or could not start.
    Command {
        /// Program name plus arguments for diagnostics.
        command: String,
        /// Exit description when the process ran.
        status: Option<String>,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Usage { message } => write!(f, "{message}"),
            Error::LockBusy { message, .. } => write!(f, "{message}"),
            Error::Config { message } => write!(f, "dot: config: {message}"),
            Error::Io { context, source } => write!(f, "{context}: {source}"),
            Error::Command { command, status } => match status {
                Some(status) => write!(f, "command failed ({status}): {command}"),
                None => write!(f, "command could not start: {command}"),
            },
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            // Usage, lock-busy, and config rejections are complete
            // diagnostics already; there is no deeper cause to chain.
            Error::Usage { .. } => None,
            Error::LockBusy { .. } => None,
            Error::Config { .. } => None,
            Error::Io { source, .. } => Some(source),
            Error::Command { .. } => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(source: io::Error) -> Self {
        Error::Io {
            context: "I/O error",
            source,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_error_carries_shell_prefix() {
        let err = Error::Config {
            message: "duplicate version".to_string(),
        };
        assert_eq!(format!("{err}"), "dot: config: duplicate version");
    }

    #[test]
    fn io_error_displays_context_and_source() {
        let err = Error::Io {
            context: "lock file",
            source: io::Error::new(io::ErrorKind::NotFound, "missing"),
        };
        assert_eq!(format!("{err}"), "lock file: missing");
    }

    #[test]
    fn command_error_with_and_without_status() {
        let ran = Error::Command {
            command: "git rev-parse".to_string(),
            status: Some("exit status: 128".to_string()),
        };
        assert_eq!(
            format!("{ran}"),
            "command failed (exit status: 128): git rev-parse"
        );
        let missing = Error::Command {
            command: "crontab -l".to_string(),
            status: None,
        };
        assert_eq!(format!("{missing}"), "command could not start: crontab -l");
    }
}
