use super::*;
use proteus_contracts::contracts::StorageMetadataDocument;

#[test]
fn cache_file_bytes_and_failed_replacement_are_stable() {
    for kind in backends() {
        let mut f = Fixture::new(kind);
        f.append(vec![text("cache source")]);
        let mut source = f.snapshot();
        // A long, escaped handle still describes the same prefix.
        source.snapshot_id = "\n".repeat(530_000);
        source.snapshot_id.push('x');
        let value = serde_json::json!({"parts":["\u{0000}","юникод", {"text":"Z".repeat(24_000)}]});
        let etag = storage_value_etag(&value).unwrap();
        let source_json = serde_json::to_string(&source).unwrap();
        let value_json = serde_json::to_string(&value).unwrap();
        let key = "display.pages";
        let expected =
            format!(r#"{{"etag":"{etag}","source":{source_json},"value":{value_json}}}"#);
        let read = SessionStorageRequest::ReadCache {
            session: source.session.clone(),
            key: key.into(),
            source: Some(source.clone()),
        };
        let request = SessionStorageRequest::WriteCache {
            session: source.session.clone(),
            key: key.into(),
            source,
            value: value.clone(),
        };
        let path = f.descriptor.local_path.as_ref().unwrap().join(format!(
            ".storage-cache-{}.json",
            crate::io::sha256_hex(key.as_bytes())
        ));
        assert_eq!(
            f.service.execute(request.clone()).unwrap(),
            SessionStorageResponse::CacheWritten {
                etag: Some(etag.clone())
            }
        );
        assert_eq!(std::fs::read(&path).unwrap(), expected.as_bytes());
        assert_eq!(
            f.service.execute(read.clone()).unwrap(),
            SessionStorageResponse::Metadata {
                document: Some(StorageMetadataDocument {
                    etag: etag.clone(),
                    value: value.clone()
                }),
            }
        );
        for tag in ["f".repeat(63), "f".repeat(64), "f".repeat(65)] {
            assert_ne!(tag, etag);
            let broken =
                format!(r#"{{"etag":"{tag}","source":{source_json},"value":{value_json}}}"#);
            std::fs::write(&path, broken).unwrap();
            assert_eq!(
                f.service.execute(read.clone()).unwrap(),
                SessionStorageResponse::Metadata { document: None },
            );
        }
        let mut damaged: serde_json::Value = serde_json::from_str(&expected).unwrap();
        damaged["value"]["parts"][1] = serde_json::json!("changed");
        std::fs::write(&path, serde_json::to_vec(&damaged).unwrap()).unwrap();
        assert_eq!(
            f.service.execute(read.clone()).unwrap(),
            SessionStorageResponse::Metadata { document: None }
        );
        let legacy = format!(r#"{{"source":{source_json},"value":{value_json}}}"#);
        std::fs::write(&path, legacy).unwrap();
        assert_eq!(
            f.service.execute(read).unwrap(),
            SessionStorageResponse::Metadata {
                document: Some(StorageMetadataDocument { etag, value })
            }
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap(); // force rename failure
        assert_eq!(
            f.service.execute(request).unwrap(),
            SessionStorageResponse::CacheWritten { etag: None }
        );
        assert!(path.is_dir());
        assert!(
            !std::fs::read_dir(path.parent().unwrap()).unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp"))
        );
    }
}
