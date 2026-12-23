use std::io;

#[derive(Debug, thiserror::Error)]
pub enum HelperError {
    #[error("invalid helper request: {0}")]
    Validation(String),
    #[error("helper authorization denied: {0}")]
    Authorization(String),
    #[error("helper is unavailable: {0}")]
    Unavailable(String),
    #[error("helper request authentication failed")]
    Authentication,
    #[error("helper request nonce was already used")]
    Replay,
    #[error("helper request is outside the reviewed plan: {0}")]
    Scope(String),
    #[error("helper protocol error: {0}")]
    Protocol(String),
    #[error("helper transport during {operation}: {source}")]
    Transport {
        operation: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("helper operation cancelled")]
    Cancelled,
    #[error("Windows tuning failed: {0}")]
    Tuning(String),
    #[error("diagnostic probe failed: {0}")]
    Probe(String),
    #[error(transparent)]
    Diagnostic(#[from] lantern_contracts::Error),
}

impl From<lantern_tuning::TuningError> for HelperError {
    fn from(error: lantern_tuning::TuningError) -> Self {
        match error {
            lantern_tuning::TuningError::Cancelled => Self::Cancelled,
            lantern_tuning::TuningError::Authorization(message) => Self::Authorization(message),
            lantern_tuning::TuningError::Validation(message) => Self::Validation(message),
            other => Self::Tuning(other.to_string()),
        }
    }
}

impl HelperError {
    pub(crate) fn transport(operation: &'static str, source: io::Error) -> Self {
        Self::Transport { operation, source }
    }
}

/// Exit codes of the elevated Windows installer, so that the app can name the reason.
impl HelperError {
    #[doc(hidden)]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Validation(_) => 2,
            Self::Authorization(_) => 3,
            Self::Authentication => 4,
            Self::Scope(_) => 5,
            Self::Unavailable(_) => 6,
            Self::Transport { .. } => 7,
            _ => 1,
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn exit_reason(code: u32) -> &'static str {
        match code {
            2 => "the account or the installation path is not supported",
            3 => {
                "it is not installed in a protected folder, not signed as required, or not elevated"
            }
            4 => "the permissions of its stored state have changed",
            5 => "it is already registered for another account",
            6 => "the service did not start or stop in time",
            7 => "a Windows call failed",
            _ => "unknown reason",
        }
    }
}

pub type Result<T> = std::result::Result<T, HelperError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_installer_exit_code_has_a_reason() {
        let errors = [
            HelperError::Validation("x".into()),
            HelperError::Authorization("x".into()),
            HelperError::Authentication,
            HelperError::Scope("x".into()),
            HelperError::Unavailable("x".into()),
            HelperError::transport("x", io::Error::other("x")),
        ];
        let reasons = errors.map(|error| HelperError::exit_reason(error.exit_code().into()));
        let distinct = reasons.iter().collect::<std::collections::HashSet<_>>();
        assert_eq!(distinct.len(), reasons.len());
        assert!(!reasons.contains(&HelperError::exit_reason(1)));
        assert_eq!(HelperError::Replay.exit_code(), 1);
    }
}
