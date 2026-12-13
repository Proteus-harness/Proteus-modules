use std::sync::Arc;

use anyhow::{Result, bail};
use proteus_module_sdk::{
    Export,
    contracts::contracts::{
        PROCESS_SESSION_STORAGE_EXECUTE_METHOD, ProcessComponentExportInitialize,
        ProcessComponentExportManifest, SESSION_STORAGE_ATTACHMENT_RETENTION_FEATURE,
        SESSION_STORAGE_DISPLAY_PROJECTION_FEATURE, SESSION_STORAGE_DISPLAY_TAIL_FEATURE,
        SessionStorageRequest, SessionStorageResponse,
    },
    hosts::HostBridge,
    session_storage::{SessionStorageExport, SessionStorageModule},
};
use serde::Deserialize;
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

    fn supports_attachment_retention(&self) -> bool {
        cfg!(unix)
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
    retention_negotiated: bool,
}

impl Export for StorageExport {
    fn manifest(&self) -> ProcessComponentExportManifest {
        let manifest = self.standard.manifest();
        #[cfg(all(unix, feature = "private-conversation"))]
        {
            use proteus_contracts::domain::{ConfigField, ConfigValueSchema, ModuleConfigSchema};
            let mut manifest = manifest;
            manifest.config_schema = Some(ModuleConfigSchema {
                fields: vec![ConfigField::new(
                    "new_conversations",
                    "Новые чаты в Conversation",
                    "Выбор действует со следующего запуска агента. Уже созданные чаты сохранят свой формат.",
                    ConfigValueSchema::Boolean {},
                )
                .with_default(StorageConfig::default().new_conversations)],
            });
            manifest
        }
        #[cfg(not(all(unix, feature = "private-conversation")))]
        manifest
    }

    fn invoke(&self, method: &str, params: Value, host: &HostBridge) -> Result<Value> {
        if method != PROCESS_SESSION_STORAGE_EXECUTE_METHOD {
            return self.standard.invoke(method, params, host);
        }
        match params.get("operation").and_then(Value::as_str) {
            Some(
                "resume"
                | "read_committed_turn"
                | "commit"
                | "compare_exchange_metadata"
                | "compare_exchange_session_metadata",
            ) => {
                // Keep writer-backed operations on the standard (non-cancellable)
                // path. Move owned history and metadata into the same wire slots as reads.
                let request: SessionStorageRequest = serde_json::from_value(params)?;
                request.validate()?;
                return display_reply::writer_into_value(self.backend.0.execute(request)?);
            }
            // Canonical reads, metadata and disposable caches do not
            // require projection negotiation.
            Some(
                "read_records" | "read_conversation" | "read_usage" | "read_metadata"
                | "read_cache" | "write_cache" | "commit_status" | "list" | "list_candidates",
            ) => {}
            Some("open_display_snapshot" | "read_display_records")
                if self.projection_negotiated => {}
            Some("read_display_tail") if self.tail_negotiated => {}
            Some("inspect_attachment_retention") if self.retention_negotiated => {}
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

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct StorageConfig {
    #[cfg(all(unix, feature = "private-conversation"))]
    new_conversations: bool,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            #[cfg(all(unix, feature = "private-conversation"))]
            new_conversations: true,
        }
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
    let config = match &binding.module_config {
        Value::Null => StorageConfig::default(),
        Value::Object(_) => StorageConfig::deserialize(&binding.module_config)?,
        _ => bail!("storage config must be an object"),
    };
    #[cfg(all(unix, feature = "private-conversation"))]
    let service = if config.new_conversations {
        StorageService::with_new_conversations(kind)
    } else {
        StorageService::new(kind)
    };
    #[cfg(not(all(unix, feature = "private-conversation")))]
    let service = {
        let _ = config;
        StorageService::new(kind)
    };
    let backend = Backend(Arc::new(service));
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
        retention_negotiated: features
            .iter()
            .any(|feature| feature == SESSION_STORAGE_ATTACHMENT_RETENTION_FEATURE),
    }))
}
fn main() {
    if let Err(error) = run() {
        eprintln!("{}: {error:#}", env!("CARGO_PKG_NAME"));
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    #[cfg(all(unix, feature = "private-conversation"))]
    if std::env::var_os(proteus_contracts::record_store::INTERNAL_WORKER_ENV).as_deref()
        == Some(std::ffi::OsStr::new(
            proteus_contracts::record_store::conversation::WORKER_CONTROL,
        ))
    {
        return proteus_module_sdk::run_conversation_store(private_conversation::load);
    }
    #[cfg(feature = "private-record-store")]
    if let Some(mode) = std::env::var_os(proteus_contracts::record_store::INTERNAL_WORKER_ENV) {
        use proteus_contracts::record_store::RecordStoreFormat::{
            JsonlAggregateV1, JsonlExecutionLogV1, SqliteAggregateV1, SqliteExecutionLogV1,
        };
        return if mode == SqliteAggregateV1.worker_control() {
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
    }
    let arguments: Vec<_> = std::env::args_os().collect();
    if arguments.len() == 2 && arguments[1] == "--version" {
        println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    #[cfg(all(unix, feature = "private-conversation"))]
    if let Some(command @ ("--activate-conversation" | "--rollback-conversation")) =
        arguments.get(1).and_then(|argument| argument.to_str())
    {
        anyhow::ensure!(
            arguments.len() == 4,
            "usage: {command} SESSION_DIRECTORY SESSION_UUID"
        );
        let id = arguments[3]
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("session UUID is not UTF-8"))?
            .parse::<proteus_contracts::domain::SessionId>()?;
        let dir = std::path::Path::new(&arguments[2]);
        let revision = if command == "--activate-conversation" {
            session_storage::activate_conversation(dir, id)?
        } else {
            session_storage::rollback_conversation(dir, id)?
        };
        println!("{}", serde_json::to_string(&revision)?);
        return Ok(());
    }
    #[cfg(all(unix, feature = "private-conversation"))]
    if let Some(command @ ("--prepare-conversation" | "--verify-conversation")) =
        arguments.get(1).and_then(|argument| argument.to_str())
    {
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
        return Ok(());
    }
    if arguments
        .get(1)
        .is_some_and(|arg| arg == "--compact-archive")
    {
        anyhow::ensure!(
            arguments.len() == 3,
            "usage: --compact-archive SESSION_DIRECTORY"
        );
        let report =
            session_storage::archive::compact_jsonl_archive(std::path::Path::new(&arguments[2]))?;
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }
    proteus_module_sdk::run(load)
}
