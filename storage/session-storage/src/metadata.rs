//! Metadata CAS and its operation receipt commit in one atomic document.
use crate::io::{
    BorrowedText, atomic_write, bounded_file_eq, bounded_read, bounded_read_with_size_hint,
    digest_hex, digest_matches, optional_file, sha256_hex,
};
use anyhow::{Result, ensure};
use proteus_contracts::contracts::session_storage::{
    SESSION_STORAGE_MAX_METADATA_BYTES, StorageBlobRef, StorageMetadataDocument,
};
use ring::digest::{Context, Digest, SHA256};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use uuid::Uuid;
const FILE: &str = ".storage-metadata.json";
const OBJECTS: &str = ".metadata-objects";
const UPLOAD_PREFIX: &str = ".blob-operation-";
const MAX_ENVELOPE: usize = 16 * 1024 * 1024;
// Capacity hint only for ordinary small ledgers; the read still enforces MAX_ENVELOPE.
const ENVELOPE_READ_HINT: usize = 64 * 1024;

#[derive(Default, Serialize, Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(deserialize = "Receipts: Deserialize<'de>, Text: Deserialize<'de> + Ord")
)]
struct Envelope<Receipts = BTreeMap<Uuid, Receipt>, Text = String> {
    // None is a durable tombstone: an old standalone file may not reappear.
    documents: BTreeMap<Text, Option<StoredDocument<Text>>>,
    receipts: Receipts,
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredDocument<Text = String> {
    etag: Text,
    object_sha256: Text,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt<Text = String> {
    request_sha256: Text,
    document: Option<StoredDocument<Text>>,
}
// Reads still validate every receipt, but do not need an operation index.
type CheckedReceipts<'a> = crate::io::CheckedMap<Uuid, Receipt<BorrowedText<'a>>>;

fn envelope_bytes(dir: &Path) -> Result<Option<Vec<u8>>> {
    let read = bounded_read_with_size_hint(&dir.join(FILE), MAX_ENVELOPE, ENVELOPE_READ_HINT);
    optional_file(read)
}

fn load(dir: &Path) -> Result<Envelope> {
    match envelope_bytes(dir)? {
        Some(bytes) => Ok(serde_json::from_slice(&bytes)?),
        None => Ok(Envelope::default()),
    }
}

pub(crate) fn read(
    dir: &Path,
    key: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<StorageMetadataDocument>> {
    // The same object checks, cap and hint used by durable mutations, but
    // a read-only caller need not keep filling the ledger buffer after Stop.
    let bytes = optional_file(record_store::object_io::cancellable_bounded_read(
        &dir.join(FILE),
        MAX_ENVELOPE,
        ENVELOPE_READ_HINT,
        cancelled,
    ))?;
    ensure!(!cancelled(), "storage read canceled");
    // Drop the validated ledger and input bytes before opening the selected object.
    let entry = if let Some(bytes) = bytes {
        let mut envelope: Envelope<CheckedReceipts<'_>, BorrowedText<'_>> =
            serde_json::from_slice(&bytes)?;
        envelope.documents.remove(key).map(|document| {
            document.map(|stored| StoredDocument {
                etag: stored.etag.0.into_owned(),
                object_sha256: stored.object_sha256.0.into_owned(),
            })
        })
    } else {
        None
    };
    ensure!(!cancelled(), "storage read canceled");
    current_document(dir, key, entry)
}
// Both callers supply a single ASCII hex component.
fn metadata_object_path(dir: &Path, hash: &str) -> PathBuf {
    const EXTENSION: &str = ".json";
    let mut path = PathBuf::with_capacity(
        dir.as_os_str().len() + OBJECTS.len() + hash.len() + EXTENSION.len() + 2,
    );
    path.as_mut_os_string().push(dir.as_os_str());
    path.push(OBJECTS);
    path.push(hash);
    path.as_mut_os_string().push(EXTENSION);
    path
}
impl StoredDocument {
    fn checked_path(&self, dir: &Path, invalid: &str) -> Result<PathBuf> {
        ensure!(crate::io::is_sha256_hex(&self.object_sha256), "{invalid}");
        Ok(metadata_object_path(dir, &self.object_sha256))
    }

    fn read_verified_bytes(&self, path: &Path, mismatch: &str) -> Result<Vec<u8>> {
        let bytes = bounded_read(path, SESSION_STORAGE_MAX_METADATA_BYTES)?;
        ensure!(
            crate::io::sha256_matches(&bytes, &self.object_sha256),
            "{mismatch}"
        );
        Ok(bytes)
    }
}

fn hydrate(dir: &Path, stored: Option<StoredDocument>) -> Result<Option<StorageMetadataDocument>> {
    stored
        .map(|stored| {
            let bytes = stored.read_verified_bytes(
                &stored.checked_path(dir, "invalid metadata object hash")?,
                "metadata object hash mismatch",
            )?;
            let value = serde_json::from_slice(&bytes)?;
            Ok(StorageMetadataDocument {
                etag: stored.etag,
                value,
            })
        })
        .transpose()
}
fn upload_key(id: Uuid) -> String {
    format!("{UPLOAD_PREFIX}{id}")
}

pub(crate) fn record_upload(
    dir: &Path,
    id: Uuid,
    blob: &StorageBlobRef,
    publish_blob: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let key = upload_key(id);
    let value = serde_json::to_value(blob)?;
    compare_exchange_after(dir, id, key, None, Some(value), publish_blob)?;
    Ok(())
}

/// A successful PutBlob is a durable root before any chat message exists.
/// Even a later metadata tombstone does not remove the original receipt.
pub(crate) fn visit_blob_receipts(
    dir: &Path,
    cancelled: &dyn Fn() -> bool,
    mut visit: impl FnMut(StorageBlobRef) -> Result<()>,
) -> Result<()> {
    let objects = dir.join(OBJECTS);
    match std::fs::symlink_metadata(dir.join(FILE)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ensure!(!objects.try_exists()?, "missing metadata ledger");
            return Ok(());
        }
        result => ensure!(
            record_store::regular_unique(&result?),
            "invalid metadata ledger"
        ),
    }
    let ledger = load(dir)?;
    let mut remaining = MAX_ENVELOPE;
    for (key, current) in &ledger.documents {
        let Some(raw) = key.strip_prefix(UPLOAD_PREFIX) else {
            continue;
        };
        let id = Uuid::parse_str(raw)?;
        ensure!(
            raw == id.to_string() && !id.is_nil(),
            "invalid upload operation"
        );
        let stored = ledger
            .receipts
            .get(&id)
            .and_then(|receipt| receipt.document.as_ref())
            .ok_or_else(|| anyhow::anyhow!("missing upload receipt"))?;
        ensure!(
            current.as_ref().is_none_or(|document| document == stored),
            "upload descriptor differs from receipt"
        );
    }
    // A receipt can outlive its current metadata pointer. Validate the raw UUID
    // and value digest, then recognize the original PutBlob CAS independently.
    for (id, receipt) in &ledger.receipts {
        ensure!(!cancelled(), "attachment inspection cancelled");
        let Some(stored) = &receipt.document else {
            continue;
        };
        let path = stored.checked_path(dir, "invalid metadata object name")?;
        let metadata = std::fs::symlink_metadata(&path)?;
        ensure!(
            record_store::regular_unique(&metadata) && objects.canonicalize()? == objects,
            "invalid metadata file"
        );
        remaining = remaining
            .checked_sub(usize::try_from(metadata.len())?)
            .ok_or_else(|| anyhow::anyhow!("metadata receipt budget exceeded"))?;
        let bytes = stored.read_verified_bytes(&path, "metadata receipt content changed")?;
        ensure!(
            digest_matches(document_etag(*id, &bytes), &stored.etag),
            "metadata receipt content changed"
        );
        let key = upload_key(*id);
        let value: Value = serde_json::from_slice(&bytes)?;
        let is_upload = digest_matches(
            hash_request(&key, None, Some(&value))?,
            &receipt.request_sha256,
        );
        ensure!(
            ledger.documents.contains_key(&key) == is_upload,
            "inconsistent upload receipt"
        );
        if is_upload {
            visit(serde_json::from_value(value)?)?;
        }
    }
    Ok(())
}

struct PreparedMetadata {
    document: StorageMetadataDocument,
    object_to_write: Option<(PathBuf, Vec<u8>)>,
}

impl PreparedMetadata {
    fn publish(self) -> Result<StorageMetadataDocument> {
        if let Some((path, bytes)) = self.object_to_write {
            atomic_write(&path, &bytes)?;
        }
        Ok(self.document)
    }
}

fn prepare_metadata(
    dir: &Path,
    operation_id: Uuid,
    value: serde_json::Value,
) -> Result<(PreparedMetadata, StoredDocument)> {
    let bytes = serde_json::to_vec(&value)?;
    ensure!(
        bytes.len() <= SESSION_STORAGE_MAX_METADATA_BYTES,
        "metadata document exceeds maximum"
    );
    let object_sha256 = sha256_hex(&bytes);
    let path = metadata_object_path(dir, &object_sha256);
    let needs_write = !path.try_exists()?;
    if !needs_write {
        ensure!(
            bounded_file_eq(&path, &bytes, SESSION_STORAGE_MAX_METADATA_BYTES)?,
            "metadata object collision"
        );
    }
    let etag = digest_hex(document_etag(operation_id, &bytes));
    Ok((
        PreparedMetadata {
            document: StorageMetadataDocument {
                etag: etag.clone(),
                value,
            },
            object_to_write: needs_write.then_some((path, bytes)),
        },
        StoredDocument {
            etag,
            object_sha256,
        },
    ))
}
/// Only an absent entry may import an old file. Some(None) is a tombstone.
fn current_document(
    dir: &Path,
    key: &str,
    entry: Option<Option<StoredDocument>>,
) -> Result<Option<StorageMetadataDocument>> {
    if let Some(document) = entry {
        return hydrate(dir, document);
    }
    if !key.ends_with(".json") || key.starts_with(".storage-") {
        return Ok(None);
    }
    let read = bounded_read(&dir.join(key), SESSION_STORAGE_MAX_METADATA_BYTES);
    let Some(bytes) = optional_file(read)? else {
        return Ok(None);
    };
    Ok(Some(StorageMetadataDocument {
        etag: sha256_hex(&bytes),
        value: serde_json::from_slice(&bytes)?,
    }))
}
// The persisted etag commits to the raw operation UUID followed by the exact JSON object bytes.
fn document_etag(id: Uuid, bytes: &[u8]) -> Digest {
    let mut hash = Context::new(&SHA256);
    hash.update(id.as_bytes());
    hash.update(bytes);
    hash.finish()
}

// Keep hashing the original compact JSON tuple, without retaining its bytes.
fn hash_request(key: &str, expected: Option<&str>, value: Option<&Value>) -> Result<Digest> {
    let mut writer = crate::io::Sha256Writer::new();
    serde_json::to_writer(&mut writer, &(key, expected, value))?;
    Ok(writer.finish())
}

pub(crate) fn compare_exchange(
    dir: &Path,
    operation_id: Uuid,
    key: String,
    expected: Option<String>,
    value: Option<serde_json::Value>,
) -> Result<Option<StorageMetadataDocument>> {
    compare_exchange_after(dir, operation_id, key, expected, value, || Ok(()))
}

// Run the publication of a dependent payload only after admission has
// succeeded. The caller still holds the session's writer lease.
fn compare_exchange_after(
    dir: &Path,
    operation_id: Uuid,
    key: String,
    expected: Option<String>,
    value: Option<serde_json::Value>,
    publish: impl FnOnce() -> Result<()>,
) -> Result<Option<StorageMetadataDocument>> {
    let request_hash = hash_request(&key, expected.as_deref(), value.as_ref())?;
    let mut envelope: Envelope = load(dir)?;
    if let Some(receipt) = envelope.receipts.remove(&operation_id) {
        ensure!(
            digest_matches(request_hash, &receipt.request_sha256),
            "metadata operation id conflicts with earlier content"
        );
        // This request was already committed. Keep only the recorded result
        // while reading its object, not the request body and the whole ledger.
        drop((envelope, value));
        let document = hydrate(dir, receipt.document)?;
        // An exact retry may have to restore the original payload's file.
        publish()?;
        return Ok(document);
    }
    // This private ledger is published only after CAS succeeds; on success the
    // slot is overwritten anyway. Move its old pointer into verification.
    let entry = envelope.documents.get_mut(&key).map(Option::take);
    let actual = current_document(dir, &key, entry)?;
    // Consume the verified old document before serializing its replacement.
    ensure!(actual.map(|d| d.etag) == expected, "metadata etag conflict");
    let (prepared, stored) = value
        .map(|value| prepare_metadata(dir, operation_id, value))
        .transpose()?
        .unzip();
    envelope.documents.insert(key, stored.clone());
    envelope.receipts.insert(
        operation_id,
        Receipt {
            request_sha256: digest_hex(request_hash),
            document: stored,
        },
    );
    // Reject overflow before a final receipt can double the ledger buffer.
    let mut bytes = Vec::with_capacity(128);
    let writer = crate::io::limited_writer(
        &mut bytes,
        MAX_ENVELOPE,
        "metadata document/operation ledger exceeds maximum",
    );
    serde_json::to_writer(writer, &envelope)?;
    // The encoded bytes now own the ledger. Do not retain its decoded tree
    // through the object and ledger writes and their durability barriers.
    drop(envelope);
    // A rejected envelope must not leave unreferenced data. On success,
    // publish the payload and then its metadata before committing the ledger.
    publish()?;
    let document = prepared.map(PreparedMetadata::publish).transpose()?;
    atomic_write(&dir.join(FILE), &bytes)?;
    Ok(document)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_metadata_ledger_rejects_without_publishing_a_new_object() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let key = "settings";
        let first = compare_exchange(
            dir,
            Uuid::from_u128(1),
            key.into(),
            None,
            Some(serde_json::json!({"value": "current"})),
        )
        .unwrap()
        .unwrap();
        let mut envelope: Envelope = load(dir).unwrap();
        // These are valid distinct operation receipts for deleting an already
        // absent key (expected etag and response both stay None). Seed them
        // directly to avoid writing a growing ledger for every test operation.
        let absent = "fixture-tombstone";
        let delete_hash = digest_hex(hash_request(absent, None, None).unwrap());
        let deleted = || Receipt {
            request_sha256: delete_hash.clone(),
            document: None,
        };
        envelope.documents.insert(absent.into(), None);
        let base_len = serde_json::to_vec(&envelope).unwrap().len();
        envelope.receipts.insert(Uuid::from_u128(2), deleted());
        let per_receipt = serde_json::to_vec(&envelope).unwrap().len() - base_len;
        let remaining = (MAX_ENVELOPE - base_len) / per_receipt;
        for i in 0..remaining - 1 {
            envelope
                .receipts
                .insert(Uuid::from_u128(3 + i as u128), deleted());
        }
        let full = serde_json::to_vec(&envelope).unwrap();
        drop(envelope);
        assert!(full.len() <= MAX_ENVELOPE && MAX_ENVELOPE - full.len() < per_receipt);
        let ledger = dir.join(FILE);
        std::fs::write(&ledger, &full).unwrap();
        let old_digest = sha256_hex(&full);
        drop(full);

        let next = serde_json::json!({"value": "must not create an object"});
        let hash = sha256_hex(&serde_json::to_vec(&next).unwrap());
        let object = metadata_object_path(dir, &hash);
        assert!(!object.exists());
        let error = compare_exchange(
            dir,
            Uuid::from_u128(1 << 96),
            key.into(),
            Some(first.etag),
            Some(next),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "metadata document/operation ledger exceeds maximum"
        );
        assert!(!object.exists(), "rejected metadata left a new object");
        assert_eq!(sha256_hex(&std::fs::read(ledger).unwrap()), old_digest);
    }

    #[test]
    fn metadata_read_validates_every_receipt_even_when_unused() {
        let dir = tempfile::tempdir().unwrap();
        let document = compare_exchange(
            dir.path(),
            Uuid::from_u128(1),
            "settings".into(),
            None,
            Some(serde_json::json!({"value": "fixture"})),
        )
        .unwrap()
        .unwrap();
        let path = dir.path().join(FILE);
        let original = std::fs::read(&path).unwrap();
        let read_ok = read(dir.path(), "settings", &|| false).unwrap().unwrap();
        assert_eq!(read_ok.etag, document.etag);
        assert_eq!(read_ok.value, document.value);
        let envelope: serde_json::Value = serde_json::from_slice(&original).unwrap();
        let key = Uuid::from_u128(1).to_string();
        for invalid in [
            serde_json::json!([]),
            serde_json::json!({"not-a-uuid": envelope["receipts"][&key]}),
            serde_json::json!({key.clone(): {"request_sha256": "value", "document": null, "unknown": true}}),
        ] {
            let mut damaged = envelope.clone();
            damaged["receipts"] = invalid;
            std::fs::write(&path, serde_json::to_vec(&damaged).unwrap()).unwrap();
            assert!(read(dir.path(), "settings", &|| false).is_err());
            assert!(load(dir.path()).is_err());
        }
        std::fs::write(&path, original).unwrap();
        assert_eq!(
            read(dir.path(), "settings", &|| false)
                .unwrap()
                .unwrap()
                .etag,
            document.etag
        );
    }

    #[test]
    fn metadata_read_preserves_receipt_errors_and_accepts_escaped_strings() {
        use crate::tests::{Fixture, backends};
        use proteus_contracts::contracts::{SessionStorageRequest, SessionStorageResponse};

        for kind in backends() {
            let fixture = Fixture::new(kind);
            let session = fixture.descriptor.session.clone();
            let dir = fixture.descriptor.local_path.as_deref().unwrap();
            let path = dir.join(FILE);
            for (op, setting) in [(1, "fixture"), (2, "second"), (3, "third")] {
                let lease = fixture.lease.clone();
                fixture
                    .service
                    .execute(SessionStorageRequest::CompareExchangeMetadata {
                        lease,
                        operation_id: Uuid::from_u128(op),
                        key: setting.into(),
                        expected_etag: None,
                        value: Some(serde_json::json!({"value": setting})),
                    })
                    .unwrap();
            }
            let request = SessionStorageRequest::ReadMetadata {
                session,
                key: "fixture".into(),
            };
            let expected = fixture.service.execute(request.clone()).unwrap();
            assert!(matches!(
                &expected,
                SessionStorageResponse::Metadata { document: Some(_) }
            ));

            let stored = std::fs::read_to_string(&path).unwrap();
            let value: serde_json::Value = serde_json::from_str(&stored).unwrap();
            let uuid = Uuid::from_u128(3).to_string();
            let digest = value["receipts"][&uuid]["request_sha256"].as_str().unwrap();
            let literal = format!("\"{digest}\"");
            let escaped = format!("\"\\u{:04x}{}\"", digest.as_bytes()[0], &digest[1..]);
            let changed = stored.replacen(&literal, &escaped, 1);
            assert_ne!(stored, changed);
            std::fs::write(&path, &changed).unwrap();
            assert_eq!(fixture.service.execute(request.clone()).unwrap(), expected);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);

            // Even an unused receipt must be validated before hydration.
            let malformed = stored.replacen(&literal, "false", 1);
            let owned_error = serde_json::from_str::<Envelope>(&malformed).err().unwrap();
            std::fs::write(&path, &malformed).unwrap();
            let actual = fixture.service.execute(request).unwrap_err();
            assert_eq!(actual.to_string(), owned_error.to_string());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), malformed);
        }
    }

    #[test]
    fn repeated_metadata_write_returns_original_object_without_rewriting_latest() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let first = Uuid::from_u128(1);
        let original = serde_json::json!({"page": "original".repeat(4096)});
        let saved = compare_exchange(dir, first, "key".into(), None, Some(original.clone()))
            .unwrap()
            .unwrap();
        let latest = compare_exchange(
            dir,
            Uuid::from_u128(2),
            "key".into(),
            Some(saved.etag.clone()),
            Some(serde_json::json!("newer")),
        )
        .unwrap()
        .unwrap();
        let ledger = std::fs::read(dir.join(FILE)).unwrap();
        let replayed = compare_exchange(dir, first, "key".into(), None, Some(original))
            .unwrap()
            .unwrap();
        assert_eq!(replayed, saved);
        assert_eq!(read(dir, "key", &|| false).unwrap(), Some(latest));
        assert_eq!(std::fs::read(dir.join(FILE)).unwrap(), ledger);
    }

    #[test]
    fn metadata_etag_binds_raw_operation_uuid_but_object_path_only_binds_value() {
        let dir = tempfile::tempdir().unwrap();
        let value = serde_json::json!(["line\n\"two\"", null, true, "тест"]);
        let mut expected = None;
        for (operation, etag) in [
            (
                1,
                "af44957d64d7c62688b51c760f666c0c27b69f42141a4791fa04a5ba815b9e65",
            ),
            (
                2,
                "b0acc94e67d1c6cc291fe196cdda09d1a29f0b83089c7a7a17ca339b8e7add29",
            ),
        ] {
            let doc = compare_exchange(
                dir.path(),
                Uuid::from_u128(operation),
                "settings".into(),
                expected.take(),
                Some(value.clone()),
            )
            .unwrap()
            .unwrap();
            assert_eq!(doc.value, value);
            assert_eq!(doc.etag, etag);
            expected = Some(doc.etag);
        }
        let object = dir
            .path()
            .join(".metadata-objects")
            .join("26edbce3163db56a25fc6d027d9f2a831f6340e3836c57e3c3ed33061cd71e7d.json");
        assert_eq!(
            std::fs::read(object).unwrap(),
            serde_json::to_vec(&value).unwrap()
        );
    }
}
