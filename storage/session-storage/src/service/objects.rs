use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

fn object_path(dir: &Path, sha256: &str, bytes: u64) -> Result<PathBuf> {
    ensure!(
        sha256.len() == 64
            && sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "invalid blob hash"
    );
    ensure!(
        bytes <= SESSION_STORAGE_MAX_BLOB_BYTES,
        "blob exceeds maximum"
    );
    Ok(dir.join("images").join(sha256))
}

// Match the size-hint window used for small journal objects.
const BLOB_READ_HINT_MAX_BYTES: usize = 256 * 1024;

const BASE64_REUSE_MIN: usize = 256 * 1024;
const BASE64_INPUT_BLOCK: usize = 3 * 4096;

fn encode_verified_blob(mut bytes: Vec<u8>) -> String {
    let len = bytes.len();
    if len < BASE64_REUSE_MIN {
        return STANDARD.encode(bytes);
    }

    let encoded_len = base64::encoded_len(len, true).expect("bounded blob's Base64 length");
    bytes.reserve_exact(encoded_len - len);
    bytes.resize(encoded_len, 0);
    let mut scratch = [0; BASE64_INPUT_BLOCK];
    let mut end = len;
    while end != 0 {
        // Aligned input blocks begin on a 3-to-4 boundary. Walk backward so
        // expanding a block never overwrites the remaining input.
        let start = (end - 1) / BASE64_INPUT_BLOCK * BASE64_INPUT_BLOCK;
        let output = start / 3 * 4;
        let encoded = if end <= output {
            let (input, output) = bytes.split_at_mut(output);
            STANDARD.encode_slice(&input[start..end], output)
        } else {
            // Only the overlapping blocks near the beginning need a copy.
            let scratch = &mut scratch[..end - start];
            scratch.copy_from_slice(&bytes[start..end]);
            STANDARD.encode_slice(scratch, &mut bytes[output..])
        };
        encoded.expect("computed padded Base64 output fits");
        end = start;
    }
    String::from_utf8(bytes.into_boxed_slice().into_vec()).expect("standard Base64 emits ASCII")
}

fn delete_completion(
    control: &control::Control,
    lease: &StorageWriterLease,
    operation_id: Uuid,
) -> Result<Option<bool>> {
    let Some(receipt) = control.deletes.get(&operation_id) else {
        return Ok(None);
    };
    ensure!(
        receipt.generation == lease.generation && receipt.session_id == lease.session.session_id,
        "delete operation id conflicts with earlier identity"
    );
    Ok(Some(receipt.complete))
}

fn recover_pending_delete(
    dir: &Path,
    lease: &StorageWriterLease,
    operation_id: Uuid,
) -> Result<Option<(SessionWriteOwnership, control::Control)>> {
    let ownership = SessionWriteOwnership::acquire_slot(dir)?;
    // Another worker can finish the deletion and release the slot before this
    // worker acquires it. Only the ledger read under ownership can authorize it.
    let control = control::load(dir)?;
    if delete_completion(&control, lease, operation_id)?
        .context("pending delete receipt disappeared")?
    {
        return Ok(None);
    }
    Ok(Some((ownership, control)))
}

impl State {
    pub(super) fn put_blob(
        &mut self,
        lease: StorageWriterLease,
        operation_id: Uuid,
        data: String,
        expected: StorageBlobRef,
    ) -> Result<SessionStorageResponse> {
        let dir = self.writer_path(&lease)?;
        let path = object_path(&dir, &expected.sha256, expected.bytes)?;
        let bytes = STANDARD.decode(data)?;
        ensure!(
            bytes.len() as u64 == expected.bytes
                && crate::io::sha256_matches(&bytes, &expected.sha256),
            "blob size/hash mismatch"
        );
        if path.try_exists()? {
            ensure!(
                crate::io::bounded_file_eq(&path, &bytes, SESSION_STORAGE_MAX_BLOB_BYTES as usize)?,
                "content-addressed blob collision"
            );
        } else {
            crate::io::atomic_write(&path, &bytes)?;
        }
        // The receipt only needs the validated descriptor, not the blob body.
        drop(bytes);
        crate::metadata::compare_exchange(
            &dir,
            operation_id,
            format!(".blob-operation-{operation_id}"),
            None,
            Some(serde_json::to_value(&expected)?),
        )?;
        Ok(SessionStorageResponse::Blob {
            blob: expected,
            local_path: Some(std::fs::canonicalize(path)?),
        })
    }
    pub(super) fn read_blob(
        &mut self,
        session: SessionLocator,
        blob: StorageBlobRef,
    ) -> Result<SessionStorageResponse> {
        let dir = self.checked_path(&session)?;
        let bytes = crate::io::bounded_read_with_size_hint(
            &object_path(&dir, &blob.sha256, blob.bytes)?,
            SESSION_STORAGE_MAX_BLOB_BYTES as usize,
            BLOB_READ_HINT_MAX_BYTES,
        )?;
        ensure!(
            bytes.len() as u64 == blob.bytes && crate::io::sha256_matches(&bytes, &blob.sha256),
            "blob size/hash mismatch"
        );
        Ok(SessionStorageResponse::BlobData {
            blob,
            data_base64: encode_verified_blob(bytes),
        })
    }
    pub(super) fn read_blob_by_hash(
        &mut self,
        session: SessionLocator,
        sha256: String,
        max_bytes: u64,
    ) -> Result<SessionStorageResponse> {
        ensure!(
            max_bytes <= SESSION_STORAGE_MAX_BLOB_BYTES,
            "blob read exceeds maximum"
        );
        let dir = self.checked_path(&session)?;
        let path = object_path(&dir, &sha256, 0)?;
        let bytes = crate::io::bounded_read_with_size_hint(
            &path,
            max_bytes as usize,
            BLOB_READ_HINT_MAX_BYTES,
        )?;
        ensure!(
            crate::io::sha256_matches(&bytes, &sha256),
            "blob hash mismatch"
        );
        Ok(SessionStorageResponse::BlobData {
            blob: StorageBlobRef {
                sha256,
                bytes: bytes.len() as u64,
            },
            data_base64: encode_verified_blob(bytes),
        })
    }
    pub(super) fn delete(
        &mut self,
        lease: StorageWriterLease,
        operation_id: Uuid,
    ) -> Result<SessionStorageResponse> {
        let dir = super::locator::parse(&lease.session)?.path;
        let mut control = super::control::load(&dir)?;
        let recovered_ownership = match delete_completion(&control, &lease, operation_id)? {
            Some(true) => return Ok(SessionStorageResponse::Done),
            Some(false) if !self.writers.contains_key(&lease.session) => {
                let Some((ownership, current)) =
                    recover_pending_delete(&dir, &lease, operation_id)?
                else {
                    return Ok(SessionStorageResponse::Done);
                };
                control = current;
                Some(ownership)
            }
            Some(false) => None,
            None => {
                let exclusive = self.writer(&lease)?.tokens.len() == 1;
                self.checked_path(&lease.session)?;
                ensure!(
                    exclusive,
                    "session has other live writer handles; deletion requires exclusive ownership"
                );
                ensure!(
                    control.generation == lease.generation && !control.deleted,
                    "session generation is retired"
                );
                control.deletes.insert(
                    operation_id,
                    super::control::DeleteReceipt {
                        generation: lease.generation,
                        session_id: lease.session.session_id,
                        complete: false,
                    },
                );
                super::control::save(&dir, &control)?;
                None
            }
        };
        ensure!(
            control.generation == lease.generation,
            "session generation is retired"
        );
        // Keep ownership until both directory removal and durable receipt finish.
        self.discard_suspended_writer(&lease.session);
        let writer = self.writers.remove(&lease.session);
        if dir.try_exists()? {
            ensure!(
                identity::resolve_session_identity(&dir)?.session_id == lease.session.session_id,
                "delete target identity changed"
            );
            std::fs::remove_dir_all(&dir)?;
            crate::io::sync_directory(dir.parent().context("session has no parent")?)?;
        }
        control.deleted = true;
        control
            .deletes
            .get_mut(&operation_id)
            .expect("receipt inserted")
            .complete = true;
        super::control::save(&dir, &control)?;
        self.prefixes.remove(&lease.session);
        self.catalog.remove(&lease.session);
        self.snapshots
            .retain(|_, snapshot| snapshot.identity.session != lease.session);
        self.snapshot_order
            .retain(|key| self.snapshots.contains_key(key));
        drop((writer, recovered_ownership));
        Ok(SessionStorageResponse::Done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Fixture;

    #[test]
    fn reused_base64_matches_standard_across_padding_and_block_boundaries() {
        for len in [
            0,
            1,
            2,
            BASE64_REUSE_MIN - 1,
            BASE64_REUSE_MIN,
            BASE64_REUSE_MIN + 1,
            24 * BASE64_INPUT_BLOCK - 1,
            24 * BASE64_INPUT_BLOCK,
            24 * BASE64_INPUT_BLOCK + 1,
        ] {
            let mut bytes = Vec::with_capacity(2 * len);
            bytes.extend((0..len).map(|index| (index.wrapping_mul(31) % 251) as u8));
            let expected = STANDARD.encode(&bytes);
            let actual = encode_verified_blob(bytes);
            assert_eq!(actual, expected);
            if len >= BASE64_REUSE_MIN {
                assert_eq!(actual.capacity(), actual.len());
            }
        }
    }

    #[test]
    fn pending_delete_recovery_rechecks_the_ledger_after_acquiring_ownership() {
        for kind in [BackendKind::Jsonl, BackendKind::Sqlite] {
            let f = Fixture::new(kind);
            let path = f.descriptor.local_path.as_deref().unwrap();
            let operation_id = Uuid::new_v4();
            let mut observed = control::load(path).unwrap();
            observed.deletes.insert(
                operation_id,
                control::DeleteReceipt {
                    generation: f.lease.generation,
                    session_id: f.lease.session.session_id,
                    complete: false,
                },
            );
            control::save(path, &observed).unwrap();
            assert_eq!(
                delete_completion(&observed, &f.lease, operation_id).unwrap(),
                Some(false)
            );

            f.service
                .execute(SessionStorageRequest::ReleaseWriter {
                    lease: f.lease.clone(),
                })
                .unwrap();
            let other = StorageService::new(kind);
            other
                .execute(SessionStorageRequest::Delete {
                    lease: f.lease.clone(),
                    operation_id,
                })
                .unwrap();
            let SessionStorageResponse::Session { descriptor } = other
                .execute(SessionStorageRequest::Create {
                    config_root: f.root.path().to_owned(),
                    workspace_path: f.descriptor.workspace_path.clone(),
                    session_id: f.descriptor.session.session_id,
                    parent_session_id: None,
                })
                .unwrap()
            else {
                panic!("expected reservation for a new incarnation");
            };
            let SessionStorageResponse::Writer { lease, .. } = other
                .execute(SessionStorageRequest::AcquireWriter {
                    session: descriptor.session.clone(),
                })
                .unwrap()
            else {
                panic!("expected writer for a new incarnation");
            };
            assert_ne!(f.lease.generation, lease.generation);
            other
                .execute(SessionStorageRequest::ReleaseWriter { lease })
                .unwrap();

            assert!(
                recover_pending_delete(path, &f.lease, operation_id)
                    .unwrap()
                    .is_none()
            );
            let SessionStorageResponse::Session { descriptor: opened } = other
                .execute(SessionStorageRequest::Open {
                    path: path.to_owned(),
                })
                .unwrap()
            else {
                panic!("expected recreated session");
            };
            assert_eq!(opened.session, descriptor.session);
        }
    }
}
