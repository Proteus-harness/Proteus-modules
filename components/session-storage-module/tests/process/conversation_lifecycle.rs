use super::{migrated_owner::append, *};
use proteus_contracts::{
    domain::{ImageRef, SessionId},
    model_standard::ContentPart,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Output,
};

/// Two real 1x1 PNGs (black and white). Paths are exercised by opening the
/// files, just as a model adapter does, in addition to both blob RPCs.
const BLACK: (&str, &str) = (
    "eaa4a94ea300e0d2c775968cbe42f0b5b51ceafdeb73d64e9efddf6d4e880865",
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==",
);
const WHITE: (&str, &str) = (
    "d44c0303173ecdb8ba72a7ab688f020583b31865537e2f9ab57e56aeec687807",
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGP4DwABAQEAsTj2FAAAAABJRU5ErkJggg==",
);

fn run(command: &str, source: &Path, id: SessionId) -> Output {
    Command::new(env!("CARGO_BIN_EXE_proteus-session-storage-module"))
        .arg(command)
        .arg(source)
        .arg(id.to_string())
        .env_remove(proteus_contracts::record_store::INTERNAL_WORKER_ENV)
        .output()
        .unwrap()
}

fn revision(output: Output) -> StorageRevision {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn create(client: &mut Client, root: &Path, workspace: &Path) -> StorageSessionDescriptor {
    let SessionStorageResponse::Session { descriptor } =
        client.execute(SessionStorageRequest::Create {
            config_root: root.into(),
            workspace_path: workspace.into(),
            session_id: new_session_id(),
            parent_session_id: Some(new_session_id()),
        })
    else {
        panic!("reservation")
    };
    descriptor
}

fn open(client: &mut Client, path: &Path) -> StorageSessionDescriptor {
    let SessionStorageResponse::Session { descriptor } =
        client.execute(SessionStorageRequest::Open { path: path.into() })
    else {
        panic!("open")
    };
    descriptor
}

fn acquire(client: &mut Client, session: &SessionLocator) -> (StorageWriterLease, StorageRevision) {
    let SessionStorageResponse::Writer { lease, revision } =
        client.execute(SessionStorageRequest::AcquireWriter {
            session: session.clone(),
        })
    else {
        panic!("writer")
    };
    (lease, revision)
}

fn put_png(
    client: &mut Client,
    lease: &StorageWriterLease,
    (sha, data): (&str, &str),
) -> CanonicalMessage {
    let SessionStorageResponse::Blob {
        local_path: Some(path),
        ..
    } = client.execute(SessionStorageRequest::PutBlob {
        lease: lease.clone(),
        operation_id: new_record_id(),
        data_base64: data.to_owned(),
        expected: StorageBlobRef {
            sha256: sha.to_owned(),
            bytes: 67,
        },
    })
    else {
        panic!("PNG upload")
    };
    CanonicalMessage::new(
        MessageRole::User,
        vec![ContentPart::Image {
            image: ImageRef {
                id: sha.into(),
                name: "sample.png".into(),
                mime_type: "image/png".into(),
                path,
            },
        }],
    )
}

fn assert_png(
    client: &mut Client,
    session: &SessionLocator,
    owner: &Path,
    image: &ImageRef,
    (sha, data): (&str, &str),
) {
    assert_eq!(image.id, sha);
    assert_eq!(image.path, owner.join("images").join(sha));
    assert_eq!(&fs::read(&image.path).unwrap()[..8], b"\x89PNG\r\n\x1a\n");
    let blob = StorageBlobRef {
        sha256: sha.into(),
        bytes: 67,
    };
    for request in [
        SessionStorageRequest::ReadBlob {
            session: session.clone(),
            blob: blob.clone(),
        },
        SessionStorageRequest::ReadBlobByHash {
            session: session.clone(),
            sha256: sha.into(),
            max_bytes: 67,
        },
    ] {
        assert_eq!(
            client.execute(request),
            SessionStorageResponse::BlobData {
                blob: blob.clone(),
                data_base64: data.into(),
            }
        );
    }
}

fn commit(client: &mut Client, commit: StorageCommit) -> StorageCommitAck {
    let SessionStorageResponse::Committed { ack } =
        client.execute(SessionStorageRequest::Commit { commit })
    else {
        panic!("commit")
    };
    ack
}

fn resume(client: &mut Client, lease: &StorageWriterLease) -> StorageConversation {
    let SessionStorageResponse::Resumed { state } = client.execute(SessionStorageRequest::Resume {
        lease: lease.clone(),
    }) else {
        panic!("resume")
    };
    state.conversation
}

struct Migrated {
    _config: tempfile::TempDir,
    _workspace: tempfile::TempDir,
    dir: PathBuf,
    journal: PathBuf,
    old: SessionLocator,
    first: StorageCommit,
}

impl Migrated {
    fn new(module: &str) -> Self {
        let config = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut client = Client::new(module);
        let descriptor = create(&mut client, config.path(), workspace.path());
        let old = descriptor.session;
        let dir = descriptor.local_path.unwrap();
        let journal = descriptor.record_location.unwrap();
        let (lease, start) = acquire(&mut client, &old);
        let message = put_png(&mut client, &lease, BLACK);
        let first = append(lease.clone(), start, message);
        let ack = commit(&mut client, first.clone());
        client.execute(SessionStorageRequest::ReleaseWriter { lease });
        client.kill();
        let before = fs::read(&journal).unwrap();
        assert_eq!(
            revision(run("--activate-conversation", &dir, old.session_id)),
            ack.revision
        );
        assert_eq!(fs::read(&journal).unwrap(), before);
        fs::rename(dir.join("images"), dir.join("donor-offline")).unwrap();
        Self {
            _config: config,
            _workspace: workspace,
            dir,
            journal,
            old,
            first,
        }
    }
}

#[test]
fn conversation_serves_and_appends_images_without_a_donor_store() {
    for module in ["jsonl", "sqlite"] {
        let f = Migrated::new(module);
        let before = fs::read(&f.journal).unwrap();
        let root = f.dir.join(".conversation");
        let mut client = Client::new(module);
        let session = open(&mut client, &f.dir).session;
        let (lease, previous) = acquire(&mut client, &session);
        let state = resume(&mut client, &lease);
        let black = state.messages[0].image_refs().next().unwrap();
        assert_png(&mut client, &session, &root, black, BLACK);

        // A retry carrying the old local path still names the same object.
        let mut retry = f.first.clone();
        retry.lease = lease.clone();
        assert_eq!(commit(&mut client, retry).revision, previous);
        let white = put_png(&mut client, &lease, WHITE);
        assert_png(
            &mut client,
            &session,
            &root,
            white.image_refs().next().unwrap(),
            WHITE,
        );
        let mut next = append(lease.clone(), previous, white);
        let JournalEntry::HistoryMutated(delta) = &mut next.entry else {
            unreachable!()
        };
        delta.mutation = HistoryMutationKind::Replace;
        delta.messages.insert(0, state.messages[0].clone());
        let ack = commit(&mut client, next);
        client.kill();

        let mut cold = Client::new(module);
        let SessionStorageResponse::Snapshot { snapshot } =
            cold.execute(SessionStorageRequest::OpenSnapshot {
                session: session.clone(),
            })
        else {
            panic!("cold snapshot")
        };
        let SessionStorageResponse::Conversation { conversation } =
            cold.execute(SessionStorageRequest::ReadConversation {
                snapshot,
                point: StorageHistoryPoint::Current,
            })
        else {
            panic!("cold history")
        };
        assert_eq!(conversation.revision, ack.revision);
        assert_eq!(conversation.messages.len(), 2);
        for (message, png) in conversation.messages.iter().zip([BLACK, WHITE]) {
            assert_png(
                &mut cold,
                &session,
                &root,
                message.image_refs().next().unwrap(),
                png,
            );
        }
        assert!(!f.dir.join("images").exists());
        assert_eq!(fs::read(&f.journal).unwrap(), before);
        assert_eq!(
            revision(run("--activate-conversation", &f.dir, f.old.session_id)),
            previous
        );
    }
}

#[test]
fn interrupted_preparation_is_retryable_but_never_moves_the_active_owner() {
    for module in ["jsonl", "sqlite"] {
        let config = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut client = Client::new(module);
        let descriptor = create(&mut client, config.path(), workspace.path());
        let path = descriptor.local_path.unwrap();
        let id = descriptor.session.session_id;
        let (lease, start) = acquire(&mut client, &descriptor.session);
        let png = put_png(&mut client, &lease, BLACK);
        let ack = commit(&mut client, append(lease.clone(), start, png));
        let receiver = path.join(".conversation");
        fs::create_dir(&receiver).unwrap();
        let partial = receiver.join("legacy-history.sqlite");
        fs::write(&partial, b"interrupted").unwrap();
        let activate = |id| run("--activate-conversation", &path, id);
        assert!(!activate(id).status.success(), "live writer was bypassed");
        client.execute(SessionStorageRequest::ReleaseWriter { lease });
        client.kill();
        assert!(!activate(new_session_id()).status.success());
        assert_eq!(fs::read(&partial).unwrap(), b"interrupted");

        // Fail a real copy, restore the one broken donor object and retry.
        let source = path.join("images").join(BLACK.0);
        let bytes = fs::read(&source).unwrap();
        fs::write(&source, b"bad digest").unwrap();
        assert!(!activate(id).status.success());
        assert!(!receiver.exists());
        let saved = fs::read_dir(&path)
            .unwrap()
            .filter_map(|e| e.ok())
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".conversation-incomplete-")
            })
            .unwrap()
            .path();
        assert_eq!(
            fs::read(saved.join("legacy-history.sqlite")).unwrap(),
            b"interrupted"
        );
        fs::write(&source, bytes).unwrap();
        assert_eq!(revision(activate(id)), ack.revision);

        let receipt = receiver.join("prepared-conversation.json");
        let backup = path.join("receipt.offline");
        let stage = fs::read(&partial).unwrap();
        fs::rename(&receipt, &backup).unwrap();
        assert!(
            !activate(id).status.success(),
            "active receiver was replaced"
        );
        assert_eq!(fs::read(&partial).unwrap(), stage);
        fs::rename(&backup, &receipt).unwrap();
        assert_eq!(revision(activate(id)), ack.revision);
        let mut cold = Client::new(module);
        let live = open(&mut cold, &path).session;
        assert_eq!(acquire(&mut cold, &live).1, ack.revision);
    }
}
