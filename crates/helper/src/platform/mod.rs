use crate::{
    Result,
    protocol::{OperationResult, SignedFrame},
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

mod admission;
mod framing;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

/// Status detail after an operation that did not stop.
const QUARANTINED: &str = "The helper takes no more work because a cancelled operation did not stop; remove it and register it again";

/// Turns the extended form that `canonicalize` returns on Windows, `\\\\?\\C:\\…`, back into
/// `C:\\…`. Network paths keep theirs, so checks for local paths still refuse them.
#[cfg(any(windows, test))]
fn strip_verbatim(path: &str) -> &str {
    match path.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest,
        _ => path,
    }
}

/// Repeats a step that can fail for a moment, up to `attempts` times or until `stop`.
#[cfg(any(windows, test))]
async fn retry<T>(
    attempts: u32,
    delay: std::time::Duration,
    stop: &CancellationToken,
    mut step: impl FnMut() -> Result<T>,
) -> Result<T> {
    let mut attempt = 1;
    loop {
        match step() {
            Err(_) if attempt < attempts && !stop.is_cancelled() => {}
            result => return result,
        }
        attempt += 1;
        tokio::select! {
            _ = stop.cancelled() => {}
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistrationState {
    Registered,
    RequiresApproval,
    NotRegistered,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HelperStatus {
    pub registration: RegistrationState,
    pub service_reachable: bool,
    pub authorized: bool,
    pub detail: Option<String>,
}

pub(crate) async fn status() -> Result<HelperStatus> {
    #[cfg(target_os = "linux")]
    return linux::status().await;
    #[cfg(target_os = "macos")]
    return macos::status().await;
    #[cfg(windows)]
    return windows::status().await;
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    Err(crate::HelperError::Unavailable(
        "no helper transport for this platform".into(),
    ))
}

pub(crate) async fn register() -> Result<HelperStatus> {
    #[cfg(target_os = "linux")]
    return linux::register().await;
    #[cfg(target_os = "macos")]
    return macos::register().await;
    #[cfg(windows)]
    return windows::register().await;
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    Err(crate::HelperError::Unavailable(
        "no helper registration for this platform".into(),
    ))
}

pub(crate) async fn remove() -> Result<HelperStatus> {
    #[cfg(target_os = "linux")]
    return linux::remove().await;
    #[cfg(target_os = "macos")]
    return macos::remove().await;
    #[cfg(windows)]
    return windows::remove().await;
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    Err(crate::HelperError::Unavailable(
        "no helper removal for this platform".into(),
    ))
}

pub(crate) async fn request(
    frame: SignedFrame,
    cancellation: &CancellationToken,
) -> Result<OperationResult> {
    #[cfg(target_os = "linux")]
    return linux::request(frame, cancellation).await;
    #[cfg(target_os = "macos")]
    return macos::request(frame, cancellation).await;
    #[cfg(windows)]
    return windows::request(frame, cancellation).await;
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (frame, cancellation);
        Err(crate::HelperError::Unavailable(
            "no helper transport for this platform".into(),
        ))
    }
}

pub(crate) fn load_secret() -> Result<[u8; 32]> {
    #[cfg(target_os = "linux")]
    return linux::load_secret();
    #[cfg(target_os = "macos")]
    return macos::load_secret();
    #[cfg(windows)]
    return windows::load_secret();
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    Err(crate::HelperError::Unavailable(
        "no helper credential store for this platform".into(),
    ))
}

#[cfg(target_os = "linux")]
pub(crate) fn cleanup_credentials() -> Result<()> {
    linux::cleanup_credentials()
}

pub(crate) fn server_default() -> Result<crate::HelperServer> {
    #[cfg(target_os = "linux")]
    return linux::server_default();
    #[cfg(target_os = "macos")]
    return macos::server_default();
    #[cfg(windows)]
    return windows::server_default();
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    Err(crate::HelperError::Unavailable(
        "no helper service for this platform".into(),
    ))
}

pub(crate) fn run(server: crate::HelperServer) -> Result<()> {
    #[cfg(target_os = "linux")]
    return linux::run(server);
    #[cfg(target_os = "macos")]
    return macos::run(server);
    #[cfg(windows)]
    return windows::run(server);
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = server;
        Err(crate::HelperError::Unavailable(
            "no helper service for this platform".into(),
        ))
    }
}

#[cfg(windows)]
pub(crate) fn install_service(owner_sid: &str) -> Result<()> {
    windows::install_service(owner_sid)
}

#[cfg(windows)]
pub(crate) fn remove_service() -> Result<()> {
    windows::remove_service()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_extended_paths_are_shortened() {
        assert_eq!(strip_verbatim(r"\\?\C:\Apps\a.exe"), r"C:\Apps\a.exe");
        for unchanged in [r"C:\Apps\a.exe", r"\\?\UNC\server\a.exe", r"\\server\a.exe"] {
            assert_eq!(strip_verbatim(unchanged), unchanged);
        }
    }

    #[tokio::test]
    async fn a_step_that_fails_once_is_repeated() {
        let stop = CancellationToken::new();
        let delay = std::time::Duration::from_millis(1);
        fn fail<T>() -> Result<T> {
            Err(crate::HelperError::Cancelled)
        }
        let mut calls = 0;
        let result = retry(3, delay, &stop, || {
            calls += 1;
            if calls == 1 { fail() } else { Ok(calls) }
        })
        .await;
        assert_eq!(result.unwrap(), 2);
        assert!(retry(3, delay, &stop, fail::<()>).await.is_err());
        stop.cancel();
        let mut calls = 0;
        let stopped: Result<()> = retry(3, delay, &stop, || {
            calls += 1;
            Err(crate::HelperError::Cancelled)
        })
        .await;
        assert!(stopped.is_err());
        assert_eq!(calls, 1);
    }
}
