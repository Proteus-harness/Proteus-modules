//! Metadata CAS and its operation receipt commit in one atomic document.
use crate::io::{
    atomic_write, bounded_file_eq, bounded_read, bounded_read_with_size_hint, digest_hex,
    sha256_hex,
};
use anyhow::{Result, ensure};
use proteus_contracts::contracts::session_storage::{
    SESSION_STORAGE_MAX_METADATA_BYTES, StorageMetadataDocument,
};
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::{
    borrow::{Borrow, Cow},
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use uuid::Uuid;
const FILE: &str = ".storage-metadata.json";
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
#[derive(Clone, Serialize, Deserialize)]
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

// Read-only envelope fields usually borrow the JSON input. Escaped keys and
// values still use Serde's owning fallback. The writer still uses String.
#[derive(Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(transparent)]
struct BorrowedText<'a>(#[serde(borrow)] Cow<'a, str>);

impl Borrow<str> for BorrowedText<'_> {
    fn borrow(&self) -> &str {
        self.0.as_ref()
    }
}

fn missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}
fn envelope_bytes(dir: &Path) -> Result<Option<Vec<u8>>> {
    match bounded_read_with_size_hint(&dir.join(FILE), MAX_ENVELOPE, ENVELOPE_READ_HINT) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if missing(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn load(dir: &Path) -> Result<Envelope> {
    match envelope_bytes(dir)? {
        Some(bytes) => Ok(serde_json::from_slice(&bytes)?),
        None => Ok(Envelope::default()),
    }
}

fn lookup_document(dir: &Path, key: &str) -> Result<Option<Option<StoredDocument>>> {
    let Some(bytes) = envelope_bytes(dir)? else {
        return Ok(None);
    };
    let mut envelope: Envelope<CheckedReceipts<'_>, BorrowedText<'_>> =
        serde_json::from_slice(&bytes)?;
    // Retain only the selected entry (including its tombstone) before dropping
    // the index and JSON input. Hydration need not hold either allocation.
    Ok(envelope.documents.remove(key).map(|document| {
        document.map(|stored| StoredDocument {
            etag: stored.etag.0.into_owned(),
            object_sha256: stored.object_sha256.0.into_owned(),
        })
    }))
}
// Both callers supply a single ASCII hex component.
fn metadata_object_path(dir: &Path, hash: &str) -> PathBuf {
    const OBJECTS: &str = ".metadata-objects";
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
fn hydrate(dir: &Path, stored: Option<StoredDocument>) -> Result<Option<StorageMetadataDocument>> {
    stored
        .map(|stored| {
            ensure!(
                crate::io::is_sha256_hex(&stored.object_sha256),
                "invalid metadata object hash"
            );
            let bytes = bounded_read(
                &metadata_object_path(dir, &stored.object_sha256),
                SESSION_STORAGE_MAX_METADATA_BYTES,
            )?;
            ensure!(
                crate::io::sha256_matches(&bytes, &stored.object_sha256),
                "metadata object hash mismatch"
            );
            let value = serde_json::from_slice(&bytes)?;
            Ok(StorageMetadataDocument {
                etag: stored.etag,
                value,
            })
        })
        .transpose()
}
/// A successful PutBlob is a durable root before any chat message exists.
/// Even a later metadata tombstone does not remove the original receipt.
pub(crate) fn visit_blob_receipts(
    dir: &Path,
    cancelled: &dyn Fn() -> bool,
    mut visit: impl FnMut(proteus_contracts::contracts::StorageBlobRef) -> Result<()>,
) -> Result<()> {
    let objects = dir.join(".metadata-objects");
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
        let Some(raw) = key.strip_prefix(".blob-operation-") else {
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
            current
                .as_ref()
                .is_none_or(|document| document.etag == stored.etag
                    && document.object_sha256 == stored.object_sha256),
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
        ensure!(
            crate::io::is_sha256_hex(&stored.object_sha256),
            "invalid metadata object name"
        );
        let path = metadata_object_path(dir, &stored.object_sha256);
        let metadata = std::fs::symlink_metadata(&path)?;
        ensure!(
            record_store::regular_unique(&metadata) && objects.canonicalize()? == objects,
            "invalid metadata file"
        );
        remaining = remaining
            .checked_sub(usize::try_from(metadata.len())?)
            .ok_or_else(|| anyhow::anyhow!("metadata receipt budget exceeded"))?;
        let bytes = bounded_read(&path, SESSION_STORAGE_MAX_METADATA_BYTES)?;
        let mut tag = Context::new(&SHA256);
        tag.update(id.as_bytes());
        tag.update(&bytes);
        ensure!(
            crate::io::sha256_matches(&bytes, &stored.object_sha256)
                && digest_hex(tag.finish()) == stored.etag,
            "metadata receipt content changed"
        );
        let key = format!(".blob-operation-{id}");
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        let is_upload = hash_request(&(&key, None::<String>, &value))? == receipt.request_sha256;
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
    // Persisted etags hash the raw UUID followed by these same JSON bytes.
    let mut etag = Context::new(&SHA256);
    etag.update(operation_id.as_bytes());
    etag.update(&bytes);
    let etag = digest_hex(etag.finish());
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
/// Import compatibility stays inside storage. No consumer guesses local files.
fn legacy(dir: &Path, key: &str) -> Result<Option<StorageMetadataDocument>> {
    if !key.ends_with(".json") || key.starts_with(".storage-") {
        return Ok(None);
    }
    match bounded_read(&dir.join(key), SESSION_STORAGE_MAX_METADATA_BYTES) {
        Ok(bytes) => Ok(Some(StorageMetadataDocument {
            etag: sha256_hex(&bytes),
            value: serde_json::from_slice(&bytes)?,
        })),
        Err(error) if missing(&error) => Ok(None),
        Err(error) => Err(error),
    }
}
pub(crate) fn read(dir: &Path, key: &str) -> Result<Option<StorageMetadataDocument>> {
    if let Some(document) = lookup_document(dir, key)? {
        hydrate(dir, document)
    } else {
        legacy(dir, key)
    }
}
// Keep hashing the original compact JSON tuple, without retaining its bytes.
fn hash_request(request: &impl Serialize) -> Result<String> {
    let mut writer = crate::io::Sha256Writer::new();
    serde_json::to_writer(&mut writer, request)?;
    Ok(writer.finish_hex())
}

pub(crate) fn compare_exchange(
    dir: &Path,
    operation_id: Uuid,
    key: String,
    expected: Option<String>,
    value: Option<serde_json::Value>,
) -> Result<Option<StorageMetadataDocument>> {
    let request_hash = hash_request(&(&key, &expected, &value))?;
    let mut envelope: Envelope = load(dir)?;
    if let Some(receipt) = envelope.receipts.remove(&operation_id) {
        ensure!(
            receipt.request_sha256 == request_hash,
            "metadata operation id conflicts with earlier content"
        );
        // This request was already committed. Keep only the recorded result
        // while reading its object, not the request body and the whole ledger.
        drop((envelope, value));
        return hydrate(dir, receipt.document);
    }
    // This private ledger is published only after CAS succeeds; on success the
    // slot is overwritten anyway. Move its old pointer into verification.
    let actual = if let Some(document) = envelope.documents.get_mut(&key) {
        hydrate(dir, document.take())?
    } else {
        legacy(dir, &key)?
    };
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
            request_sha256: request_hash,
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
    // A rejected envelope must not leave an unreferenced object. On success,
    // the object is still published before the ledger can reference it.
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
        let delete_hash =
            hash_request(&(absent, None::<String>, None::<serde_json::Value>)).unwrap();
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
        let read_ok = read(dir.path(), "settings").unwrap().unwrap();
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
            assert!(read(dir.path(), "settings").is_err());
            assert!(load(dir.path()).is_err());
        }
        std::fs::write(&path, original).unwrap();
        assert_eq!(
            read(dir.path(), "settings").unwrap().unwrap().etag,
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
        assert_eq!(read(dir, "key").unwrap(), Some(latest));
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
