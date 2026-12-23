use super::trusted_io::{FileIdentity, PREVIOUS_PREFIX, after_unique_prefix};
use crate::{Result, TuningError};
use std::path::{Path, PathBuf};

pub(crate) trait PublicationFs {
    fn exists(&self, path: &Path) -> bool;
    fn identity(&self, path: &Path) -> Result<FileIdentity>;
    fn validate(&self, path: &Path) -> Result<FileIdentity>;
    fn rename(&self, from: &Path, to: &Path, expected: FileIdentity) -> Result<()>;
    fn remove_if_identity(&self, path: &Path, identity: FileIdentity) -> Result<()>;
    fn sync_parent(&self, parent: &Path) -> Result<()>;
    /// The entries of `parent`; none when it does not exist.
    fn entries(&self, parent: &Path) -> Result<Vec<PathBuf>>;
}

/// Where a backup is set aside while its replacement moves in. The name records the
/// folder it was, so that an interrupted replacement can be undone.
pub(crate) fn previous_path(parent: &Path, destination: &Path, unique: &str) -> Result<PathBuf> {
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| TuningError::BackupInvalid("backup folder has no usable name".into()))?;
    Ok(parent.join(format!("{PREVIOUS_PREFIX}{unique}-{name}")))
}

fn is_previous_of(path: &Path, destination: &Path) -> bool {
    let name = |path: &Path| path.file_name()?.to_str().map(str::to_owned);
    let (Some(path), Some(destination)) = (name(path), name(destination)) else {
        return false;
    };
    after_unique_prefix(&path, PREVIOUS_PREFIX)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|name| name.eq_ignore_ascii_case(&destination))
}

/// Puts a backup back that an interrupted replacement had set aside, and returns where it
/// was. Without this, Restore would find no backup and Apply would record the tuned
/// state as the original one.
pub(crate) fn recover_interrupted(
    fs: &impl PublicationFs,
    parent: &Path,
    destination: &Path,
) -> Result<Option<PathBuf>> {
    if fs.exists(destination) {
        return Ok(None);
    }
    let mut set_aside = fs.entries(parent)?;
    set_aside.retain(|path| is_previous_of(path, destination));
    match set_aside.as_slice() {
        [] => Ok(None),
        [previous] => {
            let identity = fs.validate(previous)?;
            fs.rename(previous, destination, identity)?;
            fs.sync_parent(parent)?;
            Ok(Some(previous.clone()))
        }
        several => Err(TuningError::BackupInvalid(format!(
            "{} is missing and several earlier backups were set aside; rename the right one to it: {}",
            destination.display(),
            several
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

struct PublicationPaths<'a> {
    parent: &'a Path,
    destination: &'a Path,
    previous: &'a Path,
    quarantine: &'a Path,
}

/// Replaces `destination` with an already complete staging directory.
///
/// Every destructive step is identity checked by the implementation. A failed
/// validation or durability barrier quarantines the new tree and restores the
/// old tree before returning an error. Returns a warning when the new backup is
/// in place but the old one could not be removed.
pub(crate) fn replace_verified(
    fs: &impl PublicationFs,
    parent: &Path,
    staging: &Path,
    destination: &Path,
    previous: &Path,
    quarantine: &Path,
) -> Result<Option<String>> {
    let paths = PublicationPaths {
        parent,
        destination,
        previous,
        quarantine,
    };
    if fs.exists(previous) || fs.exists(quarantine) {
        return Err(TuningError::BackupInvalid(
            "backup publication path collision".into(),
        ));
    }
    let staging_identity = fs.validate(staging)?;
    let prior = if fs.exists(destination) {
        Some(fs.validate(destination)?)
    } else {
        None
    };

    if let Some(prior_identity) = prior {
        fs.rename(destination, previous, prior_identity)?;
        if let Err(error) = fs.sync_parent(parent) {
            return Err(rollback_before_publish(fs, &paths, prior, error));
        }
    }

    if let Err(error) = fs.rename(staging, destination, staging_identity) {
        return Err(rollback_before_publish(fs, &paths, prior, error));
    }

    let published = fs
        .validate(destination)
        .and_then(|identity| {
            if identity != staging_identity {
                Err(TuningError::BackupInvalid(
                    "published backup identity differs from verified staging".into(),
                ))
            } else {
                Ok(())
            }
        })
        .and_then(|()| fs.sync_parent(parent));
    if let Err(error) = published {
        return Err(quarantine_and_restore(
            fs,
            &paths,
            staging_identity,
            prior,
            error,
        ));
    }

    // The new backup is in place, so a leftover is worth a warning but is no failure.
    let removed = match prior {
        Some(identity) => fs
            .remove_if_identity(previous, identity)
            .and_then(|()| fs.sync_parent(parent)),
        None => Ok(()),
    };
    Ok(removed.err().map(|error| {
        format!(
            "the previous backup at {} could not be removed: {error}",
            previous.display()
        )
    }))
}

fn rollback_before_publish(
    fs: &impl PublicationFs,
    paths: &PublicationPaths<'_>,
    prior: Option<FileIdentity>,
    cause: TuningError,
) -> TuningError {
    if !fs.exists(paths.previous) {
        return cause;
    }
    let Some(prior) = prior else {
        return recovery_message(
            cause,
            &format!(
                "unexpected previous backup appeared during rollback at {}",
                paths.previous.display()
            ),
        );
    };
    match fs
        .rename(paths.previous, paths.destination, prior)
        .and_then(|()| fs.sync_parent(paths.parent))
    {
        Ok(()) => cause,
        Err(rollback) => previous_retained(cause, paths, rollback),
    }
}

fn quarantine_and_restore(
    fs: &impl PublicationFs,
    paths: &PublicationPaths<'_>,
    staging_identity: FileIdentity,
    prior: Option<FileIdentity>,
    cause: TuningError,
) -> TuningError {
    match fs.identity(paths.destination) {
        Ok(identity) if identity == staging_identity => {}
        Ok(_) => {
            return recovery_message(
                cause,
                &format!(
                    "published path was replaced before quarantine; previous backup retained at {}",
                    paths.previous.display()
                ),
            );
        }
        Err(error) => return recovery_error(cause, "revalidate failed publication", error),
    }
    if let Err(error) = fs
        .rename(paths.destination, paths.quarantine, staging_identity)
        .and_then(|()| fs.sync_parent(paths.parent))
    {
        return recovery_error(
            cause,
            &format!(
                "quarantine failed publication; previous backup retained at {}",
                paths.previous.display()
            ),
            error,
        );
    }
    let failed = format!(
        "the failed backup is kept at {}",
        paths.quarantine.display()
    );
    if fs.exists(paths.previous) {
        let Some(prior) = prior else {
            return recovery_message(cause, "unexpected previous backup appeared during recovery");
        };
        if let Err(error) = fs
            .rename(paths.previous, paths.destination, prior)
            .and_then(|()| fs.sync_parent(paths.parent))
        {
            return previous_retained(cause, paths, error);
        }
    }
    TuningError::BackupInvalid(format!("{cause}; {failed}"))
}

fn previous_retained(
    cause: TuningError,
    paths: &PublicationPaths<'_>,
    error: TuningError,
) -> TuningError {
    recovery_error(
        cause,
        &format!(
            "restore previous backup, which is retained at {}",
            paths.previous.display()
        ),
        error,
    )
}

fn recovery_error(cause: TuningError, operation: &str, recovery: TuningError) -> TuningError {
    recovery_message(cause, &format!("{operation}: {recovery}"))
}

fn recovery_message(cause: TuningError, recovery: &str) -> TuningError {
    TuningError::BackupInvalid(format!(
        "backup publication failed: {cause}; recovery incomplete: {recovery}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        collections::{BTreeMap, BTreeSet},
        path::{Path, PathBuf},
    };

    #[derive(Default)]
    struct FakeFs {
        entries: RefCell<BTreeMap<PathBuf, FileIdentity>>,
        fail: RefCell<BTreeSet<&'static str>>,
        sync_calls: Cell<usize>,
    }

    impl FakeFs {
        fn id(value: u64) -> FileIdentity {
            #[cfg(unix)]
            return FileIdentity {
                device: 1,
                inode: value,
            };
            #[cfg(windows)]
            return FileIdentity {
                volume: 1,
                index: value,
            };
        }

        fn with(prior: bool) -> Self {
            let mut entries = BTreeMap::from([(PathBuf::from("stage"), Self::id(2))]);
            if prior {
                entries.insert(PathBuf::from("final"), Self::id(1));
            }
            Self {
                entries: RefCell::new(entries),
                ..Self::default()
            }
        }

        fn fail(&self, point: &'static str) {
            self.fail.borrow_mut().insert(point);
        }

        fn take_fail(&self, point: &'static str) -> bool {
            self.fail.borrow_mut().remove(point)
        }

        fn has(&self, path: &str, id: u64) -> bool {
            self.entries.borrow().get(Path::new(path)) == Some(&Self::id(id))
        }
    }

    impl PublicationFs for FakeFs {
        fn exists(&self, path: &Path) -> bool {
            self.entries.borrow().contains_key(path)
        }
        fn validate(&self, path: &Path) -> Result<FileIdentity> {
            let identity = self
                .entries
                .borrow()
                .get(path)
                .copied()
                .ok_or_else(|| TuningError::BackupInvalid("missing fake path".into()))?;
            if path == Path::new("final")
                && identity == Self::id(2)
                && self.fail.borrow().contains("validate-final")
            {
                return Err(TuningError::BackupInvalid("injected validation".into()));
            }
            Ok(identity)
        }
        fn identity(&self, path: &Path) -> Result<FileIdentity> {
            self.entries
                .borrow()
                .get(path)
                .copied()
                .ok_or_else(|| TuningError::BackupInvalid("missing fake path".into()))
        }
        fn rename(&self, from: &Path, to: &Path, expected: FileIdentity) -> Result<()> {
            let point = match (from.to_str(), to.to_str()) {
                (Some("stage"), Some("final")) => "rename-publish",
                (Some("previous"), Some("final")) => "rename-rollback",
                (Some("final"), Some("quarantine")) => "rename-quarantine",
                _ => "rename-other",
            };
            if self.take_fail(point) {
                return Err(TuningError::BackupInvalid(format!("injected {point}")));
            }
            if point == "rename-publish" && self.take_fail("replace-source") {
                self.entries
                    .borrow_mut()
                    .insert(from.to_path_buf(), Self::id(99));
            }
            let value = self
                .entries
                .borrow_mut()
                .remove(from)
                .ok_or_else(|| TuningError::BackupInvalid("missing rename source".into()))?;
            if value != expected {
                self.entries.borrow_mut().insert(from.to_path_buf(), value);
                return Err(TuningError::BackupInvalid(
                    "rename source identity changed".into(),
                ));
            }
            if self.entries.borrow().contains_key(to) {
                return Err(TuningError::BackupInvalid("rename collision".into()));
            }
            self.entries.borrow_mut().insert(to.to_path_buf(), value);
            Ok(())
        }
        fn remove_if_identity(&self, path: &Path, identity: FileIdentity) -> Result<()> {
            if self.take_fail("remove") {
                return Err(TuningError::BackupInvalid("injected remove".into()));
            }
            if self.take_fail("replace-before-remove") {
                self.entries
                    .borrow_mut()
                    .insert(path.to_path_buf(), Self::id(99));
            }
            if self.entries.borrow().get(path) != Some(&identity) {
                return Err(TuningError::BackupInvalid(
                    "identity changed before removal".into(),
                ));
            }
            self.entries.borrow_mut().remove(path);
            Ok(())
        }
        fn entries(&self, _: &Path) -> Result<Vec<PathBuf>> {
            Ok(self.entries.borrow().keys().cloned().collect())
        }
        fn sync_parent(&self, _: &Path) -> Result<()> {
            self.sync_calls.set(self.sync_calls.get() + 1);
            if self.take_fail("sync") {
                Err(TuningError::BackupInvalid("injected sync".into()))
            } else {
                Ok(())
            }
        }
    }

    fn replace(fs: &FakeFs) -> Result<Option<String>> {
        replace_verified(
            fs,
            Path::new("parent"),
            Path::new("stage"),
            Path::new("final"),
            Path::new("previous"),
            Path::new("quarantine"),
        )
    }

    #[test]
    fn publish_success_removes_only_original_previous_identity() {
        let fs = FakeFs::with(true);
        assert_eq!(replace(&fs).unwrap(), None);
        assert!(fs.has("final", 2));
        assert!(!fs.exists(Path::new("previous")));
        assert!(fs.sync_calls.get() >= 3);
    }

    #[test]
    fn publish_rename_failure_restores_previous() {
        let fs = FakeFs::with(true);
        fs.fail("rename-publish");
        assert!(replace(&fs).is_err());
        assert!(fs.has("final", 1));
        assert!(fs.has("stage", 2));
    }

    #[test]
    fn failed_final_validation_quarantines_new_and_restores_previous() {
        let fs = FakeFs::with(true);
        fs.fail("validate-final");
        assert!(replace(&fs).is_err());
        assert!(fs.has("final", 1));
        assert!(fs.has("quarantine", 2));
    }

    #[test]
    fn quarantine_failure_keeps_previous_and_reports_incomplete_recovery() {
        let fs = FakeFs::with(true);
        fs.fail("validate-final");
        fs.fail("rename-quarantine");
        let error = replace(&fs).unwrap_err().to_string();
        assert!(error.contains("recovery incomplete"));
        assert!(fs.has("previous", 1));
        assert!(fs.has("final", 2));
    }

    #[test]
    fn rollback_failure_is_reported_and_previous_is_retained() {
        let fs = FakeFs::with(true);
        fs.fail("rename-publish");
        fs.fail("rename-rollback");
        let error = replace(&fs).unwrap_err().to_string();
        assert!(error.contains("recovery incomplete"));
        assert!(error.contains("retained at previous"), "{error}");
        assert!(fs.has("previous", 1));
    }

    #[test]
    fn collision_is_rejected_before_moving_destination() {
        let fs = FakeFs::with(true);
        fs.entries
            .borrow_mut()
            .insert(PathBuf::from("previous"), FakeFs::id(3));
        assert!(replace(&fs).is_err());
        assert!(fs.has("final", 1));
        assert!(fs.has("stage", 2));
    }

    #[test]
    fn durability_failure_rolls_back_and_quarantines_new_tree() {
        let fs = FakeFs::with(false);
        fs.fail("sync");
        assert!(replace(&fs).is_err());
        assert!(!fs.exists(Path::new("final")));
        assert!(fs.has("quarantine", 2));
    }

    #[test]
    fn source_identity_swap_before_publish_is_rejected_and_prior_restored() {
        let fs = FakeFs::with(true);
        fs.fail("replace-source");
        assert!(replace(&fs).is_err());
        assert!(fs.has("final", 1));
        assert!(fs.has("stage", 99));
    }

    #[test]
    fn replaced_previous_tree_is_never_deleted() {
        let fs = FakeFs::with(true);
        fs.fail("replace-before-remove");
        assert!(replace(&fs).unwrap().is_some());
        assert!(fs.has("final", 2));
        assert!(fs.has("previous", 99));
    }

    #[test]
    fn a_leftover_previous_backup_is_a_warning_not_a_failure() {
        let fs = FakeFs::with(true);
        fs.fail("remove");
        let warning = replace(&fs).unwrap().unwrap();
        assert!(warning.contains("previous"), "{warning}");
        assert!(fs.has("final", 2));
        assert!(fs.has("previous", 1));
    }

    #[test]
    fn an_interrupted_replacement_is_undone() {
        let parent = Path::new("");
        let destination = Path::new("NetworkLantern");
        let aside = |digit: char, name: &str| {
            let unique = digit.to_string().repeat(32);
            previous_path(parent, Path::new(name), &unique).unwrap()
        };
        let fs = FakeFs::default();
        let insert = |path: PathBuf, id| {
            fs.entries.borrow_mut().insert(path, FakeFs::id(id));
        };
        insert(aside('0', "Other"), 7);
        let recover = || recover_interrupted(&fs, parent, destination);
        assert_eq!(recover().unwrap(), None);

        insert(aside('1', "NetworkLantern"), 1);
        assert_eq!(recover().unwrap(), Some(aside('1', "NetworkLantern")));
        assert!(fs.has("NetworkLantern", 1));
        assert_eq!(recover().unwrap(), None);

        fs.entries.borrow_mut().remove(destination);
        insert(aside('2', "NetworkLantern"), 2);
        insert(aside('3', "NetworkLantern"), 3);
        assert!(recover().unwrap_err().to_string().contains("several"));
        assert!(!fs.exists(destination));
    }
}
