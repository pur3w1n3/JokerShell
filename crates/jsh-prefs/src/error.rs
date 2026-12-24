use std::fmt;
use std::path::Path;

/// Errors returned by the preferences migration / storage API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrefsError {
    /// Input or serialized output exceeds the whitelist size budget.
    InputTooLarge { size: usize, limit: usize },
    /// Malformed JSON input.
    InvalidJson(String),
    /// Well-formed JSON with an invalid structure / schema.
    InvalidFormat(String),
    /// Only `schemaVersion: 1` is supported.
    UnsupportedSchemaVersion(u32),
    /// A credential / secret / session-like field was found where only UI preferences are allowed.
    CredentialField { field: String },
    /// A single whitelisted field failed validation or sanitization.
    InvalidField { field: String, reason: String },
    /// Write refused because an existing preference file was unreadable (corrupt /
    /// newer schema / permission error) and must be protected from overwrite.
    WriteProtected { path: String, reason: String },
    /// File system error (read, write, rename, ...).
    Io {
        path: Option<String>,
        message: String,
    },
}

impl PrefsError {
    pub(crate) fn invalid_field(field: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::InvalidField {
            field: field.into(),
            reason: reason.into(),
        }
    }

    pub(crate) fn invalid_format(message: impl Into<String>) -> Self {
        Self::InvalidFormat(message.into())
    }

    pub(crate) fn io(path: &Path, err: &std::io::Error) -> Self {
        Self::Io {
            path: Some(path.display().to_string()),
            message: err.to_string(),
        }
    }
}

impl fmt::Display for PrefsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PrefsError::InputTooLarge { size, limit } => {
                write!(
                    f,
                    "preferences input too large: {size} bytes (limit {limit} bytes)"
                )
            }
            PrefsError::InvalidJson(msg) => write!(f, "invalid JSON: {msg}"),
            PrefsError::InvalidFormat(msg) => write!(f, "invalid preferences format: {msg}"),
            PrefsError::UnsupportedSchemaVersion(v) => {
                write!(f, "unsupported preferences schemaVersion: {v}")
            }
            PrefsError::CredentialField { field } => {
                write!(
                    f,
                    "credential-like field is not allowed in preference files: {field}"
                )
            }
            PrefsError::InvalidField { field, reason } => {
                write!(f, "invalid preference field `{field}`: {reason}")
            }
            PrefsError::WriteProtected { path, reason } => write!(
                f,
                "refusing to overwrite protected preference file at {path}: {reason}"
            ),
            PrefsError::Io { path, message } => match path {
                Some(p) => write!(f, "I/O error at {p}: {message}"),
                None => write!(f, "I/O error: {message}"),
            },
        }
    }
}

impl std::error::Error for PrefsError {}
