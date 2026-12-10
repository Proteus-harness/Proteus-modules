use std::sync::Arc;

use anyhow::{Result, bail};
use proteus_module_sdk::{
    Export,
    contracts::contracts::{
        PROCESS_SESSION_STORAGE_EXECUTE_METHOD, ProcessComponentExportInitialize,
        ProcessComponentExportManifest, SESSION_STORAGE_DISPLAY_PROJECTION_FEATURE,
        SESSION_STORAGE_DISPLAY_TAIL_FEATURE, SessionStorageRequest, SessionStorageResponse,
    },
    hosts::HostBridge,
    session_storage::{SessionStorageExport, SessionStorageModule},
};
use serde_json::Value;
use session_storage::{BackendKind, StorageService};

mod display_reply;
#[cfg(all(unix, feature = "private-conversation"))]
mod private_conversation;
#[cfg(feature = "private-record-store")]
mod record_store;

#[derive(Clone)]
struct Backend(Arc<StorageService>);
impl SessionStorageModule for Backend {
    fn supports_display_projection(&self) -> bool {
        true
    }

    fn supports_display_tail(&self) -> bool {
        self.0.supports_display_tail()
    }

    fn supports_delete_closed(&self) -> bool {
        true
    }

    fn execute(&self, request: SessionStorageRequest) -> Result<SessionStorageResponse> {
        self.0.execute(request)
    }
}
struct StorageExport {
    standard: SessionStorageExport<Backend>,
    backend: Backend,
    projection_negotiated: bool,
    tail_negotiated: bool,
}

impl Export for StorageExport {
    fn manifest(&self) -> ProcessComponentExportManifest {
        self.standard.manifest()
    }

    fn invoke(&self, method: &str, params: Value, host: &HostBridge) -> Result<Value> {
        if method != PROCESS_SESSION_STORAGE_EXECUTE_METHOD {
            return self.standard.invoke(method, params, host);
        }
        match params.get("operation").and_then(Value::as_str) {
            // Canonical reads, metadata and disposable caches do not
            // require projection negotiation.
            Some(
                "read_records" | "read_conversation" | "read_usage" | "read_metadata"
                | "read_cache" | "write_cache" | "commit_status" | "list" | "list_candidates",
            ) => {}
            Some("open_display_snapshot" | "read_display_records")
                if self.projection_negotiated => {}
            Some("read_display_tail") if self.tail_negotiated => {}
            // Leave the SDK in charge of all other operations and errors,
            // including unnegotiated display requests.
            _ => return self.standard.invoke(method, params, host),
        }
        let request: SessionStorageRequest = serde_json::from_value(params)?;
        // The concrete storage service validates every request before admission.
        display_reply::into_value(
            self.backend
                .0
                .execute_with_cancellation(request, &|| host.is_cancelled())?,
        )
    }
}

fn load(binding: ProcessComponentExportInitialize) -> Result<Box<dyn Export>> {
    if binding.slot != "session_storage" {
        bail!("unsupported storage slot {}", binding.slot);
    }
    let kind = match binding.module_id.as_str() {
        "jsonl" => BackendKind::Jsonl,
        "sqlite" => BackendKind::Sqlite,
        other => bail!("unsupported storage implementation {other}"),
    };
    let config = if binding.module_config.is_null() {
        None
    } else {
        Some(
            binding
                .module_config
                .as_object()
                .ok_or_else(|| anyhow::anyhow!("storage config must be an object"))?,
        )
    };
    if config.is_some_and(|config| !config.is_empty()) {
        bail!("unknown session storage configuration fields");
    }
    let backend = Backend(Arc::new(StorageService::new(kind)));
    let standard = SessionStorageExport::new(binding, backend.clone())?;
    let features = standard.manifest().module_features;
    let projection_negotiated = features
        .iter()
        .any(|feature| feature == SESSION_STORAGE_DISPLAY_PROJECTION_FEATURE);
    let tail_negotiated = features
        .iter()
        .any(|feature| feature == SESSION_STORAGE_DISPLAY_TAIL_FEATURE);
    Ok(Box::new(StorageExport {
        standard,
        backend,
        projection_negotiated,
        tail_negotiated,
    }))
}
fn main() {
    #[cfg(all(unix, feature = "private-conversation"))]
    if std::env::var_os(proteus_contracts::record_store::INTERNAL_WORKER_ENV).as_deref()
        == Some(std::ffi::OsStr::new(
            proteus_contracts::record_store::conversation::WORKER_CONTROL,
        ))
    {
        if let Err(error) = proteus_module_sdk::run_conversation_store(private_conversation::load) {
            eprintln!("{}: {error:#}", env!("CARGO_PKG_NAME"));
            std::process::exit(1);
        }
        return;
    }
    #[cfg(feature = "private-record-store")]
    if let Some(mode) = std::env::var_os(proteus_contracts::record_store::INTERNAL_WORKER_ENV) {
        use proteus_contracts::record_store::RecordStoreFormat::{
            JsonlAggregateV1, JsonlExecutionLogV1, SqliteAggregateV1, SqliteExecutionLogV1,
        };
        let result = if mode == SqliteAggregateV1.worker_control() {
            proteus_module_sdk::run_record_store(record_store::load)
        } else if mode == JsonlAggregateV1.worker_control() {
            proteus_module_sdk::run_jsonl_record_store(record_store::load_jsonl)
        } else if mode == SqliteExecutionLogV1.worker_control() {
            proteus_module_sdk::run_sqlite_execution_log(record_store::load_sqlite_execution)
        } else if mode == JsonlExecutionLogV1.worker_control() {
            proteus_module_sdk::run_jsonl_execution_log(record_store::load_jsonl_execution)
        } else {
            Err(anyhow::anyhow!(
                "invalid private RecordStore worker launch mode"
            ))
        };
        if let Err(error) = result {
            eprintln!("{}: {error:#}", env!("CARGO_PKG_NAME"));
            std::process::exit(1);
        }
        return;
    }
    let arguments: Vec<_> = std::env::args_os().collect();
    if arguments.len() == 2 && arguments[1] == "--version" {
        println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
        return;
    }
    #[cfg(all(unix, feature = "private-conversation"))]
    if arguments
        .get(1)
        .is_some_and(|arg| arg == "--activate-conversation")
    {
        let result = (|| -> Result<()> {
            anyhow::ensure!(
                arguments.len() == 4,
                "usage: --activate-conversation SESSION_DIRECTORY SESSION_UUID"
            );
            let id = arguments[3]
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("session UUID is not UTF-8"))?
                .parse::<proteus_contracts::domain::SessionId>()?;
            let revision =
                session_storage::activate_conversation(std::path::Path::new(&arguments[2]), id)?;
            println!("{}", serde_json::to_string(&revision)?);
            Ok(())
        })();
        if let Err(error) = result {
            eprintln!("{}: {error:#}", env!("CARGO_PKG_NAME"));
            std::process::exit(1);
        }
        return;
    }
    #[cfg(all(unix, feature = "private-conversation"))]
    if let Some(command @ ("--prepare-conversation" | "--verify-conversation")) =
        arguments.get(1).and_then(|argument| argument.to_str())
    {
        let result = (|| -> Result<()> {
            use session_storage::conversation_migration::{prepare, verify_prepared};
            use std::path::Path;

            let report = if command == "--prepare-conversation" {
                anyhow::ensure!(
                    arguments.len() == 5,
                    "usage: --prepare-conversation SESSION_DIRECTORY SESSION_UUID DESTINATION"
                );
                let session_id = arguments[3]
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("session UUID is not UTF-8"))?
                    .parse::<proteus_contracts::domain::SessionId>()?;
                prepare(
                    Path::new(&arguments[2]),
                    session_id,
                    Path::new(&arguments[4]),
                )?
            } else {
                anyhow::ensure!(
                    arguments.len() == 3,
                    "usage: --verify-conversation DESTINATION"
                );
                verify_prepared(Path::new(&arguments[2]))?
            };
            println!("{}", serde_json::to_string(&report)?);
            Ok(())
        })();
        if let Err(error) = result {
            eprintln!("{}: {error:#}", env!("CARGO_PKG_NAME"));
            std::process::exit(1);
        }
        return;
    }
    if arguments
        .get(1)
        .is_some_and(|arg| arg == "--compact-archive")
    {
        let result = (|| -> Result<()> {
            anyhow::ensure!(
                arguments.len() == 3,
                "usage: --compact-archive SESSION_DIRECTORY"
            );
            let report = session_storage::archive::compact_jsonl_archive(std::path::Path::new(
                &arguments[2],
            ))?;
            println!("{}", serde_json::to_string(&report)?);
            Ok(())
        })();
        if let Err(error) = result {
            eprintln!("{}: {error:#}", env!("CARGO_PKG_NAME"));
            std::process::exit(1);
        }
        return;
    }
    if let Err(error) = proteus_module_sdk::run(load) {
        eprintln!("{}: {error:#}", env!("CARGO_PKG_NAME"));
        std::process::exit(1);
    }
}
