//! SMAppService registration and authenticated XPC transport; no shell or launchctl calls.
mod credentials;
mod ffi;
mod identity;
mod slots;
mod transport;
use super::{HelperStatus, RegistrationState};
use crate::{
    HelperError, HelperServer, Result,
    protocol::{OperationResult, SignedFrame},
};
use objc2_foundation::NSString;
use objc2_service_management::{SMAppService, SMAppServiceStatus};
use std::{ffi::CStr, time::Duration};
use tokio_util::sync::CancellationToken;
const APP_ID: &str = "dev.network-lantern.desktop";
const CLI_ID: &str = "dev.network-lantern.cli";
const SERVICE: &CStr = c"dev.network-lantern.helper";
const PLIST: &str = "dev.network-lantern.helper.plist";
fn service() -> objc2::rc::Retained<SMAppService> {
    unsafe { SMAppService::daemonServiceWithPlistName(&NSString::from_str(PLIST)) }
}
fn bundled() -> Result<()> {
    let exe = std::env::current_exe()
        .map_err(|e| HelperError::transport("locate application bundle", e))?;
    let contents = exe
        .parent()
        .and_then(std::path::Path::parent)
        .ok_or_else(|| {
            HelperError::Unavailable("Helper registration requires an application bundle".into())
        })?;
    if contents.file_name().is_none_or(|name| name != "Contents")
        || !contents.join("Library/LaunchDaemons").join(PLIST).is_file()
    {
        return Err(HelperError::Unavailable("Helper registration requires the signed app bundle with its LaunchDaemon and helper deployment assets".into()));
    }
    identity::peer_requirement(APP_ID)?;
    Ok(())
}
pub(super) async fn status() -> Result<HelperStatus> {
    if let Err(error) = bundled() {
        return Ok(HelperStatus {
            registration: RegistrationState::Unavailable,
            service_reachable: false,
            authorized: false,
            detail: Some(error.to_string()),
        });
    }
    let current = unsafe { service().status() };
    let registration = match current {
        SMAppServiceStatus::Enabled => RegistrationState::Registered,
        SMAppServiceStatus::RequiresApproval => RegistrationState::RequiresApproval,
        SMAppServiceStatus::NotRegistered => RegistrationState::NotRegistered,
        _ => RegistrationState::Unavailable,
    };
    let reply = if registration == RegistrationState::Registered {
        transport::exchange(
            transport::Message::Status,
            &CancellationToken::new(),
            Duration::from_secs(2),
        )
        .await
        .ok()
    } else {
        None
    };
    let reachable = reply.is_some();
    let quarantined = reply.is_some_and(|reply| reply["quarantined"] == true);
    let authorized = reachable && !quarantined && load_secret().is_ok();
    Ok(HelperStatus{registration,service_reachable:reachable,authorized,detail:Some(match registration {
        RegistrationState::RequiresApproval=>"Approve Network Lantern in System Settings > General > Login Items, then register again to finish the authenticated setup",
        RegistrationState::Registered if !reachable=>"Registered service did not complete an authenticated XPC status request",
        RegistrationState::Registered if quarantined=>super::QUARANTINED,
        RegistrationState::Registered if !authorized=>"Register again to provision this user's credential over authenticated XPC",
        RegistrationState::Registered=>"Registered helper and application code identities verified",
        RegistrationState::NotRegistered=>"Helper is not registered",
        RegistrationState::Unavailable=>"SMAppService could not find the bundled helper",
    }.into())})
}
pub(super) async fn register() -> Result<HelperStatus> {
    bundled()?;
    let registered = unsafe { service().registerAndReturnError() };
    // Registering again after the approval reports an error too, so the state decides.
    match after_register(registered.is_ok(), unsafe { service().status() }) {
        AfterRegister::Bootstrap => {
            transport::exchange(
                transport::Message::Bootstrap,
                &CancellationToken::new(),
                Duration::from_secs(10),
            )
            .await?;
        }
        AfterRegister::ReportStatus => {}
        AfterRegister::Fail => {
            registered.map_err(|e| HelperError::Authorization(e.to_string()))?;
        }
    }
    status().await
}
#[derive(Debug, PartialEq, Eq)]
enum AfterRegister {
    /// The service may run: give this user a credential.
    Bootstrap,
    /// The status tells the user what is left to do.
    ReportStatus,
    Fail,
}
fn after_register(registered: bool, status: SMAppServiceStatus) -> AfterRegister {
    match status {
        SMAppServiceStatus::Enabled => AfterRegister::Bootstrap,
        SMAppServiceStatus::RequiresApproval => AfterRegister::ReportStatus,
        _ if registered => AfterRegister::ReportStatus,
        _ => AfterRegister::Fail,
    }
}
pub(super) async fn remove() -> Result<HelperStatus> {
    bundled()?;
    let current = unsafe { service().status() };
    if matches!(
        current,
        SMAppServiceStatus::NotRegistered | SMAppServiceStatus::NotFound
    ) {
        // Nothing to unregister; removal is idempotent.
        return status().await;
    }
    let prepared = current == SMAppServiceStatus::Enabled;
    if prepared {
        transport::exchange(
            transport::Message::PrepareRemoval,
            &CancellationToken::new(),
            Duration::from_secs(5),
        )
        .await?;
    }
    let unregister = unsafe { service().unregisterAndReturnError() }
        .map_err(|e| HelperError::Authorization(e.to_string()));
    if let Err(error) = unregister {
        if prepared {
            let _ = transport::exchange(
                transport::Message::AbortRemoval,
                &CancellationToken::new(),
                Duration::from_secs(5),
            )
            .await;
        }
        return Err(error);
    }
    status().await
}
pub(super) fn load_secret() -> Result<[u8; 32]> {
    credentials::read(unsafe { libc::geteuid() })
}
pub(super) async fn request(
    frame: SignedFrame,
    cancel: &CancellationToken,
) -> Result<OperationResult> {
    let response = transport::exchange(
        transport::Message::Operation { frame },
        cancel,
        Duration::from_secs(86_400),
    )
    .await?;
    serde_json::from_value(response).map_err(|e| HelperError::Protocol(e.to_string()))
}
pub(super) fn server_default() -> Result<HelperServer> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(HelperError::Authorization(
            "The helper must be launched by SMAppService as root".into(),
        ));
    }
    identity::peer_requirement(APP_ID)?;
    // Service context cannot authenticate any UID. serve() creates persistent per-user
    // dispatchers only after the kernel verifies the connecting application's signature.
    Ok(HelperServer::new(rand::random(), u64::MAX))
}
pub(super) fn run(_service_context: HelperServer) -> Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| HelperError::transport("start helper runtime", e))?
        .block_on(transport::serve())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registering_again_after_the_approval_continues_the_setup() {
        use SMAppServiceStatus as Status;
        let bootstrap = AfterRegister::Bootstrap;
        assert_eq!(after_register(false, Status::Enabled), bootstrap);
        assert_eq!(after_register(true, Status::Enabled), bootstrap);
        for registered in [false, true] {
            let next = after_register(registered, Status::RequiresApproval);
            assert_eq!(next, AfterRegister::ReportStatus);
        }
        let failed = after_register(false, Status::NotRegistered);
        assert_eq!(failed, AfterRegister::Fail);
    }
}
