use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

mod staging;

// Image IDs are lowercase, unlike historical mixed-case journal blob names.
pub(super) fn valid_image_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn object_path(dir: &Path, sha256: &str, bytes: u64) -> Result<PathBuf> {
    ensure!(valid_image_id(sha256), "invalid blob hash");
    ensure!(
        bytes <= SESSION_STORAGE_MAX_BLOB_BYTES,
        "blob exceeds maximum"
    );
    const IMAGES: &str = "images";
    let mut path = PathBuf::with_capacity(dir.as_os_str().len() + IMAGES.len() + sha256.len() + 2);
    path.as_mut_os_string().push(dir.as_os_str());
    path.push(IMAGES);
    path.push(sha256);
    Ok(path)
}

fn read_path(session: &SessionLocator, sha256: &str, bytes: u64) -> Result<PathBuf> {
    let (dir, owner) = checked_storage_paths(session)?;
    object_path(owner.as_deref().unwrap_or(&dir), sha256, bytes)
}

/// The storage path is local to the current owner. Rebind typed image parts
/// before validating a sequence: the same part ID may occur again in a model
/// request, a response, or a full checkpoint. Opaque payloads are untouched.
#[cfg(all(unix, feature = "private-conversation"))]
pub(super) fn bind_image_paths(root: &Path, entry: &mut JournalEntry) -> Result<()> {
    visit_image_paths(entry, |id, path| {
        *path = object_path(root, id, 0)?;
        Ok(())
    })
}

// A lost acknowledgement can be reconciled after another offline handback.
// Only the prior managed path for this exact object is equivalent.
#[cfg(all(unix, feature = "private-conversation"))]
pub(super) fn legacy_retry_paths(dir: &Path, entry: &mut JournalEntry) -> Result<()> {
    visit_image_paths(entry, |id, path| {
        if *path == object_path(&conversation_migration::managed_root(dir), id, 0)? {
            *path = object_path(dir, id, 0)?;
        }
        Ok(())
    })
}

// Validation uses the same typed locations as rebinding, without changing the entry.
#[cfg(all(unix, feature = "private-conversation"))]
pub(super) fn check_images(images: &[StorageBlobRef], entry: &mut JournalEntry) -> Result<()> {
    visit_image_paths(entry, |id, _| {
        ensure!(
            images
                .binary_search_by(|blob| blob.sha256.as_str().cmp(id))
                .is_ok(),
            "legacy attachment is missing from its session object store"
        );
        Ok(())
    })
}

#[cfg(all(unix, feature = "private-conversation"))]
fn visit_image_paths(
    entry: &mut JournalEntry,
    mut visit: impl FnMut(&str, &mut PathBuf) -> Result<()>,
) -> Result<()> {
    use proteus_contracts::model_standard::ContentPart;
    attachments::visit_messages_mut(entry, |_, messages| {
        for part in messages.iter_mut().flat_map(|message| &mut message.parts) {
            if let ContentPart::Image { image } = &mut part.payload {
                visit(&image.id, &mut image.path)?;
            }
        }
        Ok(())
    })
}

// Size ordinary attachments from the opened file, not the requested limit.
// Larger generic objects still grow on demand; this is not an admission cap.
const BLOB_READ_HINT_MAX_BYTES: usize = 5 * 1024 * 1024;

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
    encode_prefix(&mut bytes, len);
    String::from_utf8(bytes.into_boxed_slice().into_vec()).expect("standard Base64 emits ASCII")
}

fn encode_prefix(bytes: &mut [u8], len: usize) {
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
                encode_prefix(&mut bytes[..start], written);
                return STANDARD.decode(bytes);
            }
        }
    }
    bytes.truncate(written);
    Ok(bytes.into_boxed_slice().into_vec())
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
        self.writer(&lease)?;
        let (dir, owner) = checked_storage_paths(&lease.session)?;
        let path = object_path(
            owner.as_deref().unwrap_or(&dir),
            &expected.sha256,
            expected.bytes,
        )?;
        let bytes = decode_blob(data)?;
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
            staging::publish(&path, &bytes)?;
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
        let bytes = crate::io::bounded_read_with_size_hint(
            &read_path(&session, &blob.sha256, blob.bytes)?,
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
        let path = read_path(&session, &sha256, 0)?;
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
        // A retry uses the durable receipt, not the fold or its blob inventory.
        // Keep the backend ahead of its ownership guard in drop order.
        let writer = self
            .writers
            .remove(&lease.session)
            .map(|writer| (writer.backend, writer._ownership));
        let response = self.finish_delete(&dir, &lease.session, control, operation_id);
        drop((writer, recovered_ownership));
        response
    }

    pub(super) fn delete_closed(
        &mut self,
        config_root: &Path,
        session: SessionLocator,
        operation_id: Uuid,
    ) -> Result<SessionStorageResponse> {
        let key = super::locator::parse(&session)?;
        let dir = key.path;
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
        let _ownership = SessionWriteOwnership::acquire_slot(&dir)?;
        let mut control = control::load(&dir)?;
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
                self.open(&dir)?.session == session,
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
            control.deletes.insert(
                operation_id,
                super::control::DeleteReceipt {
                    generation: control.generation,
                    session_id: session.session_id,
                    complete: false,
                },
            );
            control::save(&dir, &control)?;
            operation_id
        };
        self.finish_delete(&dir, &session, control, operation_id)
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
