//! A writer can resume its bounded projection across worker restarts.
//! No usable authenticated boundary means strict replay.
use super::*;
use proteus_contracts::contracts::session_storage::resume_prefix::{LocalPrefix, PrefixReceipt};
use ring::hmac;
use sha2::digest::common::hazmat::SerializableState;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt};

const FILE: &str = ".storage-writer-v1";
const RECOVERY: &str = ".storage-recovery-v1";
const REFRESH_ROWS: u64 = 512;
const TAG: usize = 32;
const LIMIT: usize = suspended::CONVERSATION_BYTES + 512;

#[cfg(not(test))]
pub(super) fn key(create: bool) -> Result<hmac::Key> {
    let home = std::env::home_dir().context("no account home")?;
    key_in(&home, create)
}

#[cfg(test)]
pub(super) fn key(_: bool) -> Result<hmac::Key> {
    static KEY: std::sync::OnceLock<hmac::Key> = std::sync::OnceLock::new();
    Ok(KEY
        .get_or_init(|| {
            hmac::Key::generate(hmac::HMAC_SHA256, &ring::rand::SystemRandom::new()).unwrap()
        })
        .clone())
}

const KEY_DIR: &str = ".local/state/proteus-session";
const LEGACY_KEY_DIR: &str = ".cache/proteus-session";

fn key_in(home: &Path, create: bool) -> Result<hmac::Key> {
    use ring::rand::SecureRandom;
    let uid = home.metadata()?.uid();
    let dir = home.join(KEY_DIR);
    let path = dir.join("writer.key");
    if !path.try_exists()? {
        let legacy = home.join(LEGACY_KEY_DIR);
        let old = if legacy.join("writer.key").try_exists()? {
            check_key_dir(home, &legacy, uid, false)?;
            Some(read_key(&legacy.join("writer.key"), uid)?)
        } else {
            None
        };
        if !create {
            return Ok(hmac::Key::new(
                hmac::HMAC_SHA256,
                &old.context("no checkpoint key")?,
            ));
        }
        check_key_dir(home, &dir, uid, true)?;
        let raw = match old {
            Some(raw) => raw,
            None => {
                let mut raw = [0; 32];
                ring::rand::SystemRandom::new()
                    .fill(&mut raw)
                    .map_err(|_| anyhow::anyhow!("checkpoint randomness unavailable"))?;
                raw
            }
        };
        let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
        temp.write_all(&raw)?;
        temp.as_file().sync_all()?;
        match temp.persist_noclobber(&path) {
            Ok(_) => std::fs::File::open(&dir)?.sync_all()?,
            Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.error.into()),
        }
    }
    check_key_dir(home, &dir, uid, false)?;
    Ok(hmac::Key::new(hmac::HMAC_SHA256, &read_key(&path, uid)?))
}

fn check_key_dir(home: &Path, dir: &Path, uid: u32, create: bool) -> Result<()> {
    let paths: Vec<_> = dir
        .ancestors()
        .take_while(|p| p.starts_with(home))
        .collect();
    ensure!(paths.last() == Some(&home), "invalid checkpoint root");
    for path in paths.into_iter().rev() {
        if create && path != home {
            match std::fs::DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let meta = path.symlink_metadata()?;
        ensure!(
            meta.is_dir()
                && meta.uid() == uid
                && meta.mode() & (if path == dir { 0o077 } else { 0o022 }) == 0,
            "untrusted checkpoint directory"
        );
    }
    Ok(())
}

fn read_key(path: &Path, uid: u32) -> Result<[u8; 32]> {
    use rustix::fs::{Mode, OFlags, open};
    let mut file = std::fs::File::from(open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.uid() == uid
            && meta.mode() & 0o077 == 0
            && meta.nlink() == 1
            && meta.len() == 32,
        "invalid checkpoint key"
    );
    let mut raw = [0; 32];
    file.read_exact(&mut raw)?;
    Ok(raw)
}

fn identity(owner: &ConversationOwner) -> Result<ring::digest::Digest> {
    Ok(ring::digest::digest(
        &ring::digest::SHA256,
        &serde_json::to_vec(owner)?,
    ))
}

pub(super) fn save(backend: &WriterBackend, file: &std::fs::File) -> Result<()> {
    let Some((_, tip)) = &backend.verified else {
        return Ok(());
    };
    if tip.revision.session_seq < 128 {
        return Ok(());
    }
    let body = encode(&backend.owner, &tip.hash, file)?;
    save_body(backend, &key(true)?, tip.revision, &body)
}

pub(super) fn save_recovered(backend: &WriterBackend, fold: &Fold) -> Result<()> {
    let (_, tip) = backend.verified.as_ref().context("unverified cold state")?;
    let (key, body) = working_bytes(&backend.owner, &tip.hash, fold)?;
    save_body(backend, &key, tip.revision, &body)
}

fn save_body(
    backend: &WriterBackend,
    key: &hmac::Key,
    head: StorageRevision,
    body: &[u8],
) -> Result<()> {
    let tag = backend.writer.seal_checkpoint(key, position(head), body)?;
    ensure!(backend.verified_files(), "source changed during checkpoint");
    publish(&backend.owner, &tag, body, true)
}

// Only seed a missing checkpoint after strict replay. A concurrent writer
// owns any newer checkpoint and must never be overwritten by this reader.
pub(super) fn seed(saved: &Admission) -> Result<()> {
    let SavedFold::Anonymous(staged) = &saved.fold else {
        return Ok(());
    };
    let owner = &saved.owner;
    if owner
        .root
        .parent()
        .context("missing session directory")?
        .join(FILE)
        .try_exists()?
    {
        return Ok(());
    }
    let body = encode(owner, &saved.hash, staged.file())?;
    let tag = saved.proof.seal_checkpoint(&key(true)?, &body);
    publish(owner, &tag, &body, false)
}

fn encode(owner: &ConversationOwner, hash: &HashContext, file: &std::fs::File) -> Result<Vec<u8>> {
    let len = usize::try_from(file.metadata()?.len())?;
    ensure!(len <= suspended::CONVERSATION_BYTES, "fold too large");
    let mut body = Vec::with_capacity(len + 512);
    body.extend_from_slice(identity(owner)?.as_ref());
    body.extend_from_slice(&hash.serialize());
    let offset = body.len();
    body.resize(offset + len, 0);
    file.read_exact_at(&mut body[offset..], 0)?;
    Ok(body)
}

fn publish(owner: &ConversationOwner, tag: &hmac::Tag, body: &[u8], replace: bool) -> Result<()> {
    let dir = owner.root.parent().context("missing session directory")?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(tag.as_ref())?;
    temp.write_all(body)?;
    if replace {
        temp.persist(dir.join(FILE))?;
    } else {
        temp.persist_noclobber(dir.join(FILE))?;
    }
    Ok(())
}

fn read_checkpoint(path: &Path) -> Result<Vec<u8>> {
    prepared::check_regular(path)?;
    let (mut file, size) = open_checkpoint(path)?;
    // Both files are published by rename. A header can push a fold just
    // past 32 MiB, so read exactly the opened file's size and check EOF.
    let mut bytes = vec![0; size];
    file.read_exact(&mut bytes)?;
    ensure!(file.read(&mut [0])? == 0, "checkpoint file grew");
    Ok(bytes)
}

pub(super) fn load(owner: &ConversationOwner) -> Result<(ConversationSnapshot, Box<Admission>)> {
    let path = owner
        .root
        .parent()
        .context("missing session directory")?
        .join(FILE);
    let bytes = read_checkpoint(&path)?;
    let (tag, body) = bytes
        .split_at_checked(TAG)
        .context("missing checkpoint tag")?;
    let tail = open_tail(owner)?;
    let proof = tail.authenticate_checkpoint(&key(false)?, body, tag)?;
    let (id, rest) = body
        .split_at_checked(32)
        .context("missing checkpoint owner")?;
    ensure!(
        id == identity(owner)?.as_ref(),
        "different checkpoint owner"
    );
    let (state, data) = rest
        .split_at_checked(HashContext::new().serialize().len())
        .context("missing digest")?;
    let hash = HashContext::deserialize(&state.try_into()?)
        .map_err(|_| anyhow::anyhow!("invalid digest"))?;
    let fold = decode_fold(owner, data)?;
    drop(bytes);
    ensure!(
        position(fold.revision()) == tail.head(),
        "stale checkpoint revision"
    );
    let prefix = verified_base(owner)?;
    let snapshot =
        ConversationSnapshot::new(prefix, tail, owner.launch.binding.session_id, hash.clone());
    Ok((
        snapshot,
        Box::new(Admission {
            owner: owner.clone(),
            hash,
            proof,
            fold: SavedFold::Replayed(Box::new(fold)),
        }),
    ))
}

fn verified_base(owner: &ConversationOwner) -> Result<Arc<VerifiedPrefix>> {
    let artifact = prepared::load_prepared(&owner.root)?;
    ensure!(
        artifact.prepared.launch == owner.launch
            && artifact.prepared.source_revision == owner.source_revision,
        "changed donor"
    );
    let stage = artifact.open_stage(|_, _, _| Ok(()))?;
    ensure!(
        stage.rows() == owner.source_revision.session_seq,
        "changed donor boundary"
    );
    Ok(Arc::new(VerifiedPrefix {
        stage: StageMutex::new(stage),
        root: Box::from(owner.root.as_path()),
        rows: owner.source_revision.session_seq,
    }))
}

// Keep old full folds readable. A distinct non-JSON prefix forces older
// readers to fall back to the journal instead of installing just the suffix.
const SPLIT: &[u8] = b"prefix-v1:";
const SPLIT_AT: usize = suspended::CONVERSATION_BYTES;

// A borrowed Fold avoids duplicating the usage ledger or request metadata.
// Its validation state alone has a different history vector. This is serialized
// only inside the authenticated working-state envelope, never on a wire.
#[derive(serde::Serialize)]
struct Suffix<'a> {
    validation: proteus_session_semantics::JournalValidationState,
    model_context_v2: &'a proteus_session_semantics::ModelContextProjection,
    usage: &'a UsageProjection,
    session_seq: u64,
}

fn encode_split(owner: &ConversationOwner, fold: &Fold, mut body: Vec<u8>) -> Result<Vec<u8>> {
    let history = fold.validation.history();
    let dir = owner.root.parent().context("missing session directory")?;
    let mut slot = fold.residency.restart.lock().unwrap();
    let receipt = match *slot {
        // The fold invalidates this hint on truncation or replacement. Never
        // re-encode a large immutable prefix at every subsequent settlement.
        Some(p)
            if p.rows <= history.len()
                && crate::fold::remaining_payload_bytes(&history[p.rows..], SPLIT_AT / 2) != 0 =>
        {
            p
        }
        _ => {
            let p = PrefixReceipt::publish(dir, owner.launch.binding.session_id, history)?;
            *slot = Some(p);
            p
        }
    };
    let suffix = Suffix {
        validation: fold.validation.checkpoint_suffix(receipt.rows),
        model_context_v2: &fold.model_context,
        usage: &fold.usage,
        session_seq: fold.session_seq,
    };
    body.extend_from_slice(SPLIT);
    let out = crate::io::limited_writer(
        &mut body,
        suspended::CONVERSATION_BYTES - SPLIT.len(),
        "working state exceeds its budget",
    );
    serde_json::to_writer(out, &(receipt, suffix))?;
    Ok(body)
}

fn decode_fold(owner: &ConversationOwner, bytes: &[u8]) -> Result<Fold> {
    let Some(bytes) = bytes.strip_prefix(SPLIT) else {
        return Ok(serde_json::from_slice(bytes)?);
    };
    let (receipt, mut fold): (PrefixReceipt, Fold) = serde_json::from_slice(bytes)?;
    let prefix = LocalPrefix::read(
        owner.root.parent().context("missing session directory")?,
        owner.launch.binding.session_id,
    )?;
    ensure!(prefix.receipt() == receipt, "different checkpoint prefix");
    fold.validation
        .restore_checkpoint_prefix(prefix.into_messages())?;
    *fold.residency.restart.get_mut().unwrap() = Some(receipt);
    fold.evict_history();
    Ok(fold)
}

// The working state and archive tip are committed in one SQLite transaction.
// No display data or client-provided cache is accepted as executable state.
pub(super) fn working_bytes(
    owner: &ConversationOwner,
    hash: &HashContext,
    fold: &Fold,
) -> Result<(hmac::Key, Vec<u8>)> {
    let mut body = Vec::new();
    body.extend_from_slice(identity(owner)?.as_ref());
    body.extend_from_slice(&hash.serialize());
    let body = if fold.payload_at_least(SPLIT_AT) {
        encode_split(owner, fold, body)?
    } else {
        fold.checkpoint_json(body, suspended::CONVERSATION_BYTES)?
            .context("working state exceeds its budget")?
    };
    Ok((key(true)?, body))
}

fn open_checkpoint(path: &Path) -> Result<(std::fs::File, usize)> {
    use rustix::fs::{Mode, OFlags, open};
    let file = std::fs::File::from(open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?);
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= LIMIT as u64,
        "invalid checkpoint file"
    );
    Ok((file, meta.len() as usize))
}

// Read only a scheduling hint on the ordinary path. The signature, owner,
// revision, anchor and suffix are always checked when the copy is consumed.
fn recovery_sequence(path: &Path) -> Result<u64> {
    let mut bytes = [0; 8];
    let (mut file, _) = open_checkpoint(path)?;
    file.read_exact(&mut bytes)?;
    Ok(u64::from_be_bytes(bytes))
}

// The writer alone refreshes one independent copy. It is outside the SQLite
// slot, so a lost working table is recoverable without a schema migration.
pub(super) fn backup(backend: &WriterBackend, replace: bool) -> Result<()> {
    let Some(at) = backend.working_at else {
        return Ok(());
    };
    if at.session_seq < 128 {
        return Ok(());
    }
    let dir = backend
        .owner
        .root
        .parent()
        .context("missing session directory")?;
    let path = dir.join(RECOVERY);
    if !replace
        && let Ok(saved) = recovery_sequence(&path)
        && at
            .session_seq
            .checked_sub(saved)
            .is_some_and(|age| age < REFRESH_ROWS)
    {
        return Ok(());
    }
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    backend.writer.copy_working_state(LIMIT, &mut temp)?;
    ensure!(backend.verified_files(), "changed recovery source");
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    crate::io::sync_directory(dir)
}

pub(super) fn working(owner: &ConversationOwner) -> Result<(ConversationSnapshot, Box<Admission>)> {
    restore(owner, None).or_else(|_| {
        let dir = owner.root.parent().context("missing session directory")?;
        let bytes = read_checkpoint(&dir.join(RECOVERY))?;
        restore(owner, Some(bytes))
    })
}

fn restore(
    owner: &ConversationOwner,
    backup: Option<Vec<u8>>,
) -> Result<(ConversationSnapshot, Box<Admission>)> {
    let files = cache::SourceFiles::observe(owner).context("missing working source")?;
    let tail = open_tail(owner)?;
    let id = owner.launch.binding.session_id;
    let detached = backup.is_some();
    let ((fold, hash, at), proof) = tail.restore_working_state(
        &key(false)?,
        LIMIT,
        backup,
        |at, body| {
            let (identity_bytes, rest) = body
                .split_at_checked(32)
                .context("missing working identity")?;
            ensure!(
                identity_bytes == identity(owner)?.as_ref(),
                "working session mismatch"
            );
            let (sha, bytes) = rest
                .split_at_checked(HashContext::new().serialize().len())
                .context("missing working digest")?;
            let hash = HashContext::deserialize(&sha.try_into()?)
                .map_err(|_| anyhow::anyhow!("invalid working digest"))?;
            let fold = decode_fold(owner, bytes)?;
            ensure!(
                position(fold.revision()) == at,
                "working state revision mismatch"
            );
            Ok((fold, hash, revision(at)))
        },
        |(fold, hash, _), row| {
            let record = decode(
                &owner.root,
                id,
                row.receipt.current.session_seq,
                row.receipt.record_id,
                row.body,
            )?;
            fold.apply_replayed(id, record.into(), |_| {})?;
            ensure!(
                position(fold.revision()) == row.receipt.current,
                "invalid working suffix"
            );
            hash.update(row.body);
            Ok(())
        },
    )?;
    let prefix = verified_base(owner)?;
    ensure!(
        cache::SourceFiles::observe(owner).as_ref() == Some(&files),
        "working state changed during recovery"
    );
    let snapshot = ConversationSnapshot::new(prefix, tail, id, hash.clone());
    Ok((
        snapshot,
        Box::new(Admission {
            owner: owner.clone(),
            hash,
            proof,
            fold: SavedFold::Working(Box::new(fold), files, (!detached).then_some(at), None),
        }),
    ))
}

#[cfg(test)]
#[test]
fn checkpoint_read_reserves_the_observed_size_and_rejects_links_and_oversize() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(FILE);
    let data = vec![42; 128 * 1024 + 160];
    std::fs::write(&path, &data).unwrap();
    let bytes = read_checkpoint(&path).unwrap();
    assert_eq!(bytes, data);
    assert_eq!(bytes.capacity(), data.len());
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(read_checkpoint(&link).is_err());
    std::fs::File::create(&path)
        .unwrap()
        .set_len(LIMIT as u64 + 1)
        .unwrap();
    assert!(read_checkpoint(&path).is_err());
}

#[cfg(test)]
#[test]
fn checkpoint_key_is_private_stable_and_not_followed_through_links() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(key_in(dir.path(), false).is_err());
    let tag = hmac::sign(&key_in(dir.path(), true).unwrap(), b"bound");
    hmac::verify(&key_in(dir.path(), false).unwrap(), b"bound", tag.as_ref()).unwrap();
    let key = dir.path().join(KEY_DIR).join("writer.key");
    let other = dir.path().join("other");
    std::fs::rename(&key, &other).unwrap();
    symlink(&other, &key).unwrap();
    assert!(key_in(dir.path(), true).is_err());
}

#[cfg(test)]
#[test]
fn old_signatures_survive_cache_removal() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let old = home.path().join(LEGACY_KEY_DIR);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&old)
        .unwrap();
    let path = old.join("writer.key");
    std::fs::write(&path, [42; 32]).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let signature = hmac::sign(&key_in(home.path(), false).unwrap(), b"before");
    assert!(!home.path().join(KEY_DIR).exists());
    key_in(home.path(), true).unwrap();
    std::fs::remove_file(path).unwrap();
    hmac::verify(
        &key_in(home.path(), false).unwrap(),
        b"before",
        signature.as_ref(),
    )
    .unwrap();
}
