use super::{CanonicalMessage, StorageRevision, StorageService, StorageWriterLease, lock_for_read};
use anyhow::{Result, ensure};

impl StorageService {
    /// Continue a writer read without rebuilding usage, model context and
    /// interruptions for every page. Check both fences under the same lock as
    /// the Arc capture; no cursor or read pin survives the callback.
    pub fn with_pinned_resume_history<T>(
        &self,
        lease: &StorageWriterLease,
        revision: StorageRevision,
        cancelled: &dyn Fn() -> bool,
        encode: impl FnOnce(&[CanonicalMessage]) -> Result<T>,
    ) -> Result<T> {
        let rows = {
            let mut state = lock_for_read(&self.state, cancelled)?;
            let fold = state.writer_fold(lease)?;
            ensure!(
                fold.revision() == revision,
                "resume writer revision changed"
            );
            fold.validation.history_snapshot()
        };
        ensure!(!cancelled(), "storage read canceled");
        encode(&rows)
    }
}
