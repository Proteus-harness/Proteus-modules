//! One fixed-size SHA-256 state per append lineage, never a copy of the input.
//! Each read pins its validated rows and its lineage under the same lock.
use super::*;
use ring::digest::{Context, SHA256};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Default)]
pub(crate) struct HistoryDigest(OnceLock<Arc<Prefix>>);

#[derive(Default)]
pub(crate) struct Prefix(Mutex<Option<(usize, Context)>>);

impl HistoryDigest {
    pub(crate) fn pin(&self) -> Arc<Prefix> {
        self.0.get_or_init(Arc::default).clone()
    }
}

impl Prefix {
    pub(crate) fn digest(
        &self,
        rows: &[CanonicalMessage],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<String> {
        // A slower, older pin may finish after a newer append. Do not
        // truncate its receipt or attempt to run a digest backwards.
        let cached = self.0.lock().unwrap().clone();
        let (start, mut sha) = cached
            .filter(|(n, _)| *n <= rows.len())
            .unwrap_or_else(|| (0, Context::new(&SHA256)));
        for row in &rows[start..] {
            anyhow::ensure!(!cancelled(), "storage read canceled");
            sha.update(&proteus_session_semantics::history_message_sha256(row)?);
        }
        if start < rows.len() {
            let mut slot = self.0.lock().unwrap();
            if slot.as_ref().is_none_or(|(n, _)| *n < rows.len()) {
                *slot = Some((rows.len(), sha.clone()));
            }
        }
        Ok(crate::io::digest_hex(sha.finish()))
    }
}
