use crate::{ComponentStatus, Result, TuningComponent, TuningError, TuningPlan, TuningResult};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;

#[cfg(windows)]
mod windows;

pub(crate) async fn execute(
    plan: &TuningPlan,
    cancellation: &CancellationToken,
) -> Result<TuningResult> {
    if cancellation.is_cancelled() {
        return Err(TuningError::Cancelled);
    }
    // Verify changes nothing, so it always reads the real state.
    if plan.config.dry_run && plan.config.action != crate::TuningAction::Verify {
        let mut result = TuningResult::empty(&plan.config);
        for step in &plan.steps {
            result
                .components
                .insert(component_for_step(step), ComponentStatus::Skipped);
        }
        result
            .warnings
            .push("dry run: native state was not read or changed".into());
        return Ok(result);
    }
    #[cfg(windows)]
    {
        return windows::execute(plan, cancellation).await;
    }
    #[cfg(not(windows))]
    {
        Err(TuningError::Unsupported(
            "Windows tuning requires the elevated Windows helper".into(),
        ))
    }
}

/// The component a live run reports for a step.
fn component_for_step(step: &crate::TuningStep) -> TuningComponent {
    use crate::TuningStep::*;
    match step {
        ValidateBackupDestination | WriteAndVerifyBackup | ValidateAndStageRestore => {
            TuningComponent::Backup
        }
        EnableLocalQos => TuningComponent::LocalQos,
        RestoreRegistry => TuningComponent::Registry,
        DisableNicPowerSaving => TuningComponent::NicPowerSaving,
        RestoreNicAdvanced => TuningComponent::NicAdvanced,
        RestoreRsc => TuningComponent::Rsc,
        SetPowerPlan { .. } | RestorePowerPlan => TuningComponent::PowerPlan,
        ReconcilePortPolicies { .. } | ReconcileAppPolicies { .. } | RestoreQos => {
            TuningComponent::QosPolicies
        }
        InspectManagedState => TuningComponent::Manifest,
    }
}

/// QoS policy prefixes this tool owns; Apply, Backup and Verify touch only these.
const OWNED_QOS_PREFIXES: &[&str] = &[
    "NETWORK_LANTERN_QOS_PORT_",
    "NETWORK_LANTERN_QOS_APP_",
    "NDS_QOS_PORT_",
    "NDS_QOS_APP_",
];
/// Generic legacy prefixes that unrelated policies may share.
const LEGACY_GENERIC_QOS_PREFIXES: &[&str] = &["QoS_UDP_TS_", "QoS_UDP_CS2_", "QoS_APP_"];

/// Whether a QoS policy is ours to read and delete. `restore_names` is the
/// desired set of the backup being restored (empty outside Restore): a
/// legacy-generic name counts only when that exact name is in it.
pub(crate) fn managed_qos_name(name: &str, restore_names: &[String]) -> bool {
    // `get` instead of slicing: a non-ASCII policy name must not panic the helper.
    let has_prefix = |prefixes: &[&str]| {
        prefixes.iter().any(|prefix| {
            name.get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        })
    };
    has_prefix(OWNED_QOS_PREFIXES)
        || (has_prefix(LEGACY_GENERIC_QOS_PREFIXES)
            && restore_names
                .iter()
                .any(|restore| restore.eq_ignore_ascii_case(name)))
}

/// Apply keeps the oldest verified backup: `Ok(None)` means none exists and one
/// must be published, `Ok(Some(_))` keeps the verified bundle, and a present but
/// unverifiable folder refuses Apply rather than overwriting it.
#[cfg(any(windows, test))]
pub(crate) fn apply_backup_decision<T>(
    folder: &Path,
    present: bool,
    validate: impl FnOnce() -> Result<T>,
) -> Result<Option<T>> {
    if !present {
        return Ok(None);
    }
    validate().map(Some).map_err(|error| {
        TuningError::BackupInvalid(format!(
            "existing backup at {} could not be verified ({error}); move it aside before applying",
            folder.display()
        ))
    })
}

/// Refuses an Apply that would change what the backup cannot restore. NIC settings and
/// "Do not use NLA" are left alone in that case instead.
#[cfg(any(windows, test))]
pub(crate) fn require_restorable(
    folder: &Path,
    components: &crate::BackupManifestComponents,
    changes_qos: bool,
    changes_power_plan: bool,
) -> Result<()> {
    let missing = if changes_qos && !components.qos_policies {
        "QoS policies"
    } else if changes_power_plan && !components.power_plan {
        "power plan"
    } else {
        return Ok(());
    };
    Err(TuningError::BackupInvalid(format!(
        "the backup at {} does not contain the {missing}, which Apply would change; run Restore, then Backup, then Apply again",
        folder.display()
    )))
}

pub(crate) fn validate_backup_acl(path: &Path) -> Result<()> {
    #[cfg(windows)]
    return windows::validate_protected(path);
    #[cfg(not(windows))]
    {
        validate_unix_private_path(path)
    }
}

#[cfg(windows)]
pub(crate) fn validate_backup_parent(path: &Path) -> Result<()> {
    windows::validate_backup_parent(path)
}

pub(crate) fn staging_parent() -> Result<PathBuf> {
    #[cfg(windows)]
    return windows::staging_parent();
    #[cfg(not(windows))]
    {
        Ok(std::env::temp_dir())
    }
}

pub(crate) fn validate_staging_parent(path: &Path) -> Result<()> {
    #[cfg(windows)]
    return windows::validate_staging_chain(path);
    #[cfg(not(windows))]
    {
        if !path.is_dir() {
            return Err(TuningError::BackupInvalid(
                "restore staging parent is not a directory".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(windows)]
pub(crate) fn create_protected_directory(path: &Path) -> Result<()> {
    windows::create_protected_directory(path)
}

/// What to do with a NIC power-saving property that Apply may switch off.
#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PowerSaving {
    AlreadyOff,
    SwitchOff,
    /// The driver does not list `0` among its values.
    NotOffered,
}

/// Writing a property can restart the adapter, so one that is off stays untouched.
#[cfg(any(windows, test))]
pub(crate) fn power_saving(current: &[String], valid: &[String]) -> PowerSaving {
    let is_off = |value: &String| value.trim() == "0";
    if !current.is_empty() && current.iter().all(is_off) {
        PowerSaving::AlreadyOff
    } else if valid.is_empty() || valid.iter().any(is_off) {
        PowerSaving::SwitchOff
    } else {
        PowerSaving::NotOffered
    }
}

pub(crate) fn protect_file(path: &Path) -> Result<()> {
    #[cfg(windows)]
    return windows::protect(path);
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|source| TuningError::io("protect file", source))
    }
}

pub(crate) fn validate_staging_path(path: &Path) -> Result<()> {
    #[cfg(windows)]
    return windows::validate_staging_chain(path);
    #[cfg(not(windows))]
    {
        validate_unix_private_path(path)
    }
}

#[cfg(not(windows))]
fn validate_unix_private_path(path: &Path) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|source| TuningError::io("validate protected path", source))?;
    if metadata.file_type().is_symlink() || metadata.uid() != unsafe { libc::geteuid() } {
        return Err(TuningError::BackupInvalid(
            "protected path is linked or owned by another user".into(),
        ));
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err(TuningError::BackupInvalid(
            "protected path grants access to group or other users".into(),
        ));
    }
    Ok(())
}

/// Has no SDDL alias, so it appears as its SID.
#[cfg(any(windows, test))]
const TRUSTED_INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

/// Ancestors of a backup folder must be owned by SYSTEM, Administrators or
/// TrustedInstaller.
#[cfg(any(windows, test))]
pub(crate) fn trusted_backup_owner(sddl: &str) -> bool {
    let Some(rest) = sddl.strip_prefix("O:") else {
        return false;
    };
    // The owner ends where the group (`G:`) or DACL (`D:`) section starts.
    let end = ["G:", "D:", "S:"]
        .iter()
        .filter_map(|tag| rest.find(tag))
        .min()
        .unwrap_or(rest.len());
    matches!(&rest[..end], "SY" | "BA" | TRUSTED_INSTALLER)
}

/// One entry of a DACL in its text form.
#[cfg(any(windows, test))]
struct Ace<'a> {
    kind: &'a str,
    flags: &'a str,
    rights: &'a str,
    sid: &'a str,
}

/// The control flags and entries of the DACL in `sddl`. `None` without a DACL, which
/// means full access for everyone, and for any text this does not fully understand.
#[cfg(any(windows, test))]
fn parse_dacl(sddl: &str) -> Option<(&str, Vec<Ace<'_>>)> {
    let dacl = &sddl[sddl.find("D:")? + 2..];
    let (control, mut rest) = dacl.split_at(dacl.find('(').unwrap_or(dacl.len()));
    if !matches!(
        control,
        "" | "P" | "AI" | "PAI" | "AR" | "PAR" | "ARAI" | "PARAI"
    ) {
        return None;
    }
    let mut aces = Vec::new();
    while !rest.is_empty() {
        let (ace, tail) = rest.strip_prefix('(')?.split_once(')')?;
        let fields: [&str; 6] = ace.split(';').collect::<Vec<_>>().try_into().ok()?;
        let [kind, flags, rights, "", "", sid] = fields else {
            return None;
        };
        aces.push(Ace {
            kind,
            flags,
            rights,
            sid,
        });
        rest = tail;
    }
    Some((control, aces))
}

/// The access mask behind the rights field of an entry.
#[cfg(any(windows, test))]
fn access_mask(rights: &str) -> Option<u32> {
    if let Some(value) = rights.strip_prefix("0x") {
        return u32::from_str_radix(value, 16).ok();
    }
    rights.as_bytes().chunks(2).try_fold(0, |mask, code| {
        let bits = match code {
            b"GA" => 0x1000_0000,
            b"GX" => 0x2000_0000,
            b"GW" => 0x4000_0000,
            b"GR" => 0x8000_0000,
            b"SD" => 0x0001_0000,
            b"RC" => 0x0002_0000,
            b"WD" => 0x0004_0000,
            b"WO" => 0x0008_0000,
            b"CC" => 0x0001,
            b"DC" => 0x0002,
            b"LC" => 0x0004,
            b"SW" => 0x0008,
            b"RP" => 0x0010,
            b"WP" => 0x0020,
            b"DT" => 0x0040,
            b"LO" => 0x0080,
            b"CR" => 0x0100,
            b"FA" => FULL_ACCESS,
            b"FR" => 0x0012_0089,
            b"FW" => 0x0012_0116,
            b"FX" => 0x0012_00a0,
            _ => return None,
        };
        Some(mask | bits)
    })
}
#[cfg(any(windows, test))]
const FULL_ACCESS: u32 = 0x001f_01ff;

/// Whether a parent folder of a backup lets anyone but SYSTEM, Administrators and
/// TrustedInstaller delete it or its entries, change its permissions or take ownership.
/// Creating entries is fine, as Windows allows it in %ProgramData%: a folder created in
/// advance fails `admin_only`.
#[cfg(any(windows, test))]
pub(crate) fn grants_untrusted_takeover(sddl: &str) -> bool {
    // DELETE, FILE_DELETE_CHILD, WRITE_DAC, WRITE_OWNER, GENERIC_ALL, GENERIC_WRITE
    const TAKEOVER: u32 =
        0x0001_0000 | 0x40 | 0x0004_0000 | 0x0008_0000 | 0x1000_0000 | 0x4000_0000;
    let Some((_, aces)) = parse_dacl(sddl) else {
        return true;
    };
    aces.iter().any(|ace| {
        // Inherit-only (`IO`) entries grant nothing on this folder itself. Flags are
        // two-letter codes run together, so compare whole codes, not substrings.
        let inherit_only = ace.flags.as_bytes().chunks(2).any(|code| code == b"IO");
        match ace.kind {
            "D" => false,
            "A" if inherit_only || matches!(ace.sid, "SY" | "BA" | TRUSTED_INSTALLER) => false,
            "A" => access_mask(ace.rights).is_none_or(|mask| mask & TAKEOVER != 0),
            _ => true,
        }
    })
}

/// Whether only SYSTEM and Administrators have access: both with full access, nobody else,
/// nothing inherited. Windows' mark for processed inheritance (`AI`) and, on a folder,
/// inheritance to new entries make no difference to that.
#[cfg(any(windows, test))]
pub(crate) fn admin_only(sddl: &str, directory: bool) -> bool {
    let Some((control, aces)) = parse_dacl(sddl) else {
        return false;
    };
    let mut sids = aces.iter().map(|ace| ace.sid).collect::<Vec<_>>();
    sids.sort_unstable();
    sddl.starts_with("O:BAG:BAD:")
        && matches!(control, "P" | "PAI")
        && sids == ["BA", "SY"]
        && aces.iter().all(|ace| {
            ace.kind == "A"
                && access_mask(ace.rights) == Some(FULL_ACCESS)
                && (ace.flags.is_empty() || (directory && matches!(ace.flags, "OICI" | "CIOI")))
        })
}

/// Whether `actual`, the path Windows reports for an open folder, is the folder at `expected`.
#[cfg(any(windows, test))]
pub(crate) fn is_same_path(actual: &str, expected: &str) -> bool {
    let plain = |path: &str| path.strip_prefix(r"\\?\").unwrap_or(path).to_lowercase();
    plain(actual) == plain(expected)
}

/// Completes a result: a component that ended with `Warn` was not fully done.
#[cfg(any(windows, test))]
pub(crate) fn settle(mut result: TuningResult) -> TuningResult {
    result.success = !result
        .components
        .values()
        .any(|status| *status == ComponentStatus::Warn);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const TI: &str = TRUSTED_INSTALLER;

    #[test]
    fn backup_ancestor_owner_accepts_trusted_installer_by_sid() {
        assert!(trusted_backup_owner("O:SYG:SYD:P(A;;FA;;;SY)"));
        assert!(trusted_backup_owner("O:BAD:P(A;;FA;;;SY)"));
        assert!(trusted_backup_owner(&format!("O:{TI}G:SYD:(A;;FA;;;SY)")));
        // A longer SID that merely starts with TrustedInstaller's is someone else.
        assert!(!trusted_backup_owner(&format!("O:{TI}1G:SYD:(A;;FA;;;SY)")));
        assert!(!trusted_backup_owner("O:BUG:BUD:(A;;FA;;;SY)"));
        assert!(!trusted_backup_owner("O:S-1-5-21-1-2-3-1001D:(A;;FA;;;SY)"));
    }

    #[test]
    fn a_parent_folder_may_let_others_create_but_not_take_over() {
        // The permissions of C:\ProgramData and C:\ on a stock Windows installation.
        for stock in [
            "O:SYG:SYD:PAI(A;OICIIO;GA;;;CO)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;CI;DCLCRPCR;;;BU)(A;OICI;0x1200a9;;;BU)",
            &format!(
                "O:{TI}G:{TI}D:PAI(A;;LC;;;AU)(A;OICIIO;SDGXGWGR;;;AU)(A;;FA;;;SY)(A;OICI;0x1200a9;;;BU)"
            ),
            "O:SYD:(A;;FW;;;AU)",
            "O:SYD:(D;;FA;;;WD)(A;;FA;;;SY)",
        ] {
            assert!(!grants_untrusted_takeover(stock), "{stock}");
        }
        for unsafe_folder in [
            "O:SYD:(A;;SDDT;;;BU)",
            "O:SYD:(A;;0x40;;;BU)",
            "O:SYD:(A;;WD;;;AU)",
            "O:SYD:(A;;WO;;;AU)",
            "O:SYD:(A;OICI;0x40000000;;;WD)",
            "O:SYD:(A;OICI;0x1301bf;;;AU)",
            // `CI` + `OI` contains the letters "IO" but is not inherit-only.
            "O:SYD:(A;CIOI;FA;;;BU)",
            // A single user is not trusted either.
            "O:SYD:(A;;FA;;;S-1-5-21-1-2-3-1001)",
            // No DACL, rights or entries that this does not know.
            "O:SYD:NO_ACCESS_CONTROL",
            "O:SY",
            "O:SYD:(A;;ZZ;;;BU)",
            "O:SYD:(XA;;FR;;;WD;(@User.x==1))",
            "O:SYD:(A;;FR;;;WD",
        ] {
            assert!(grants_untrusted_takeover(unsafe_folder), "{unsafe_folder}");
        }
    }

    #[test]
    fn protected_paths_admit_only_system_and_administrators() {
        for sddl in [
            "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)",
            "O:BAG:BAD:PAI(A;;FA;;;BA)(A;;FA;;;SY)",
            "O:BAG:BAD:P(A;;0x1f01ff;;;SY)(A;;FA;;;BA)",
        ] {
            assert!(admin_only(sddl, false) && admin_only(sddl, true), "{sddl}");
        }
        // The PowerShell tool lets new entries inherit the permissions of its folders.
        let legacy = "O:BAG:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
        assert!(admin_only(legacy, true) && !admin_only(legacy, false));
        for sddl in [
            "O:BAG:BAD:AI(A;;FA;;;SY)(A;;FA;;;BA)",
            "O:BAG:BAD:PARAI(A;;FA;;;SY)(A;;FA;;;BA)",
            "O:BAG:BAD:PAI(A;ID;FA;;;SY)(A;ID;FA;;;BA)",
            "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;BU)",
            "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(D;;FA;;;BU)",
            "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;SY)",
            "O:BAG:BAD:P(A;;FA;;;SY)(D;;FA;;;BA)",
            "O:BAG:BAD:P(A;;FA;;;SY)(A;;FR;;;BA)",
            "O:BAG:BAD:P(A;;FA;;;BA)",
            "O:BAG:BAD:P",
            "O:BUG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)",
            "O:BAG:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)",
            "O:BAG:BAD:NO_ACCESS_CONTROL",
        ] {
            assert!(!admin_only(sddl, true), "{sddl}");
        }
    }

    #[test]
    fn a_folder_reached_through_a_link_has_another_path() {
        let expected = r"C:\ProgramData\Backups\.network-lantern-backup-1";
        assert!(is_same_path(expected, expected));
        assert!(is_same_path(
            r"\\?\C:\ProgramData\backups\.network-lantern-backup-1",
            expected
        ));
        for elsewhere in [
            r"\\?\C:\Users\Public\.network-lantern-backup-1",
            r"\\?\UNC\server\ProgramData\Backups\.network-lantern-backup-1",
            r"\\?\D:\ProgramData\Backups\.network-lantern-backup-1",
        ] {
            assert!(!is_same_path(elsewhere, expected), "{elsewhere}");
        }
    }

    #[test]
    fn a_component_with_a_warning_makes_the_result_unsuccessful() {
        let mut result = TuningResult::empty(&crate::TuningConfig::default());
        let add = |result: &mut TuningResult, component, status| {
            result.components.insert(component, status);
        };
        add(
            &mut result,
            TuningComponent::QosPolicies,
            ComponentStatus::Ok,
        );
        add(
            &mut result,
            TuningComponent::LocalQos,
            ComponentStatus::Skipped,
        );
        assert!(settle(result.clone()).success);
        add(
            &mut result,
            TuningComponent::NicAdvanced,
            ComponentStatus::Warn,
        );
        assert!(!settle(result).success);
    }

    #[test]
    fn qos_classification_owns_only_project_prefixes_outside_restore() {
        for owned in ["NETWORK_LANTERN_QOS_PORT_3074", "nds_qos_app_0"] {
            assert!(managed_qos_name(owned, &[]));
        }
        // "QoS_APPé…" puts a char boundary inside the 8-byte "QoS_APP_" prefix.
        for foreign in [
            "QoS_APP_Teams",
            "QoS_UDP_TS_9987",
            "Corporate VoIP",
            "QoS_APPé_x",
        ] {
            assert!(!managed_qos_name(foreign, &[]));
        }
        let restore = vec!["QoS_APP_0".to_owned()];
        assert!(managed_qos_name("QoS_APP_0", &restore));
        // WMI policy names are case-insensitive, so the backup's spelling may differ.
        assert!(managed_qos_name("qos_app_0", &restore));
        assert!(!managed_qos_name("QoS_APP_Teams", &restore));
        assert!(!managed_qos_name(
            "Corporate VoIP",
            &["Corporate VoIP".into()]
        ));
    }

    #[test]
    fn power_saving_is_written_only_when_that_changes_something() {
        let values = |values: &[&str]| values.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let decide =
            |current: &[&str], valid: &[&str]| power_saving(&values(current), &values(valid));
        assert_eq!(decide(&["0"], &["0", "1"]), PowerSaving::AlreadyOff);
        assert_eq!(decide(&["1"], &["0", "1"]), PowerSaving::SwitchOff);
        assert_eq!(decide(&["1"], &[]), PowerSaving::SwitchOff);
        assert_eq!(decide(&["2"], &["1", "2"]), PowerSaving::NotOffered);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn verify_is_never_answered_by_the_dry_run() {
        let config = |action| crate::TuningConfig {
            action,
            dry_run: true,
            ..Default::default()
        };
        let token = CancellationToken::new();
        let verify = crate::plan(&config(crate::TuningAction::Verify)).unwrap();
        assert!(execute(&verify, &token).await.is_err());
        let apply = crate::plan(&config(crate::TuningAction::Apply)).unwrap();
        let result = execute(&apply, &token).await.unwrap();
        assert!(result.components.contains_key(&TuningComponent::LocalQos));
    }

    #[test]
    fn apply_needs_a_backup_of_the_policies_and_power_plan_it_changes() {
        let check = |qos_policies, power_plan, changes_qos, changes_power_plan| {
            let components = crate::BackupManifestComponents {
                system_profile: false,
                afd_parameters: false,
                tcpip_qos: false,
                qos_policies,
                nic_advanced: false,
                nic_rsc: false,
                power_plan,
            };
            let folder = Path::new("backup");
            require_restorable(folder, &components, changes_qos, changes_power_plan)
                .map_err(|error| error.to_string())
        };
        assert!(check(true, true, true, true).is_ok());
        assert!(check(false, false, false, false).is_ok());
        let error = check(false, true, true, true).unwrap_err();
        assert!(error.contains("QoS policies"), "{error}");
        let error = check(true, false, true, true).unwrap_err();
        assert!(error.contains("power plan"), "{error}");
    }

    #[test]
    fn apply_keeps_a_verified_backup_and_refuses_an_unverifiable_one() {
        let folder = Path::new("/backup/NetworkLantern");
        let absent = apply_backup_decision(folder, false, || -> Result<()> {
            panic!("an absent folder is not validated")
        });
        assert!(matches!(absent, Ok(None)));
        assert!(matches!(
            apply_backup_decision(folder, true, || Ok("bundle")),
            Ok(Some("bundle"))
        ));
        let refused = apply_backup_decision(folder, true, || -> Result<()> {
            Err(TuningError::BackupInvalid("digest mismatch".into()))
        });
        let message = refused.unwrap_err().to_string();
        assert!(message.contains("/backup/NetworkLantern") && message.contains("digest mismatch"));
    }
}
