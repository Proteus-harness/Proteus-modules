use super::{attachments::object_path, *};
use base64::{Engine, engine::general_purpose::STANDARD};

mod staging;

// Payloads follow the active owner, while upload receipts stay at the session.
fn locate_blob(session: &SessionLocator, sha256: &str, bytes: u64) -> Result<(PathBuf, PathBuf)> {
    let (session_dir, owner) = checked_storage_paths(session)?;
    let path = object_path(owner.as_deref().unwrap_or(&session_dir), sha256, bytes)?;
    Ok((session_dir, path))
}

pub(super) enum ReadSize {
    Exact(u64),
    UpTo(u64),
}

pub(super) fn read_blob(
    session: SessionLocator,
    sha256: String,
    size: ReadSize,
    cancelled: &dyn Fn() -> bool,
) -> Result<SessionStorageResponse> {
    ensure!(!cancelled(), "storage read canceled");
    let (expected, maximum, mismatch) = match size {
        ReadSize::Exact(n) => (
            Some(n),
            SESSION_STORAGE_MAX_BLOB_BYTES,
            "blob size/hash mismatch",
        ),
        ReadSize::UpTo(n) => {
            ensure!(
                n <= SESSION_STORAGE_MAX_BLOB_BYTES,
                "blob read exceeds maximum"
            );
            (None, n, "blob hash mismatch")
        }
    };
    let (_, path) = locate_blob(&session, &sha256, expected.unwrap_or(0))?;
    let bytes = record_store::object_io::cancellable_bounded_read(
        &path,
        maximum as usize,
        BLOB_READ_HINT_MAX_BYTES,
        cancelled,
    )?;
    // Do not hash or encode a payload abandoned during the bounded file read.
    ensure!(!cancelled(), "storage read canceled");
    let len = bytes.len() as u64;
    ensure!(
        expected.is_none_or(|n| len == n) && crate::io::sha256_matches(&bytes, &sha256),
        mismatch
    );
    ensure!(!cancelled(), "storage read canceled");
    let data_base64 = encode_verified_blob(bytes, cancelled)?;
    ensure!(!cancelled(), "storage read canceled");
    Ok(SessionStorageResponse::BlobData {
        blob: StorageBlobRef { sha256, bytes: len },
        data_base64,
    })
}

// Size ordinary attachments from the opened file, not the requested limit.
// Larger generic objects still grow on demand; this is not an admission cap.
const BLOB_READ_HINT_MAX_BYTES: usize = 5 * 1024 * 1024;

const BASE64_REUSE_MIN: usize = 256 * 1024;
const BASE64_INPUT_BLOCK: usize = 3 * 4096;

fn encode_verified_blob(mut bytes: Vec<u8>, cancelled: &dyn Fn() -> bool) -> Result<String> {
    let len = bytes.len();
    if len < BASE64_REUSE_MIN {
        return Ok(STANDARD.encode(bytes));
    }

    let encoded_len = base64::encoded_len(len, true).expect("bounded blob's Base64 length");
    bytes.reserve_exact(encoded_len - len);
    bytes.resize(encoded_len, 0);
    ensure!(
        !encode_prefix(&mut bytes, len, cancelled),
        "storage read canceled"
    );
    Ok(
        String::from_utf8(bytes.into_boxed_slice().into_vec())
            .expect("standard Base64 emits ASCII"),
    )
}

// False means the complete prefix was encoded. Partial staged bytes are
// disposable on a canceled ReadBlob; the upload error path never cancels.
fn encode_prefix(bytes: &mut [u8], len: usize, cancelled: impl Fn() -> bool) -> bool {
    let mut scratch = [0; BASE64_INPUT_BLOCK];
    let mut end = len;
    while end != 0 {
        if cancelled() {
            return true;
        }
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
    false
}

// A PutBlob request already owns a buffer larger than its decoded body.
// Decode aligned blocks forward; never overwrite unread input.
fn decode_blob(data: String) -> Result<Vec<u8>, base64::DecodeError> {
    if data.len() < BASE64_REUSE_MIN {
        return STANDARD.decode(data);
    }
    const ENCODED_BLOCK: usize = BASE64_INPUT_BLOCK / 3 * 4;
    let mut bytes = data.into_bytes();
    let mut scratch = [0; BASE64_INPUT_BLOCK];
    let mut written = 0;
    for start in (0..bytes.len()).step_by(ENCODED_BLOCK) {
        let end = (start + ENCODED_BLOCK).min(bytes.len());
        // Only the first three blocks overlap their destination.
        let (prefix, rest) = bytes.split_at_mut(start);
        let input = &rest[..end - start];
        let overlap = start - written < BASE64_INPUT_BLOCK;
        let decoded = if overlap {
            STANDARD.decode_slice(input, &mut scratch)
        } else {
            STANDARD.decode_slice(input, &mut prefix[written..])
        };
        match decoded {
            Ok(n) if end == bytes.len() || n == BASE64_INPUT_BLOCK => {
                if overlap {
                    bytes[written..written + n].copy_from_slice(&scratch[..n]);
                }
                written += n;
            }
            _ => {
                // Padding is legal only at EOF. Restore the full, unpadded
                // prefix and let the original decoder report the exact error.
                encode_prefix(&mut bytes[..start], written, || false);
                return STANDARD.decode(bytes);
            }
        }
    }
    bytes.truncate(written);
    Ok(bytes.into_boxed_slice().into_vec())
}

impl control::Control {
    // Both entry points have checked ownership and selected a fresh operation.
    fn stage_delete(&mut self, dir: &Path, session_id: SessionId, op: Uuid) -> Result<()> {
        self.deletes.insert(
            op,
            control::DeleteReceipt {
                generation: self.generation,
                session_id,
                complete: false,
            },
        );
        control::save(dir, self)
    }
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
        leased_writer(&mut self.writers, &lease)?;
        let (receipt_dir, path) = locate_blob(&lease.session, &expected.sha256, expected.bytes)?;
        let bytes = decode_blob(data)?;
        ensure!(
            bytes.len() as u64 == expected.bytes
                && crate::io::sha256_matches(&bytes, &expected.sha256),
            "blob size/hash mismatch"
        );
        let prepared = if path.try_exists()? {
            ensure!(
                crate::io::bounded_file_eq(&path, &bytes, SESSION_STORAGE_MAX_BLOB_BYTES as usize)?,
                "content-addressed blob collision"
            );
            None
        } else {
            Some(staging::prepare(&path, &bytes)?)
        };
        // Only the unpublished inode may overlap preparation of the ledger.
        // A rejected receipt leaves the final content address untouched.
        drop(bytes);
        crate::metadata::record_upload(&receipt_dir, operation_id, &expected, || {
            if let Some(stage) = prepared {
                stage.publish(&path)?;
            }
            Ok(())
        })?;
        Ok(SessionStorageResponse::Blob {
            blob: expected,
            local_path: Some(std::fs::canonicalize(path)?),
        })
    }
    pub(super) fn delete(
        &mut self,
        lease: StorageWriterLease,
        operation_id: Uuid,
    ) -> Result<SessionStorageResponse> {
        let input = locator::decode(&lease.session)?;
        let dir = &input.address()?.path;
        let mut control = super::control::load(dir)?;
        let recovered_ownership = match delete_completion(&control, &lease, operation_id)? {
            Some(true) => return Ok(SessionStorageResponse::Done),
            Some(false) if !self.writers.contains_key(&lease.session) => {
                let Some((ownership, current)) = recover_pending_delete(dir, &lease, operation_id)?
                else {
                    return Ok(SessionStorageResponse::Done);
                };
                control = current;
                Some(ownership)
            }
            Some(false) => None,
            None => {
                let exclusive = leased_writer(&mut self.writers, &lease)?.tokens.len() == 1;
                input.checked()?;
                ensure!(
                    exclusive,
                    "session has other live writer handles; deletion requires exclusive ownership"
                );
                ensure!(
                    control.generation == lease.generation && !control.deleted,
                    "session generation is retired"
                );
                control.stage_delete(dir, lease.session.session_id, operation_id)?;
                None
            }
        };
        ensure!(
            control.generation == lease.generation,
            "session generation is retired"
        );
        // Keep ownership until both directory removal and durable receipt finish.
        // A retry uses the durable receipt, not the fold or its blob inventory.
        // Keep the backend ahead of its ownership guard in drop order.
        let writer = self
            .writers
            .remove(&lease.session)
            .map(|writer| (writer.backend, writer._ownership));
        let response = self.finish_delete(dir, &lease.session, control, operation_id);
        drop((writer, recovered_ownership));
        response
    }

    pub(super) fn delete_closed(
        &mut self,
        config_root: &Path,
        session: SessionLocator,
        operation_id: Uuid,
    ) -> Result<SessionStorageResponse> {
        let input = locator::decode(&session)?;
        let key = input.address()?;
        let dir = &key.path;
        let workspace_dir = canonicalize_unmaterialized_path(config_root)?
            .join("sessions")
            .join(workspace_dir::encode_workspace_path(&key.workspace)?);
        ensure!(
            dir.parent() == Some(workspace_dir.as_path()),
            "session is outside the configured workspace catalog"
        );
        ensure!(
            !self.writers.contains_key(&session),
            "session has an active writer; deletion requires exclusive ownership"
        );
        let _ownership = SessionWriteOwnership::acquire_slot(dir)?;
        let mut control = control::load(dir)?;
        if let Some(receipt) = control.deletes.get(&operation_id) {
            ensure!(
                receipt.session_id == session.session_id,
                "delete operation id conflicts with earlier identity"
            );
            if receipt.complete {
                return Ok(SessionStorageResponse::Done);
            }
            ensure!(
                receipt.generation == control.generation,
                "session generation is retired"
            );
        }
        ensure!(
            !control.deleted && key.incarnation == control::locator_incarnation(&control),
            "session locator incarnation is retired"
        );
        if dir.try_exists()? {
            ensure!(
                self.open(dir)?.session == session,
                "delete target identity changed"
            );
        } else if !control.deletes.contains_key(&operation_id) {
            return Ok(SessionStorageResponse::Done);
        }
        // A user retry can finish an interrupted deletion of the same generation.
        let pending = control.deletes.iter().find_map(|(id, receipt)| {
            (!receipt.complete
                && receipt.generation == control.generation
                && receipt.session_id == session.session_id)
                .then_some(*id)
        });
        let operation_id = if let Some(pending) = pending {
            pending
        } else {
            control.stage_delete(dir, session.session_id, operation_id)?;
            operation_id
        };
        self.finish_delete(dir, &session, control, operation_id)
    }

    fn finish_delete(
        &mut self,
        dir: &Path,
        session: &SessionLocator,
        mut control: control::Control,
        operation_id: Uuid,
    ) -> Result<SessionStorageResponse> {
        self.discard_suspended_writer(session);
        if dir.try_exists()? {
            ensure!(
                identity::resolve_session_identity(dir)?.session_id == session.session_id,
                "delete target identity changed"
            );
            std::fs::remove_dir_all(dir)?;
            crate::io::sync_directory(dir.parent().context("session has no parent")?)?;
        }
        control.deleted = true;
        control
            .deletes
            .get_mut(&operation_id)
            .expect("receipt inserted")
            .complete = true;
        super::control::save(dir, &control)?;
        self.prefixes.remove(session);
        self.catalog.remove(session);
        self.snapshots
            .retain(|_, snapshot| &snapshot.identity.session != session);
        Ok(SessionStorageResponse::Done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Fixture;

    #[cfg(unix)]
    #[test]
    fn blob_path_preserves_non_utf8_session_directory() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let dir = Path::new(OsStr::from_bytes(b"/tmp/session-\xff"));
        let hash = "ab".repeat(32);
        let path = object_path(dir, &hash, 0).unwrap();
        assert_eq!(path.as_os_str(), dir.join("images").join(hash).as_os_str());
    }

    #[test]
    fn blob_read_observes_stop_before_finishing_a_large_file() {
        let f = Fixture::new(BackendKind::Jsonl);
        let session = f.descriptor.session.clone();
        let bytes = vec![b'x'; 4 * 1024 * 1024];
        let sha = crate::io::sha256_hex(&bytes);
        let (_, path) = locate_blob(&session, &sha, bytes.len() as u64).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &bytes).unwrap();
        let polls = std::cell::Cell::new(0);
        let read = read_blob(
            session.clone(),
            sha.clone(),
            ReadSize::Exact(bytes.len() as u64),
            &|| {
                polls.set(polls.get() + 1);
                polls.get() >= 6
            },
        );
        eprintln!(
            "large read canceled={}, polls={}",
            read.is_err(),
            polls.get()
        );
        assert_eq!(read.err().unwrap().to_string(), "storage read canceled");
        assert_eq!(polls.get(), 6);

        let read = read_blob(session, sha, ReadSize::Exact(bytes.len() as u64), &|| false).unwrap();
        let SessionStorageResponse::BlobData { data_base64, .. } = read else {
            panic!("expected BlobData");
        };
        assert_eq!(data_base64, STANDARD.encode(bytes));
    }

    #[test]
    fn blob_encoding_checks_stop_between_aligned_blocks() {
        let polls = std::cell::Cell::new(0);
        let result = encode_verified_blob(vec![b'x'; 4 * 1024 * 1024], &|| {
            polls.set(polls.get() + 1);
            polls.get() == 3
        });
        assert_eq!(result.unwrap_err().to_string(), "storage read canceled");
        assert_eq!(polls.get(), 3);
    }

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
            let actual = encode_verified_blob(bytes, &|| false).unwrap();
            assert_eq!(actual, expected);
            assert_eq!(
                decode_blob(expected).unwrap(),
                STANDARD.decode(&actual).unwrap()
            );
            if len >= BASE64_REUSE_MIN {
                assert_eq!(actual.capacity(), actual.len());
            }
        }
    }

    #[test]
    fn put_rejects_padding_between_full_base64_blocks_at_the_original_offset() {
        let mut data = STANDARD.encode(vec![91; 24 * BASE64_INPUT_BLOCK - 1]);
        data.push_str("AAAA");
        assert_eq!(
            decode_blob(data.clone()).unwrap_err(),
            STANDARD.decode(data).unwrap_err()
        );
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

    #[test]
    fn closed_delete_checks_scope_and_exclusivity_without_reading_records() {
        use SessionStorageRequest::*;

        for kind in [BackendKind::Jsonl, BackendKind::Sqlite] {
            let f = Fixture::new(kind);
            let path = f.descriptor.local_path.as_deref().unwrap();
            let other = StorageService::new(kind);
            let request = DeleteClosed {
                config_root: f.root.path().to_owned(),
                session: f.descriptor.session.clone(),
                operation_id: Uuid::new_v4(),
            };
            assert!(f.service.execute(request.clone()).is_err());
            assert!(other.execute(request.clone()).is_err());
            f.service
                .execute(ReleaseWriter {
                    lease: f.lease.clone(),
                })
                .unwrap();

            let foreign = DeleteClosed {
                config_root: f.root.path().join("other-profile"),
                session: f.descriptor.session.clone(),
                operation_id: Uuid::new_v4(),
            };
            assert!(other.execute(foreign).is_err());
            assert!(path.is_dir());
            std::fs::write(
                f.descriptor.record_location.as_ref().unwrap(),
                b"broken journal\n",
            )
            .unwrap();
            assert!(
                other
                    .execute(AcquireWriter {
                        session: f.descriptor.session.clone()
                    })
                    .is_err()
            );
            assert_eq!(
                other.execute(request.clone()).unwrap(),
                SessionStorageResponse::Done
            );
            assert!(!path.exists());
            assert_eq!(
                f.service.execute(request).unwrap(),
                SessionStorageResponse::Done
            );
        }
    }
}
