//! One operation at a time, or a removal: the rule every transport applies.
use crate::{HelperError, Result};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// How long a prepared removal keeps the slot, so that one whose app went away ends by
/// itself. A slower removal is safe, too: it can only interrupt an operation, not overlap it.
const REMOVAL_LIFETIME: Duration = Duration::from_secs(150);

pub(super) struct Admission {
    slot: Arc<Semaphore>,
    /// The slot reserved for a removal, and until when.
    removal: Mutex<Option<(OwnedSemaphorePermit, Instant)>>,
    removal_lifetime: Duration,
}

impl Admission {
    pub(super) fn new() -> Self {
        Self {
            slot: Arc::new(Semaphore::new(1)),
            removal: Mutex::new(None),
            removal_lifetime: REMOVAL_LIFETIME,
        }
    }

    pub(super) fn is_active(&self) -> bool {
        // Drops an expired reservation; a poisoned lock leaves the slot taken.
        drop(self.removal());
        self.slot.available_permits() == 0
    }

    pub(super) fn operation(&self) -> Result<OwnedSemaphorePermit> {
        drop(self.removal()?);
        self.slot
            .clone()
            .try_acquire_owned()
            .map_err(|_| HelperError::Scope("Another helper operation or removal is active".into()))
    }

    /// Reserves the slot for a removal. Asking again is fine and starts the time anew: an
    /// earlier removal may have been interrupted before it could give the slot back.
    pub(super) fn prepare_removal(&self) -> Result<()> {
        let mut removal = self.removal()?;
        let permit = match removal.take() {
            Some((permit, _)) => permit,
            None => self.slot.clone().try_acquire_owned().map_err(|_| {
                HelperError::Scope("An operation is active; helper removal is refused".into())
            })?,
        };
        *removal = Some((permit, Instant::now() + self.removal_lifetime));
        Ok(())
    }

    /// Gives the slot back; false when none was reserved.
    pub(super) fn abort_removal(&self) -> Result<bool> {
        Ok(self.removal()?.take().is_some())
    }

    /// The current reservation; one whose time is over is given up first.
    fn removal(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, Option<(OwnedSemaphorePermit, Instant)>>> {
        let mut removal = self
            .removal
            .lock()
            .map_err(|_| HelperError::Protocol("Removal lock poisoned".into()))?;
        if removal
            .as_ref()
            .is_some_and(|(_, end)| Instant::now() >= *end)
        {
            *removal = None;
        }
        Ok(removal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_removal_can_be_prepared_again_and_excludes_operations() {
        let admission = Admission::new();
        admission.prepare_removal().unwrap();
        admission.prepare_removal().unwrap();
        assert!(admission.is_active());
        assert!(admission.operation().is_err());
        assert!(admission.abort_removal().unwrap());
        assert!(!admission.abort_removal().unwrap());

        let operation = admission.operation().unwrap();
        assert!(admission.prepare_removal().is_err());
        drop(operation);
        assert!(!admission.is_active());
    }

    #[test]
    fn an_abandoned_removal_ends_by_itself() {
        let admission = Admission {
            removal_lifetime: Duration::ZERO,
            ..Admission::new()
        };
        admission.prepare_removal().unwrap();
        assert!(!admission.is_active());
        admission.prepare_removal().unwrap();
        assert!(admission.operation().is_ok());
        assert!(!admission.abort_removal().unwrap());
    }
}
