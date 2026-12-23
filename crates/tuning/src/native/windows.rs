mod wmi;

use self::wmi::{Session, Value};
use crate::{
    ArtifactKind, BackupBundle, BackupManifest, ComponentStatus, PowerPlan, Result, StagedBackup,
    TuningAction, TuningComponent, TuningError, TuningPlan, TuningResult,
    backup::{
        BackupManifestComponents, NicAdvancedRow, QosPolicySpec, RegistryBackup, RegistryValue,
        RscRow, join_registry_values,
        persist::{self, DurableFile},
        publication::{self, PublicationFs},
        sha256_upper, split_registry_values,
        trusted_io::{self, FileIdentity, TrustedDirectory},
    },
    native::PowerSaving,
    qos::{self, ProviderPolicy, QosStore},
    validate_backup_bundle,
};
use chrono::Utc;
use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::Write,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;
use windows_sys::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_INVALID_DATA, ERROR_SUCCESS, LocalFree},
        Security::{
            Authorization::{
                ConvertSecurityDescriptorToStringSecurityDescriptorW,
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
                SE_FILE_OBJECT, SetNamedSecurityInfoW,
            },
            DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, GetSecurityDescriptorControl,
            GetSecurityDescriptorGroup, GetSecurityDescriptorOwner, OWNER_SECURITY_INFORMATION,
            PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
            SECURITY_ATTRIBUTES,
        },
        System::{
            Power::{PowerGetActiveScheme, PowerSetActiveScheme},
            Registry::{
                HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, KEY_WOW64_64KEY,
                REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW,
                RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
            },
        },
    },
    core::GUID,
};

const SYSTEM_PROFILE: &str =
    "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Multimedia\\SystemProfile";
const AUDIO_TASK: &str =
    "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Multimedia\\SystemProfile\\Tasks\\Audio";
const AFD_PARAMETERS: &str = "SYSTEM\\CurrentControlSet\\Services\\AFD\\Parameters";
const TCPIP_QOS: &str = "SYSTEM\\CurrentControlSet\\Services\\Tcpip\\QoS";
const HIGH_PERFORMANCE: &str = "8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c";

type RegistryGroups = &'static [(&'static str, &'static [(&'static str, bool)])];
const SYSTEM_PROFILE_VALUES: RegistryGroups = &[
    (
        SYSTEM_PROFILE,
        &[
            ("SystemResponsiveness", false),
            ("NetworkThrottlingIndex", false),
        ],
    ),
    (
        AUDIO_TASK,
        &[
            ("Priority", false),
            ("BackgroundOnly", false),
            ("Clock Rate", false),
            ("SchedulingCategory", true),
            ("SFIOPriority", true),
        ],
    ),
];
const AFD_VALUES: RegistryGroups = &[(AFD_PARAMETERS, &[("FastSendDatagramThreshold", false)])];
const TCPIP_QOS_VALUES: RegistryGroups = &[(TCPIP_QOS, &[("Do not use NLA", true)])];

pub(super) async fn execute(
    plan: &TuningPlan,
    cancellation: &CancellationToken,
) -> Result<TuningResult> {
    let plan = plan.clone();
    let cancellation = cancellation.clone();
    tokio::task::spawn_blocking(move || execute_sync(&plan, &cancellation))
        .await
        .map_err(|error| TuningError::Native {
            operation: "join Windows tuning worker",
            code: -1,
            message: error.to_string(),
        })?
}

fn execute_sync(plan: &TuningPlan, cancellation: &CancellationToken) -> Result<TuningResult> {
    check_cancel(cancellation)?;
    let cim = Session::connect()?;
    // Inventory failure must return before any mutation is attempted.
    let current_qos = read_qos(&cim, &[])?;
    execute_after_qos_inventory(plan, cancellation, &cim, current_qos)
}

fn execute_after_qos_inventory(
    plan: &TuningPlan,
    cancellation: &CancellationToken,
    cim: &Session,
    current_qos: Vec<QosPolicySpec>,
) -> Result<TuningResult> {
    let managed_policies = current_qos
        .iter()
        .map(|policy| policy.name().into())
        .collect::<Vec<_>>();
    if plan.config.action == TuningAction::Verify {
        let mut verification =
            crate::verification::evaluate(&plan.config, &current_qos, inspect_local_qos_enabled());
        verification.backup_folder = Some(backup_folder(plan));
        return Ok(verification);
    }
    let mut result = TuningResult::empty(&plan.config);
    result.managed_policies = managed_policies;

    let primary = primary_backup_folder(plan);
    let parent = primary
        .parent()
        .ok_or_else(|| TuningError::BackupInvalid("backup folder has no parent".into()))?;
    if let Some(previous) =
        publication::recover_interrupted(&WindowsPublicationFs, parent, &primary)?
    {
        result.warnings.push(format!(
            "An interrupted backup had set the previous one aside; it was moved back from {}",
            previous.display()
        ));
    }
    let folder = backup_folder(plan);
    match plan.config.action {
        TuningAction::Backup => {
            let components = publish_backup(
                &folder,
                cim,
                &current_qos,
                &HashSet::new(),
                cancellation,
                &mut result.warnings,
            )?;
            record_partial_backup(&components, &mut result);
            result
                .components
                .insert(TuningComponent::Backup, ComponentStatus::Ok);
        }
        TuningAction::Apply => {
            // QoS inventory succeeded before any registry, provider, or power mutation.
            let present = match fs::symlink_metadata(&folder) {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(source) => return Err(TuningError::io("inspect backup folder", source)),
            };
            let kept = crate::native::apply_backup_decision(&folder, present, || {
                validate_backup_bundle(&folder)
            })?;
            let kept_backup = kept.is_some();
            let bundle = match kept {
                Some(bundle) => {
                    result.warnings.push(format!(
                        "Kept the existing verified backup at {}{}; run the Backup action to replace it",
                        folder.display(),
                        bundle
                            .manifest()
                            .timestamp
                            .as_deref()
                            .map(|timestamp| format!(" ({timestamp})"))
                            .unwrap_or_default()
                    ));
                    bundle
                }
                None => {
                    publish_backup(
                        &folder,
                        cim,
                        &current_qos,
                        &HashSet::new(),
                        cancellation,
                        &mut result.warnings,
                    )?;
                    validate_backup_bundle(&folder)?
                }
            };
            crate::native::require_restorable(
                &folder,
                &bundle.manifest().components,
                !qos::desired(&plan.config).is_empty(),
                changes_power_plan(plan),
            )?;
            // The rollback stages its backup there, so it has to work before anything changes.
            staging_parent()?;
            record_partial_backup(&bundle.manifest().components, &mut result);
            result
                .components
                .insert(TuningComponent::Backup, ComponentStatus::Ok);
            // Cancellation is checked only before the first mutation, so it never needs a
            // rollback; once mutation starts, Apply completes or restores the backup.
            check_cancel(cancellation)?;
            // A kept backup can predate later manual changes, so a failed Apply rolls back
            // to a snapshot of the state just before it, as Restore does. A fresh backup
            // already is that state.
            let snapshot = if kept_backup {
                let snapshot = folder.with_file_name(format!(
                    "NetworkLantern-apply-rollback-{}",
                    uuid::Uuid::new_v4().simple()
                ));
                if snapshot.exists() {
                    return Err(TuningError::BackupInvalid(
                        "apply rollback snapshot path collision".into(),
                    ));
                }
                // What the snapshot leaves out, Apply does not change either.
                publish_backup(
                    &snapshot,
                    cim,
                    &current_qos,
                    &HashSet::new(),
                    cancellation,
                    &mut Vec::new(),
                )?;
                Some(snapshot)
            } else {
                None
            };
            let rollback_source = snapshot.as_deref().unwrap_or(&folder);
            let undo = match &snapshot {
                Some(snapshot) => &validate_backup_bundle(snapshot)?,
                None => &bundle,
            };
            if let Err(error) = apply_mutations(plan, cim, &bundle, undo, &mut result) {
                let kept = format!(
                    "the pre-Apply state is kept at {}",
                    rollback_source.display()
                );
                let rollback = match roll_back(plan, cim, rollback_source, &[]) {
                    Ok(gaps) if gaps.is_empty() => {
                        if let Some(snapshot) = &snapshot {
                            let _ = remove_snapshot(snapshot);
                        }
                        Ok(gaps)
                    }
                    Ok(mut gaps) => {
                        gaps.push(kept);
                        Ok(gaps)
                    }
                    Err(error) => Err(TuningError::BackupInvalid(format!("{error}; {kept}"))),
                };
                return Err(TuningError::apply_rollback(error, rollback));
            }
            if let Some(snapshot) = &snapshot
                && let Err(error) = remove_snapshot(snapshot)
            {
                result.warnings.push(format!(
                    "Apply succeeded, but the pre-Apply snapshot at {} could not be removed: {error}",
                    snapshot.display()
                ));
            }
        }
        TuningAction::Restore => {
            let staged = stage_backup(&folder)?;
            // Re-read so the recovery snapshot also covers the legacy-named policies
            // this backup replaces.
            let restore_names = if staged
                .expected_artifacts()
                .contains(&ArtifactKind::QosPolicies)
            {
                qos_names(&crate::backup::parse_qos_clixml(
                    &staged.read(ArtifactKind::QosPolicies)?,
                )?)
            } else {
                Vec::new()
            };
            if !staged
                .expected_artifacts()
                .contains(&ArtifactKind::TcpipQos)
            {
                result.warnings.push(
                    "The backup does not contain \"Do not use NLA\", so that value was not restored; remove it by hand to undo local QoS marking"
                        .into(),
                );
            }
            let current_qos = read_qos(cim, &restore_names)?;
            let quarantine = folder.with_file_name(format!(
                "NetworkLantern-quarantine-{}",
                uuid::Uuid::new_v4().simple()
            ));
            if quarantine.exists() {
                return Err(TuningError::BackupInvalid(
                    "restore quarantine path collision".into(),
                ));
            }
            // The backup may change adapters that are down now, so the snapshot covers them.
            let mut gaps = Vec::new();
            publish_backup(
                &quarantine,
                cim,
                &current_qos,
                &staged_adapters(&staged)?,
                cancellation,
                &mut gaps,
            )?;
            let undo = validate_backup_bundle(&quarantine)?;
            let restore = restore_staged(&staged, cim, cancellation, Some(&undo), &[], &mut result);
            if let Err(error) = restore {
                let rollback = roll_back(plan, cim, &quarantine, &restore_names).map(|failed| {
                    gaps.extend(failed);
                    gaps
                });
                return Err(TuningError::restore_recovery(error, quarantine, rollback));
            }
            if let Err(error) = remove_snapshot(&quarantine) {
                result.warnings.push(format!(
                    "Restore succeeded, but the pre-Restore snapshot at {} could not be removed: {error}",
                    quarantine.display()
                ));
            }
        }
        TuningAction::Verify => unreachable!(),
    }
    result.backup_folder = Some(folder);
    Ok(crate::native::settle(result))
}

fn changes_power_plan(plan: &TuningPlan) -> bool {
    plan.config.power_plan == PowerPlan::HighPerformance
        || plan.config.profile == crate::TuningProfile::Measured
}

/// Changes only what `undo`, the state just before Apply, and the kept `bundle` can both
/// bring back. `require_restorable` has checked the QoS policies and the power plan.
fn apply_mutations(
    plan: &TuningPlan,
    cim: &Session,
    bundle: &BackupBundle,
    undo: &BackupBundle,
    result: &mut TuningResult,
) -> Result<()> {
    if bundle.manifest().components.tcpip_qos && undo.manifest().components.tcpip_qos {
        set_registry_string(TCPIP_QOS, "Do not use NLA", "1")?;
        result
            .components
            .insert(TuningComponent::LocalQos, ComponentStatus::Ok);
    } else {
        result.warnings.push(
            "\"Do not use NLA\" was not changed because the backup cannot restore it; run Restore, then Backup, then Apply again"
                .into(),
        );
        result
            .components
            .insert(TuningComponent::LocalQos, ComponentStatus::Skipped);
    }
    let desired = qos::desired(&plan.config);
    if !desired.is_empty() {
        let store = ProviderQos {
            cim,
            restore_names: &[],
        };
        result.managed_policies = qos::reconcile(&store, &desired, false)?;
        result
            .components
            .insert(TuningComponent::QosPolicies, ComponentStatus::Ok);
    }
    if plan.config.profile == crate::TuningProfile::Measured {
        let status = disable_nic_power_saving(cim, bundle, undo, &mut result.warnings)?;
        result
            .components
            .insert(TuningComponent::NicPowerSaving, status);
    }
    if changes_power_plan(plan) {
        let status = activate_power_plan(HIGH_PERFORMANCE, &mut result.warnings);
        result.components.insert(TuningComponent::PowerPlan, status);
    }
    Ok(())
}

/// Restores a snapshot of the state before a failed action, which may have created the
/// policies in `created`. Every component is tried; returns what the snapshot could not
/// bring back.
fn roll_back(
    plan: &TuningPlan,
    cim: &Session,
    snapshot: &Path,
    created: &[String],
) -> Result<Vec<String>> {
    let staged = stage_backup(snapshot)?;
    let mut result = TuningResult::empty(&plan.config);
    let token = CancellationToken::new();
    restore_staged(&staged, cim, &token, None, created, &mut result)?;
    Ok(result.warnings)
}

/// The adapters whose settings a staged backup restores.
fn staged_adapters(staged: &StagedBackup) -> Result<HashSet<String>> {
    let mut adapters = HashSet::new();
    for kind in staged.expected_artifacts() {
        match kind {
            ArtifactKind::NicAdvanced => adapters.extend(
                crate::backup::parse_nic_csv(&staged.read(kind)?)?
                    .into_iter()
                    .map(|row| row.adapter),
            ),
            ArtifactKind::NicRsc => adapters.extend(
                crate::backup::parse_rsc_csv(&staged.read(kind)?)?
                    .into_iter()
                    .map(|row| row.name),
            ),
            _ => {}
        }
    }
    Ok(adapters)
}

/// Validates and stages a backup folder; Restore and Apply rollback share this.
fn stage_backup(folder: &Path) -> Result<StagedBackup> {
    validate_backup_bundle(folder)?.stage_verified()
}

/// Removes a recovery snapshot this run published, only while it is still that bundle.
fn remove_snapshot(snapshot: &Path) -> Result<()> {
    let identity = trusted_io::directory_identity(snapshot)?;
    crate::backup::reject_foreign_files(snapshot, &validate_backup_bundle(snapshot)?)?;
    trusted_io::remove_owned_directory(snapshot, identity)
}

fn qos_names(policies: &[QosPolicySpec]) -> Vec<String> {
    policies.iter().map(|policy| policy.name().into()).collect()
}

/// Writes a staged backup back. `undo` is the snapshot that can reverse this; without
/// one this is itself the rollback, which tries every component before it fails.
/// Policies in `known_policies` count as ours, whatever the backup lists.
fn restore_staged(
    staged: &StagedBackup,
    cim: &Session,
    cancellation: &CancellationToken,
    undo: Option<&BackupBundle>,
    known_policies: &[String],
    result: &mut TuningResult,
) -> Result<()> {
    staged.verify()?;
    let mut failures = Vec::new();
    for kind in staged.expected_artifacts() {
        check_cancel(cancellation)?;
        match restore_component(
            staged,
            kind,
            cim,
            undo,
            known_policies,
            &mut result.warnings,
        ) {
            Ok(status) => {
                result.components.insert(component(kind), status);
            }
            Err(error) if undo.is_some() => return Err(error),
            Err(error) => failures.push(error.to_string()),
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(TuningError::BackupInvalid(failures.join("; ")))
    }
}

fn restore_component(
    staged: &StagedBackup,
    kind: ArtifactKind,
    cim: &Session,
    undo: Option<&BackupBundle>,
    known_policies: &[String],
    warnings: &mut Vec<String>,
) -> Result<ComponentStatus> {
    if !kind.is_restored() {
        return Ok(ComponentStatus::Skipped);
    }
    let bytes = staged.read(kind)?;
    match kind {
        // Not restored, see `is_restored`.
        ArtifactKind::SystemProfile | ArtifactKind::AfdParameters => Ok(ComponentStatus::Skipped),
        ArtifactKind::TcpipQos => {
            if undo.is_some_and(|undo| !undo.manifest().components.tcpip_qos) {
                warnings.push(
                    "\"Do not use NLA\" was not restored because its current value could not be saved first"
                        .into(),
                );
                return Ok(ComponentStatus::Warn);
            }
            restore_registry(crate::backup::parse_tcpip_qos_backup(&bytes)?)?;
            Ok(ComponentStatus::Ok)
        }
        ArtifactKind::QosPolicies => {
            let desired = crate::backup::parse_qos_clixml(&bytes)?;
            let mut restore_names = qos_names(&desired);
            restore_names.extend_from_slice(known_policies);
            let store = ProviderQos {
                cim,
                restore_names: &restore_names,
            };
            qos::reconcile(&store, &desired, true)?;
            Ok(ComponentStatus::Ok)
        }
        ArtifactKind::NicAdvanced => {
            let rows = crate::backup::parse_nic_csv(&bytes)?;
            restore_nic(cim, &rows, undo.is_none(), warnings)
        }
        ArtifactKind::NicRsc => restore_rsc(cim, &crate::backup::parse_rsc_csv(&bytes)?, warnings),
        ArtifactKind::PowerPlan => {
            let value = std::str::from_utf8(&bytes)
                .map_err(|_| TuningError::BackupInvalid("power plan is not UTF-8".into()))?;
            Ok(activate_power_plan(value.trim(), warnings))
        }
    }
}

fn component(kind: ArtifactKind) -> TuningComponent {
    match kind {
        ArtifactKind::SystemProfile | ArtifactKind::AfdParameters | ArtifactKind::TcpipQos => {
            TuningComponent::Registry
        }
        ArtifactKind::QosPolicies => TuningComponent::QosPolicies,
        ArtifactKind::NicAdvanced => TuningComponent::NicAdvanced,
        ArtifactKind::NicRsc => TuningComponent::Rsc,
        ArtifactKind::PowerPlan => TuningComponent::PowerPlan,
    }
}

fn program_data() -> PathBuf {
    std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
}

fn primary_backup_folder(plan: &TuningPlan) -> PathBuf {
    plan.config
        .backup_folder
        .clone()
        .unwrap_or_else(|| program_data().join("NetworkLantern"))
}

/// Restore falls back to the folder of the former product name when only that one holds
/// a backup.
fn backup_folder(plan: &TuningPlan) -> PathBuf {
    let primary = primary_backup_folder(plan);
    let legacy = program_data().join("NetworkDiagnosticsSuite");
    let has_backup = |folder: &Path| folder.join("backup_manifest.json").exists();
    if plan.config.action == TuningAction::Restore
        && plan.config.backup_folder.is_none()
        && !has_backup(&primary)
        && has_backup(&legacy)
    {
        legacy
    } else {
        primary
    }
}

/// Saves the current state. NIC settings cover the physical adapters that are up, plus
/// `more_adapters`.
fn publish_backup(
    folder: &Path,
    cim: &Session,
    qos: &[QosPolicySpec],
    more_adapters: &HashSet<String>,
    cancellation: &CancellationToken,
    warnings: &mut Vec<String>,
) -> Result<BackupManifestComponents> {
    check_cancel(cancellation)?;
    let parent = folder
        .parent()
        .ok_or_else(|| TuningError::BackupInvalid("backup folder has no parent".into()))?;
    // Validate before creating so missing ancestors are never created under an
    // untrusted or redirected path, then again for the directories just created.
    crate::native::validate_backup_parent(parent)?;
    fs::create_dir_all(parent).map_err(|source| TuningError::io("create backup parent", source))?;
    crate::native::validate_backup_parent(parent)?;
    let staging = parent.join(format!(
        ".network-lantern-backup-{}",
        uuid::Uuid::new_v4().simple()
    ));
    create_protected_directory(&staging)?;
    // Others may write to the parent. While it was empty, they could turn it into a link
    // after the check above; with the new folder really inside, it can no longer become one.
    let actual = fs::canonicalize(&staging)
        .map_err(|source| TuningError::io("locate the new backup folder", source))?;
    if !crate::native::is_same_path(&actual.to_string_lossy(), &staging.to_string_lossy()) {
        return Err(TuningError::BackupInvalid(format!(
            "the parent of the backup folder is a link: {} is really {}",
            staging.display(),
            actual.display()
        )));
    }
    let mut staging_guard = OwnedPublicationTree::new(staging.clone())?;
    validate_protected(&staging)?;

    let result = (|| {
        let mut artifacts = BTreeMap::new();
        // A value of another type cannot be written back as it was, so it is left out
        // of the backup rather than failing it.
        for (kind, groups, label, consequence) in [
            (
                ArtifactKind::SystemProfile,
                SYSTEM_PROFILE_VALUES,
                "The SystemProfile export",
                "it is for reference only",
            ),
            (
                ArtifactKind::AfdParameters,
                AFD_VALUES,
                "The AFD export",
                "it is for reference only",
            ),
            (
                ArtifactKind::TcpipQos,
                TCPIP_QOS_VALUES,
                "\"Do not use NLA\"",
                "Apply will not change it",
            ),
        ] {
            match registry_export(groups) {
                Ok(export) => {
                    artifacts.insert(kind, export.into_bytes());
                }
                Err(TuningError::BackupInvalid(reason)) => warnings.push(format!(
                    "{label} was not backed up ({reason}); {consequence}"
                )),
                Err(error) => return Err(error),
            }
        }
        artifacts.insert(
            ArtifactKind::QosPolicies,
            crate::backup::write_qos_clixml(qos).into_bytes(),
        );
        let mut adapters = physical_up_adapters(cim)?;
        adapters.extend(more_adapters.iter().cloned());
        let nic = nic_csv(cim, &adapters, warnings)?;
        let rsc = rsc_csv(cim, &adapters, warnings)?;
        if !nic.is_empty() {
            artifacts.insert(ArtifactKind::NicAdvanced, nic);
        }
        if !rsc.is_empty() {
            artifacts.insert(ArtifactKind::NicRsc, rsc);
        }
        artifacts.insert(ArtifactKind::PowerPlan, active_power_plan()?.into_bytes());
        let mut digests = BTreeMap::new();
        for (kind, bytes) in &artifacts {
            check_cancel(cancellation)?;
            write_protected(&staging.join(kind.file_name()), bytes)?;
            digests.insert(kind.file_name().into(), sha256_upper(bytes));
        }
        let components = BackupManifestComponents {
            system_profile: artifacts.contains_key(&ArtifactKind::SystemProfile),
            afd_parameters: artifacts.contains_key(&ArtifactKind::AfdParameters),
            tcpip_qos: artifacts.contains_key(&ArtifactKind::TcpipQos),
            qos_policies: true,
            nic_advanced: artifacts.contains_key(&ArtifactKind::NicAdvanced),
            nic_rsc: artifacts.contains_key(&ArtifactKind::NicRsc),
            power_plan: true,
        };
        let manifest = BackupManifest {
            // Both engines accept an explicit TcpipQos component in schema 3 as well.
            schema_version: 3,
            tool_name: "network-lantern".into(),
            machine_name: std::env::var("COMPUTERNAME").ok(),
            platform: Some("Win32NT".into()),
            os_version: Some(std::env::var("OS").unwrap_or_else(|_| "Windows_NT".into())),
            module_version: Some(env!("CARGO_PKG_VERSION").into()),
            timestamp: Some(Utc::now().to_rfc3339()),
            components: components.clone(),
            artifact_digests: digests,
        };
        write_protected(
            &staging.join("backup_manifest.json"),
            &serde_json::to_vec_pretty(&manifest)
                .map_err(|error| TuningError::BackupInvalid(format!("encode manifest: {error}")))?,
        )?;
        TrustedDirectory::open(&staging, "open backup staging for flush")?.sync()?;
        validate_backup_bundle(&staging)?;
        Ok(components)
    })();
    let components = result?;
    let previous =
        publication::previous_path(parent, folder, &uuid::Uuid::new_v4().simple().to_string())?;
    let quarantine = parent.join(format!(
        ".network-lantern-failed-{}",
        uuid::Uuid::new_v4().simple()
    ));
    warnings.extend(publication::replace_verified(
        &WindowsPublicationFs,
        parent,
        &staging,
        folder,
        &previous,
        &quarantine,
    )?);
    staging_guard.disarm();
    Ok(components)
}

fn record_partial_backup(components: &BackupManifestComponents, result: &mut TuningResult) {
    if !components.nic_advanced {
        result
            .warnings
            .push("backup contains no physical, up-adapter advanced properties".into());
    }
    if !components.nic_rsc {
        result
            .warnings
            .push("backup contains no physical, up-adapter RSC state".into());
    }
}

/// Reads our QoS policies; `restore_names` widens "ours" for Restore only.
fn read_qos(cim: &Session, restore_names: &[String]) -> Result<Vec<QosPolicySpec>> {
    let rows = cim.query(
        QOS_CLASS,
        &[
            "__PATH",
            "Name",
            "IPProtocolMatchCondition",
            "IPPortMatchCondition",
            "AppPathNameMatchCondition",
            "DSCPAction",
        ],
        None,
    )?;
    let mut policies = Vec::new();
    for row in rows {
        let Some(name) = row.string("Name").filter(|name| !name.trim().is_empty()) else {
            return Err(qos::inventory_error("QoS provider row is missing Name"));
        };
        if !crate::native::managed_qos_name(name, restore_names) {
            continue;
        }
        if row
            .string("__PATH")
            .is_none_or(|path| path.trim().is_empty())
        {
            return Err(qos::inventory_error(
                "managed QoS provider row is missing __PATH",
            ));
        }
        policies.push(qos::parse_policy(ProviderPolicy {
            name,
            app: row.string("AppPathNameMatchCondition"),
            port: row.number("IPPortMatchCondition"),
            protocol: row.number("IPProtocolMatchCondition"),
            dscp: row.number("DSCPAction"),
        })?);
    }
    Ok(policies)
}

const QOS_CLASS: &str = "MSFT_NetQosPolicySettingData";

struct ProviderQos<'a> {
    cim: &'a Session,
    restore_names: &'a [String],
}

impl QosStore for ProviderQos<'_> {
    fn policies(&self) -> Result<Vec<QosPolicySpec>> {
        read_qos(self.cim, self.restore_names)
    }

    fn delete(&self, name: &str) -> Result<()> {
        self.cim
            .query(QOS_CLASS, &["__PATH", "Name"], None)?
            .iter()
            .filter(|row| {
                row.string("Name")
                    .is_some_and(|found| found.eq_ignore_ascii_case(name))
            })
            .try_for_each(|row| self.cim.delete(row))
    }

    fn create(&self, policy: &QosPolicySpec) -> Result<()> {
        create_qos(self.cim, policy)
    }
}

fn create_qos(cim: &Session, policy: &QosPolicySpec) -> Result<()> {
    let mut values = vec![
        ("Name", Value::String(policy.name().into())),
        ("NetworkProfile", Value::Number(0)),
    ];
    if let Some((protocol, port, dscp)) = policy.port_parts() {
        values.push((
            "IPProtocolMatchCondition",
            Value::Number(if protocol == "TCP" { 1 } else { 2 }),
        ));
        values.push(("IPPortMatchCondition", Value::Number(i64::from(port))));
        values.push(("DSCPAction", Value::Number(i64::from(dscp))));
    } else if let Some((app_path, dscp)) = policy.app_parts() {
        values.push(("AppPathNameMatchCondition", Value::String(app_path.into())));
        values.push(("DSCPAction", Value::Number(i64::from(dscp))));
    }
    cim.create(QOS_CLASS, &values)
}

/// The only NIC settings that tuning changes, and therefore the only ones it restores.
const POWER_SAVING_KEYWORDS: [&str; 3] = ["*EEE", "*GreenEthernet", "*PowerSavingMode"];

type NicProperties = HashSet<(String, String)>;

/// The (adapter, keyword) pairs a backup can restore; `None` without NIC data.
fn restorable_properties(bundle: &BackupBundle) -> Result<Option<NicProperties>> {
    let Some(bytes) = bundle.artifact(ArtifactKind::NicAdvanced) else {
        return Ok(None);
    };
    Ok(Some(
        crate::backup::parse_nic_csv(bytes)?
            .into_iter()
            .filter(NicAdvancedRow::has_registry_value)
            .map(|row| (row.adapter, row.registry_keyword))
            .collect(),
    ))
}

/// Switches NIC power saving off where both the backup and the rollback snapshot can
/// restore it; `Warn` when a property was left on.
fn disable_nic_power_saving(
    cim: &Session,
    bundle: &BackupBundle,
    undo: &BackupBundle,
    warnings: &mut Vec<String>,
) -> Result<ComponentStatus> {
    let (Some(backed_up), Some(undoable)) =
        (restorable_properties(bundle)?, restorable_properties(undo)?)
    else {
        warnings.push(
            "backup contains no NIC advanced properties; NIC power saving was not changed".into(),
        );
        return Ok(ComponentStatus::Warn);
    };
    let adapters = physical_up_adapters(cim)?;
    let rows = cim.query(
        "MSFT_NetAdapterAdvancedPropertySettingData",
        &[
            "__PATH",
            "Name",
            "RegistryKeyword",
            "RegistryValue",
            "ValidRegistryValues",
        ],
        None,
    )?;
    let mut skipped = 0;
    let mut status = ComponentStatus::Ok;
    for row in rows {
        let (Some(name), Some(keyword)) = (row.string("Name"), row.string("RegistryKeyword"))
        else {
            continue;
        };
        if !adapters.contains(name) || !POWER_SAVING_KEYWORDS.contains(&keyword) {
            continue;
        }
        let property = (name.to_owned(), keyword.to_owned());
        match crate::native::power_saving(
            row.strings("RegistryValue").unwrap_or_default(),
            row.strings("ValidRegistryValues").unwrap_or_default(),
        ) {
            PowerSaving::AlreadyOff => {}
            PowerSaving::NotOffered => {
                warnings.push(format!(
                    "{keyword} on {name} was not changed because the driver offers no value 0"
                ));
                status = ComponentStatus::Warn;
            }
            PowerSaving::SwitchOff
                if !backed_up.contains(&property) || !undoable.contains(&property) =>
            {
                skipped += 1;
            }
            PowerSaving::SwitchOff => {
                cim.update(&row, &[("RegistryValue", Value::Strings(vec!["0".into()]))])?;
            }
        }
    }
    if skipped > 0 {
        warnings.push(format!(
            "{skipped} NIC power-saving properties are not in the backup and were not changed"
        ));
        status = ComponentStatus::Warn;
    }
    Ok(status)
}

/// Writes back the settings that Apply changes; the backup lists all others for reference.
/// `try_all` goes on after a failure, as a rollback should.
fn restore_nic(
    cim: &Session,
    desired: &[NicAdvancedRow],
    try_all: bool,
    warnings: &mut Vec<String>,
) -> Result<ComponentStatus> {
    let rows = cim.query(
        "MSFT_NetAdapterAdvancedPropertySettingData",
        &["__PATH", "Name", "RegistryKeyword", "RegistryValue"],
        None,
    )?;
    let mut skipped = Vec::new();
    let mut unusable = 0;
    let mut failures = Vec::new();
    for value in desired {
        if !POWER_SAVING_KEYWORDS.contains(&value.registry_keyword.as_str()) {
            continue;
        }
        if !value.has_registry_value() {
            unusable += 1;
            continue;
        }
        let Some(row) = rows.iter().find(|row| {
            row.string("Name") == Some(value.adapter.as_str())
                && row.string("RegistryKeyword") == Some(value.registry_keyword.as_str())
        }) else {
            // The adapter or property is gone (e.g. backed up docked, restored undocked).
            skipped.push(format!("{} on {}", value.registry_keyword, value.adapter));
            continue;
        };
        // Unchanged rows are skipped, because writing one can restart the adapter.
        if row
            .strings("RegistryValue")
            .is_some_and(|values| join_registry_values(values) == value.registry_value)
        {
            continue;
        }
        let values = Value::Strings(split_registry_values(&value.registry_value));
        match cim.update(row, &[("RegistryValue", values)]) {
            Err(error) if try_all => failures.push(format!(
                "{} on {}: {error}",
                value.registry_keyword, value.adapter
            )),
            result => result?,
        }
    }
    if !failures.is_empty() {
        return Err(TuningError::BackupInvalid(failures.join("; ")));
    }
    let status = skipped_status(&skipped, "NIC properties", warnings);
    if unusable == 0 {
        return Ok(status);
    }
    warnings.push(format!(
        "{unusable} NIC properties were not restored because the backup, made by an older version, holds no usable value for them"
    ));
    Ok(ComponentStatus::Warn)
}

fn skipped_status(skipped: &[String], what: &str, warnings: &mut Vec<String>) -> ComponentStatus {
    if skipped.is_empty() {
        return ComponentStatus::Ok;
    }
    warnings.push(format!(
        "{what} that no longer exist were not restored: {}",
        skipped.join(", ")
    ));
    ComponentStatus::Warn
}

/// Switches only what differs. Tuning never changes RSC, so an adapter that refuses is a
/// warning and does not undo the rest.
fn restore_rsc(
    cim: &Session,
    desired: &[RscRow],
    warnings: &mut Vec<String>,
) -> Result<ComponentStatus> {
    const CLASS: &str = "MSFT_NetAdapterRscSettingData";
    let rows = cim.query(
        CLASS,
        &["__PATH", "Name", "IPv4Enabled", "IPv6Enabled"],
        None,
    )?;
    let mut missing = Vec::new();
    let mut status = ComponentStatus::Ok;
    for value in desired {
        let Some(row) = rows
            .iter()
            .find(|row| row.string("Name") == Some(value.name.as_str()))
        else {
            missing.push(value.name.clone());
            continue;
        };
        let changed = match (row.boolean("IPv4Enabled"), row.boolean("IPv6Enabled")) {
            (Some(ipv4), Some(ipv6)) => ["Enable", "Disable"]
                .into_iter()
                .zip(value.changes_from(ipv4, ipv6))
                .filter(|(_, (ipv4, ipv6))| *ipv4 || *ipv6)
                .try_for_each(|(method, (ipv4, ipv6))| {
                    let families = [("IPv4", Value::Bool(ipv4)), ("IPv6", Value::Bool(ipv6))];
                    cim.invoke(row, CLASS, method, &families)
                })
                .map_err(|error| error.to_string()),
            _ => Err("its current state is not readable".into()),
        };
        if let Err(reason) = changed {
            warnings.push(format!("RSC on {} was not restored: {reason}", value.name));
            status = ComponentStatus::Warn;
        }
    }
    if skipped_status(&missing, "RSC adapters", warnings) == ComponentStatus::Warn {
        status = ComponentStatus::Warn;
    }
    Ok(status)
}

fn physical_up_adapters(cim: &Session) -> Result<HashSet<String>> {
    let rows = cim.query(
        "MSFT_NetAdapter",
        &["Name", "HardwareInterface", "InterfaceOperationalStatus"],
        // `Status` is the generic CIM text ("OK"); "Up" is what Get-NetAdapter prints.
        Some("HardwareInterface = TRUE AND InterfaceOperationalStatus = 1"),
    )?;
    rows.into_iter()
        .map(|row| {
            row.string("Name")
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| TuningError::Native {
                    operation: "read physical adapter inventory",
                    code: -1,
                    message: "provider returned an adapter without a name".into(),
                })
        })
        .collect()
}

fn nic_csv(
    cim: &Session,
    adapters: &HashSet<String>,
    warnings: &mut Vec<String>,
) -> Result<Vec<u8>> {
    let rows = cim.query(
        "MSFT_NetAdapterAdvancedPropertySettingData",
        &[
            "Name",
            "DisplayName",
            "RegistryKeyword",
            "DisplayValue",
            "RegistryValue",
        ],
        None,
    )?;
    let csv = crate::backup::write_nic_csv(
        rows.into_iter()
            .filter(|row| {
                row.string("Name")
                    .is_some_and(|name| adapters.contains(name))
            })
            .map(|row| NicAdvancedRow {
                adapter: row.string("Name").unwrap_or_default().into(),
                display_name: row.string("DisplayName").unwrap_or_default().into(),
                registry_keyword: row.string("RegistryKeyword").unwrap_or_default().into(),
                display_value: row.string("DisplayValue").unwrap_or_default().into(),
                registry_value: row
                    .strings("RegistryValue")
                    .map(join_registry_values)
                    .unwrap_or_default(),
            }),
    )?;
    // Apply changes only backed-up properties, so a skipped row is never changed.
    if csv.skipped > 0 {
        warnings.push(format!(
            "{} NIC properties without a registry value were not backed up",
            csv.skipped
        ));
    }
    if csv.truncated > 0 {
        warnings.push(format!(
            "NIC backup is limited to {} properties; {} more were not backed up",
            crate::backup::MAX_NIC_ROWS,
            csv.truncated
        ));
    }
    Ok(csv.bytes)
}

fn rsc_csv(
    cim: &Session,
    adapters: &HashSet<String>,
    warnings: &mut Vec<String>,
) -> Result<Vec<u8>> {
    let found = cim.query(
        "MSFT_NetAdapterRscSettingData",
        &["Name", "IPv4Enabled", "IPv6Enabled"],
        None,
    )?;
    let mut rows = Vec::new();
    for row in &found {
        let Some(name) = row.string("Name").filter(|name| adapters.contains(*name)) else {
            continue;
        };
        let (Some(ipv4_enabled), Some(ipv6_enabled)) =
            (row.boolean("IPv4Enabled"), row.boolean("IPv6Enabled"))
        else {
            warnings.push(format!(
                "RSC on {name} was not backed up because its state is not readable"
            ));
            continue;
        };
        rows.push(RscRow {
            name: name.into(),
            ipv4_enabled,
            ipv6_enabled,
        });
    }
    let limit = crate::backup::MAX_RSC_ROWS;
    if rows.len() > limit {
        // Tuning never changes RSC; adapters past the cap keep their state on Restore.
        warnings.push(format!(
            "RSC backup is limited to {limit} adapters; {} more were not backed up",
            rows.len() - limit
        ));
        rows.truncate(limit);
    }
    crate::backup::write_rsc_csv(&rows)
}

fn registry_export(groups: RegistryGroups) -> Result<String> {
    let mut values = Vec::new();
    for (key, names) in groups {
        let entries = names
            .iter()
            .map(|(name, string)| Ok((*name, read_registry(key, name, *string)?)))
            .collect::<Result<Vec<_>>>()?;
        values.push((*key, entries));
    }
    crate::backup::render_registry_export(&values)
}

fn restore_registry(values: RegistryBackup) -> Result<()> {
    for (full_key, entries) in values {
        let key = full_key
            .strip_prefix("HKEY_LOCAL_MACHINE\\")
            .ok_or_else(|| TuningError::BackupInvalid("registry key outside HKLM".into()))?;
        for (name, value) in entries {
            match value {
                RegistryValue::Missing => delete_registry_value(key, &name)?,
                RegistryValue::Dword(value) => set_registry_dword(key, &name, value)?,
                RegistryValue::String(value) => set_registry_string(key, &name, &value)?,
            }
        }
    }
    Ok(())
}

struct RegistryKey(HKEY);
impl Drop for RegistryKey {
    fn drop(&mut self) {
        unsafe {
            RegCloseKey(self.0);
        }
    }
}

fn open_registry(path: &str, write: bool, create: bool) -> Result<RegistryKey> {
    let mut key = std::ptr::null_mut();
    let access = KEY_WOW64_64KEY
        | if write {
            KEY_SET_VALUE | KEY_QUERY_VALUE
        } else {
            KEY_QUERY_VALUE
        };
    let status = unsafe {
        if create {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                wide(path).as_ptr(),
                0,
                std::ptr::null_mut(),
                REG_OPTION_NON_VOLATILE,
                access,
                std::ptr::null(),
                &mut key,
                std::ptr::null_mut(),
            )
        } else {
            RegOpenKeyExW(HKEY_LOCAL_MACHINE, wide(path).as_ptr(), 0, access, &mut key)
        }
    };
    if status != ERROR_SUCCESS {
        return Err(win32("open registry key", status));
    }
    Ok(RegistryKey(key))
}

fn read_registry(path: &str, name: &str, string: bool) -> Result<RegistryValue> {
    let Some((kind, bytes)) = read_registry_raw(path, name)? else {
        return Ok(RegistryValue::Missing);
    };
    if string && kind == REG_SZ && bytes.len().is_multiple_of(2) {
        let words = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>();
        return Ok(RegistryValue::String(
            String::from_utf16_lossy(&words)
                .trim_end_matches('\0')
                .into(),
        ));
    }
    if !string && kind == REG_DWORD && bytes.len() >= 4 {
        return Ok(RegistryValue::Dword(u32::from_le_bytes(
            bytes[..4].try_into().expect("length checked"),
        )));
    }
    Err(TuningError::BackupInvalid(format!(
        "registry value {name} has an unexpected type"
    )))
}

fn read_registry_raw(path: &str, name: &str) -> Result<Option<(u32, Vec<u8>)>> {
    let key = match open_registry(path, false, false) {
        Ok(key) => key,
        Err(TuningError::Native { code, .. }) if code == i64::from(ERROR_FILE_NOT_FOUND) => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let mut kind = 0;
    let mut size = 0;
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            wide(name).as_ptr(),
            std::ptr::null(),
            &mut kind,
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS {
        return Err(win32("query registry value", status));
    }
    if size > 64 * 1024 {
        return Err(TuningError::BackupInvalid(format!(
            "registry value {name} exceeds 64 KiB"
        )));
    }
    let mut bytes = vec![0_u8; size as usize];
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            wide(name).as_ptr(),
            std::ptr::null(),
            &mut kind,
            bytes.as_mut_ptr(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(win32("read registry value", status));
    }
    bytes.truncate(size as usize);
    Ok(Some((kind, bytes)))
}

fn inspect_local_qos_enabled() -> Option<bool> {
    match read_registry_raw(TCPIP_QOS, "Do not use NLA") {
        Ok(Some((REG_SZ, bytes))) if bytes.len().is_multiple_of(2) => {
            let words = bytes
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect::<Vec<_>>();
            Some(String::from_utf16_lossy(&words).trim_end_matches('\0') == "1")
        }
        Ok(Some((REG_DWORD, bytes))) if bytes.len() >= 4 => {
            Some(u32::from_le_bytes(bytes[..4].try_into().expect("length checked")) == 1)
        }
        Ok(_) | Err(_) => None,
    }
}

fn set_registry_dword(path: &str, name: &str, value: u32) -> Result<()> {
    let key = open_registry(path, true, true)?;
    let bytes = value.to_le_bytes();
    let status =
        unsafe { RegSetValueExW(key.0, wide(name).as_ptr(), 0, REG_DWORD, bytes.as_ptr(), 4) };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(win32("set registry DWORD", status))
    }
}

fn set_registry_string(path: &str, name: &str, value: &str) -> Result<()> {
    let key = open_registry(path, true, true)?;
    let words = wide(value);
    let status = unsafe {
        RegSetValueExW(
            key.0,
            wide(name).as_ptr(),
            0,
            REG_SZ,
            words.as_ptr().cast(),
            u32::try_from(words.len() * 2).expect("bounded"),
        )
    };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(win32("set registry string", status))
    }
}

fn delete_registry_value(path: &str, name: &str) -> Result<()> {
    let key = match open_registry(path, true, false) {
        Ok(key) => key,
        Err(TuningError::Native { code, .. }) if code == i64::from(ERROR_FILE_NOT_FOUND) => {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let status = unsafe { RegDeleteValueW(key.0, wide(name).as_ptr()) };
    if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(win32("delete registry value", status))
    }
}

fn active_power_plan() -> Result<String> {
    let mut pointer = std::ptr::null_mut();
    let status = unsafe { PowerGetActiveScheme(std::ptr::null_mut(), &mut pointer) };
    if status != ERROR_SUCCESS {
        return Err(win32("read active power plan", status));
    }
    // SAFETY: on success PowerGetActiveScheme stores a valid, LocalAlloc'd GUID
    // pointer; `as_ref` turns a null result into `None` before any read.
    let Some(guid) = (unsafe { pointer.as_ref() }).copied() else {
        return Err(win32("read active power plan", ERROR_INVALID_DATA));
    };
    unsafe { LocalFree(pointer.cast()) };
    Ok(format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        guid.data1,
        guid.data2,
        guid.data3,
        guid.data4[0],
        guid.data4[1],
        guid.data4[2],
        guid.data4[3],
        guid.data4[4],
        guid.data4[5],
        guid.data4[6],
        guid.data4[7]
    ))
}

/// Many PCs lack the High performance scheme, and a backed-up scheme can be gone, so a
/// failure here is a warning and does not undo the other components.
fn activate_power_plan(value: &str, warnings: &mut Vec<String>) -> ComponentStatus {
    match set_power_plan(value) {
        Ok(()) => ComponentStatus::Ok,
        Err(error) => {
            warnings.push(format!("power plan {value} was not activated: {error}"));
            ComponentStatus::Warn
        }
    }
}

fn set_power_plan(value: &str) -> Result<()> {
    let id = uuid::Uuid::parse_str(
        value.trim_matches(|c: char| c.is_whitespace() || c == '{' || c == '}'),
    )
    .map_err(|_| TuningError::BackupInvalid("power plan GUID is invalid".into()))?;
    let (data1, data2, data3, data4) = id.as_fields();
    let guid = GUID {
        data1,
        data2,
        data3,
        data4: *data4,
    };
    let status = unsafe { PowerSetActiveScheme(std::ptr::null_mut(), &guid) };
    if status == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(win32("set active power plan", status))
    }
}

pub(super) fn staging_parent() -> Result<PathBuf> {
    let base = program_data();
    validate_backup_parent(&base)?;
    let privileged = base.join("NetworkLantern-Privileged");
    initialize_protected_directory(&privileged)?;
    let staging = privileged.join("RestoreStaging");
    initialize_protected_directory(&staging)?;
    Ok(staging)
}

pub(super) fn validate_backup_parent(path: &Path) -> Result<()> {
    let mut cursor = Some(path);
    while let Some(ancestor) = cursor {
        if ancestor.exists() {
            reject_reparse(ancestor)?;
            let sddl = path_sddl(
                ancestor,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            )?;
            if !super::trusted_backup_owner(&sddl) {
                return Err(TuningError::BackupInvalid(format!(
                    "backup ancestor is not owned by SYSTEM, Administrators, or TrustedInstaller: {}",
                    ancestor.display()
                )));
            }
            if super::grants_untrusted_takeover(&sddl) {
                return Err(TuningError::BackupInvalid(format!(
                    "an account other than SYSTEM and Administrators may delete this parent folder of the backup, change its permissions or take ownership: {}",
                    ancestor.display()
                )));
            }
        }
        cursor = ancestor.parent();
    }
    Ok(())
}

fn initialize_protected_directory(path: &Path) -> Result<()> {
    if path.exists() {
        return validate_protected(path);
    }
    create_protected_directory(path)?;
    validate_protected(path)
}

const PROTECTED_SDDL: &str = "O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)";

fn protected_descriptor() -> Result<PSECURITY_DESCRIPTOR> {
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide(PROTECTED_SDDL).as_ptr(),
            1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(win32("create protected DACL", unsafe {
            windows_sys::Win32::Foundation::GetLastError()
        }));
    }
    Ok(descriptor)
}

/// Creates a folder with its final access rules in one step. A crash can then not leave
/// one behind with inherited rules, which every later run would refuse.
pub(super) fn create_protected_directory(path: &Path) -> Result<()> {
    let descriptor = protected_descriptor()?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let name = wide_os(path);
    let created = unsafe {
        windows_sys::Win32::Storage::FileSystem::CreateDirectoryW(name.as_ptr(), &attributes)
    };
    let code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    unsafe { LocalFree(descriptor.cast()) };
    if created == 0 {
        return Err(win32("create protected directory", code));
    }
    Ok(())
}

pub(super) fn validate_staging_chain(path: &Path) -> Result<()> {
    let base = program_data();
    let privileged = base.join("NetworkLantern-Privileged");
    let root = privileged.join("RestoreStaging");
    if !path.starts_with(&root) {
        return Err(TuningError::BackupInvalid(
            "restore staging path moved outside its trusted root".into(),
        ));
    }
    validate_backup_parent(&base)?;
    validate_protected(&privileged)?;
    validate_protected(&root)?;
    let relative = path.strip_prefix(&root).expect("prefix checked");
    let mut current = root;
    for component in relative.components() {
        current.push(component.as_os_str());
        validate_protected(&current)?;
    }
    Ok(())
}
pub(super) fn protect(path: &Path) -> Result<()> {
    reject_reparse(path)?;
    let descriptor = protected_descriptor()?;
    let mut owner: PSID = std::ptr::null_mut();
    let mut group: PSID = std::ptr::null_mut();
    let mut owner_defaulted = 0;
    let mut group_defaulted = 0;
    let mut present = 0;
    let mut defaulted = 0;
    let mut dacl = std::ptr::null_mut();
    if unsafe { GetSecurityDescriptorOwner(descriptor, &mut owner, &mut owner_defaulted) } == 0
        || unsafe { GetSecurityDescriptorGroup(descriptor, &mut group, &mut group_defaulted) } == 0
    {
        unsafe { LocalFree(descriptor.cast()) };
        return Err(win32("read protected owner and group", unsafe {
            windows_sys::Win32::Foundation::GetLastError()
        }));
    }
    if unsafe {
        windows_sys::Win32::Security::GetSecurityDescriptorDacl(
            descriptor,
            &mut present,
            &mut dacl,
            &mut defaulted,
        )
    } == 0
        || present == 0
    {
        unsafe { LocalFree(descriptor.cast()) };
        return Err(win32("read protected DACL", unsafe {
            windows_sys::Win32::Foundation::GetLastError()
        }));
    }
    let status = unsafe {
        SetNamedSecurityInfoW(
            wide_os(path).as_mut_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | GROUP_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            owner,
            group,
            dacl,
            std::ptr::null(),
        )
    };
    unsafe { LocalFree(descriptor.cast()) };
    if status != ERROR_SUCCESS {
        return Err(win32("apply protected DACL", status));
    }
    validate_protected(path)
}

pub(super) fn validate_protected(path: &Path) -> Result<()> {
    reject_reparse(path)?;
    let mut descriptor = std::ptr::null_mut();
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide_os(path).as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(win32("read protected path ACL", status));
    }
    let mut control = 0;
    let mut revision = 0;
    let ok = unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) };
    if ok == 0 || control & SE_DACL_PROTECTED == 0 {
        unsafe { LocalFree(descriptor.cast()) };
        return Err(TuningError::BackupInvalid(format!(
            "{} inherits access rules; if an interrupted run left it behind, delete it and run again",
            path.display()
        )));
    }
    let sddl = descriptor_sddl(
        descriptor,
        OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
    );
    unsafe { LocalFree(descriptor.cast()) };
    let sddl = sddl?;
    if !super::admin_only(&sddl, path.is_dir()) {
        return Err(TuningError::BackupInvalid(format!(
            "owner, group or access rules of {} differ from Administrators and SYSTEM full control",
            path.display()
        )));
    }
    Ok(())
}

fn path_sddl(path: &Path, information: u32) -> Result<String> {
    let mut descriptor = std::ptr::null_mut();
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide_os(path).as_ptr(),
            SE_FILE_OBJECT,
            information,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(win32("read path security", status));
    }
    let result = descriptor_sddl(descriptor, information);
    unsafe { LocalFree(descriptor.cast()) };
    result
}

fn descriptor_sddl(descriptor: PSECURITY_DESCRIPTOR, information: u32) -> Result<String> {
    let mut string = std::ptr::null_mut();
    let mut length = 0;
    if unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            1,
            information,
            &mut string,
            &mut length,
        )
    } == 0
    {
        return Err(win32("encode path security descriptor", unsafe {
            windows_sys::Win32::Foundation::GetLastError()
        }));
    }
    let value =
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(string, length as usize) })
            .trim_end_matches('\0')
            .to_owned();
    unsafe { LocalFree(string.cast()) };
    Ok(value)
}

fn reject_reparse(path: &Path) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    let metadata = fs::symlink_metadata(path)
        .map_err(|source| TuningError::io("inspect protected path", source))?;
    if metadata.file_attributes() & 0x400 != 0 || metadata.file_type().is_symlink() {
        return Err(TuningError::BackupInvalid(format!(
            "protected path is a reparse point: {}",
            path.display()
        )));
    }
    Ok(())
}

struct WindowsPublicationFs;

impl PublicationFs for WindowsPublicationFs {
    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn validate(&self, path: &Path) -> Result<FileIdentity> {
        let before = trusted_io::directory_identity(path)?;
        crate::backup::reject_foreign_files(path, &validate_backup_bundle(path)?)?;
        let after = trusted_io::directory_identity(path)?;
        if before != after {
            return Err(TuningError::BackupInvalid(format!(
                "backup directory was replaced during validation: {}",
                path.display()
            )));
        }
        Ok(after)
    }

    fn identity(&self, path: &Path) -> Result<FileIdentity> {
        trusted_io::directory_identity(path)
    }

    fn rename(&self, from: &Path, to: &Path, expected: FileIdentity) -> Result<()> {
        if trusted_io::directory_identity(from)? != expected {
            return Err(TuningError::BackupInvalid(format!(
                "backup directory was replaced before rename: {}",
                from.display()
            )));
        }
        let from = wide_os(from);
        let to = wide_os(to);
        if unsafe {
            windows_sys::Win32::Storage::FileSystem::MoveFileExW(
                from.as_ptr(),
                to.as_ptr(),
                windows_sys::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(win32("rename backup directory", unsafe {
                windows_sys::Win32::Foundation::GetLastError()
            }));
        }
        Ok(())
    }

    fn remove_if_identity(&self, path: &Path, identity: FileIdentity) -> Result<()> {
        trusted_io::remove_owned_directory(path, identity)
    }

    fn entries(&self, parent: &Path) -> Result<Vec<PathBuf>> {
        let list = |source| TuningError::io("list backup parent", source);
        match fs::read_dir(parent) {
            Ok(entries) => entries
                .map(|entry| Ok(entry.map_err(list)?.path()))
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(list(error)),
        }
    }

    fn sync_parent(&self, parent: &Path) -> Result<()> {
        TrustedDirectory::open(parent, "open backup parent for flush")?.sync()
    }
}

struct OwnedPublicationTree {
    path: PathBuf,
    identity: FileIdentity,
    armed: bool,
}

impl OwnedPublicationTree {
    fn new(path: PathBuf) -> Result<Self> {
        let identity = trusted_io::directory_identity(&path)?;
        Ok(Self {
            path,
            identity,
            armed: true,
        })
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for OwnedPublicationTree {
    fn drop(&mut self) {
        if self.armed {
            let _ = trusted_io::remove_owned_directory(&self.path, self.identity);
        }
    }
}

struct ProtectedBackupFile {
    path: PathBuf,
    file: Option<File>,
    identity: Option<FileIdentity>,
}

impl DurableFile for ProtectedBackupFile {
    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        self.file
            .as_mut()
            .expect("backup file is writable")
            .write_all(bytes)
            .map_err(|source| TuningError::io("write backup artifact", source))
    }

    fn flush(&mut self) -> Result<()> {
        self.file
            .as_ref()
            .expect("backup file is writable")
            .sync_all()
            .map_err(|source| TuningError::io("flush backup artifact", source))
    }

    fn protect(&mut self) -> Result<()> {
        protect(&self.path)?;
        let identity = trusted_io::file_identity(
            self.file.as_ref().expect("backup file is writable"),
            "identify written backup file",
        )?;
        self.file.take();
        let file = trusted_io::open_retained_file(&self.path, "reopen protected backup file")?;
        if trusted_io::file_identity(&file, "identify protected backup file")? != identity {
            return Err(TuningError::BackupInvalid(
                "backup file was replaced while applying protection".into(),
            ));
        }
        self.identity = Some(identity);
        self.file = Some(file);
        Ok(())
    }

    fn read_back(&mut self, maximum: u64) -> Result<Vec<u8>> {
        let file = self.file.as_ref().expect("backup file is protected");
        if trusted_io::file_identity(file, "identify protected backup file")?
            != self.identity.expect("backup file identity is recorded")
            || !trusted_io::identity_matches_path(file, &self.path)?
        {
            return Err(TuningError::BackupInvalid(
                "backup file was replaced before verification".into(),
            ));
        }
        trusted_io::read_retained_bounded(file, maximum, "verify backup artifact bytes")
    }
}

fn write_protected(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|source| TuningError::io("create backup artifact", source))?;
    let mut file = ProtectedBackupFile {
        path: path.to_path_buf(),
        file: Some(file),
        identity: None,
    };
    persist::persist_exact(&mut file, bytes)
}

fn check_cancel(cancellation: &CancellationToken) -> Result<()> {
    if cancellation.is_cancelled() {
        Err(TuningError::Cancelled)
    } else {
        Ok(())
    }
}

fn win32(operation: &'static str, code: u32) -> TuningError {
    TuningError::Native {
        operation,
        code: i64::from(code),
        message: std::io::Error::from_raw_os_error(code as i32).to_string(),
    }
}

fn wide(value: &str) -> Vec<u16> {
    OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}
fn wide_os(value: &Path) -> Vec<u16> {
    value
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}
