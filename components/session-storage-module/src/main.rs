use std::sync::Arc;

use anyhow::{Result, bail, ensure};
use display_reply::Route::{Cancellable, Writer};
use proteus_contracts::standard_process_authority::{
    SESSION_STORAGE_PAGED_RESUME_FEATURE, SESSION_STORAGE_PREFIX_RESUME_FEATURE,
};
use proteus_module_sdk::{
    Export,
    contracts::contracts::{
        PROCESS_SESSION_STORAGE_EXECUTE_METHOD, ProcessComponentExportInitialize,
        ProcessComponentExportManifest, SESSION_STORAGE_ATTACHMENT_RETENTION_FEATURE,
        SESSION_STORAGE_CHECKPOINT_REBASE_FEATURE, SESSION_STORAGE_CHECKPOINT_SUFFIX_FEATURE,
        SESSION_STORAGE_DISPLAY_PROJECTION_FEATURE, SESSION_STORAGE_DISPLAY_TAIL_FEATURE,
        SESSION_STORAGE_MODEL_REQUEST_SUMMARY_FEATURE, SESSION_STORAGE_MODEL_STEPS_FEATURE,
        SESSION_STORAGE_USAGE_SUMMARY_FEATURE, SessionStorageRequest, SessionStorageResponse,
        UsageSummaryQuery, UsageSummaryReply,
    },
    contracts::storage::journal::{HistoryMutationKind, JournalEntry},
    hosts::HostBridge,
    session_storage::{SessionStorageExport, SessionStorageModule},
};
use serde_json::Value;
use session_storage::StorageService;

mod commit_reply;
mod display_reply;
mod paged_resume;
#[cfg(all(unix, feature = "private-conversation"))]
mod private_conversation;
#[cfg(feature = "private-record-store")]
mod record_store;

#[derive(Clone)]
struct Backend(Arc<StorageService>);
impl SessionStorageModule for Backend {
    fn supports_workspace_health(&self) -> bool {
        true
    }

    fn supports_model_request_summary(&self) -> bool {
        true
    }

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
const HISTORY_MATCH: &str = "history_match_v1";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryMatch {
    rows: usize,
    sha256: String,
}

struct StorageExport {
    history_match: bool,
    paged_resume: bool,
    resume_prefix: bool,
    model_steps: bool,
    usage_summary: bool,
    standard: SessionStorageExport<Backend>,
    backend: Backend,
    projection_negotiated: bool,
    tail_negotiated: bool,
    retention_negotiated: bool,
    compact_commit_ack: bool,
    commit_prefix: bool,
    checkpoint_suffix: bool,
    checkpoint_rebase: bool,
    model_request_summary: bool,
}

impl Export for StorageExport {
    fn manifest(&self) -> ProcessComponentExportManifest {
        let mut manifest = self.standard.manifest();
        if self.history_match {
            manifest.module_features.push(HISTORY_MATCH.into());
        }
        if self.usage_summary {
            manifest
                .module_features
                .push(SESSION_STORAGE_USAGE_SUMMARY_FEATURE.into());
        }
        if self.model_steps {
            manifest
                .module_features
                .push(SESSION_STORAGE_MODEL_STEPS_FEATURE.into());
        }
        if self.paged_resume {
            manifest
                .module_features
                .push(SESSION_STORAGE_PAGED_RESUME_FEATURE.into());
        }
        if self.resume_prefix {
            manifest
                .module_features
                .push(SESSION_STORAGE_PREFIX_RESUME_FEATURE.into());
        }
        if self.compact_commit_ack {
            manifest.module_features.push(commit_reply::FEATURE.into());
        }
        if self.commit_prefix {
            manifest.module_features.push(commit_reply::PREFIX.into());
        }
        if self.checkpoint_suffix {
            manifest
                .module_features
                .push(SESSION_STORAGE_CHECKPOINT_SUFFIX_FEATURE.into());
        }
        if self.checkpoint_rebase {
            manifest
                .module_features
                .push(SESSION_STORAGE_CHECKPOINT_REBASE_FEATURE.into());
        }
        manifest
    }

    fn invoke(&self, method: &str, mut params: Value, host: &HostBridge) -> Result<Value> {
        if method != PROCESS_SESSION_STORAGE_EXECUTE_METHOD {
            return self.standard.invoke(method, params, host);
        }
        if let Some(summary) = params.as_object_mut().and_then(|p| p.remove("summary")) {
            ensure!(self.usage_summary, "usage summary was not negotiated");
            let query: UsageSummaryQuery = serde_json::from_value(summary)?;
            let request: SessionStorageRequest = serde_json::from_value(params)?;
            request.validate()?;
            let SessionStorageRequest::ReadUsage { snapshot } = request else {
                bail!("usage summary requires read_usage")
            };
            let totals = self
                .backend
                .0
                .usage_summary(&snapshot, &query, &|| host.is_cancelled())?;
            return Ok(serde_json::to_value(UsageSummaryReply {
                snapshot,
                query,
                totals,
            })?);
        }
        if let Some(page) = params.as_object_mut().and_then(|p| p.remove("resume_page")) {
            ensure!(self.paged_resume, "paged resume was not negotiated");
            ensure!(
                self.resume_prefix || page.get("prefix").is_none(),
                "resume prefix was not negotiated"
            );
            return paged_resume::read(
                &self.backend.0,
                serde_json::from_value(params)?,
                serde_json::from_value(page)?,
                &|| host.is_cancelled(),
            );
        }
        let route = match params.get("operation").and_then(Value::as_str) {
            Some(
                "resume"
                | "read_committed_turn"
                | "commit"
                | "compare_exchange_metadata"
                | "compare_exchange_session_metadata",
            ) => Writer,
            Some("read_model_context_before_turn") => Cancellable,
            Some("open_snapshot") => Cancellable,
            Some("read_execution_state") => Cancellable,
            Some("read_writer_model_context_before_turn") => Cancellable,
            // Canonical reads, metadata and disposable caches do not
            // require projection negotiation.
            Some(
                "read_records" | "read_conversation" | "read_usage" | "read_metadata" | "read_blob"
                | "read_blob_by_hash" | "read_cache" | "write_cache" | "commit_status" | "list"
                | "list_candidates",
            ) => Cancellable,
            Some("open_display_snapshot" | "read_display_records")
                if self.projection_negotiated =>
            {
                Cancellable
            }
            Some("read_display_tail") if self.tail_negotiated => Cancellable,
            Some("inspect_attachment_retention") if self.retention_negotiated => Cancellable,
            // Leave the SDK in charge of all other operations and errors,
            // including unnegotiated display requests.
            _ => return self.standard.invoke(method, params, host),
        };
        // StorageService validates before admission on both paths.
        let prefix = if self.commit_prefix && params["operation"] == "commit" {
            params.as_object_mut().and_then(|p| p.remove("prefix"))
        } else {
            None
        };
        let expectation = if self.history_match
            && matches!(
                params["operation"].as_str(),
                Some("read_committed_turn" | "read_conversation")
            ) {
            params
                .as_object_mut()
                .and_then(|p| p.remove("history_match"))
                .map(serde_json::from_value::<HistoryMatch>)
                .transpose()?
        } else {
            None
        };
        let mut request = serde_json::from_value(params)?;
        if let Some(expectation) = expectation {
            return self.backend.0.with_history_match_reply(
                request, expectation.rows, &expectation.sha256, &|| host.is_cancelled(),
                |response, rows| match rows {
                    Some(rows) => display_reply::writer_history_into_value(response, rows),
                    None => Ok(serde_json::json!({"result":"history_match", "rows":expectation.rows, "sha256":expectation.sha256, "response":response})),
                },
            );
        }
        if let SessionStorageRequest::Commit { commit } = &request
            && matches!(commit.entry, JournalEntry::ModelRequestSummaryRecorded(_))
        {
            ensure!(
                self.model_request_summary,
                "model request summaries were not negotiated"
            );
        }
        if let SessionStorageRequest::Commit { commit } = &request
            && let JournalEntry::HistoryMutated(mutation) = &commit.entry
        {
            match mutation.mutation {
                HistoryMutationKind::CheckpointSuffix { .. } => ensure!(
                    self.checkpoint_suffix,
                    "checkpoint suffix was not negotiated"
                ),
                HistoryMutationKind::CheckpointRebase { .. } => ensure!(
                    self.checkpoint_rebase,
                    "checkpoint rebase was not negotiated"
                ),
                _ => {}
            }
        }
        let service = &self.backend.0;
        if matches!(
            &request,
            SessionStorageRequest::Resume { .. } | SessionStorageRequest::ReadCommittedTurn { .. }
        ) {
            return service.with_cancellable_writer_history_reply(
                &request,
                &|| host.is_cancelled(),
                display_reply::writer_history_into_value,
            );
        }
        let entry_digest = if let Some(prefix) = prefix {
            let Some(digest) =
                commit_reply::expand(service, &mut request, serde_json::from_value(prefix)?)
            else {
                return Ok(serde_json::json!({"result":"prefix_miss"}));
            };
            Some(digest)
        } else {
            self.compact_commit_ack
                .then(|| commit_reply::request_digest(&request))
                .flatten()
        };
        if let Some(digest) = entry_digest {
            return service.with_commit_reply(request, |response, unchanged| {
                if let Some(reply) = commit_reply::compact(&response, digest, unchanged) {
                    return Ok(reply);
                }
                display_reply::into_value(response, route)
            });
        }
        let mut response = match route {
            Writer => service.execute(request)?,
            Cancellable => service.execute_with_cancellation(request, &|| host.is_cancelled())?,
        };
        if let SessionStorageResponse::ExecutionState {
            explicit_history_prefix_len,
            model_steps,
            ..
        } = &mut response
        {
            if !self.checkpoint_suffix {
                *explicit_history_prefix_len = None;
            }
            if !self.model_steps {
                *model_steps = None;
            }
        }
        display_reply::into_value(response, route)
    }
}

fn load(binding: ProcessComponentExportInitialize) -> Result<Box<dyn Export>> {
    if binding.slot != "session_storage" {
        bail!("unsupported storage slot {}", binding.slot);
    }
    if binding.module_id != "conversation" {
        bail!(
            "unsupported chat storage {}; select conversation",
            binding.module_id
        );
    }
    if !binding.module_config.is_null()
        && !binding
            .module_config
            .as_object()
            .is_some_and(|config| config.is_empty())
    {
        bail!("Conversation has no configurable storage format");
    }
    let service = StorageService::conversation();
    let backend = Backend(Arc::new(service));
    let history_match = binding
        .host_features
        .iter()
        .any(|name| name == HISTORY_MATCH);
    let usage_summary = binding
        .host_features
        .iter()
        .any(|name| name == SESSION_STORAGE_USAGE_SUMMARY_FEATURE);
    let model_steps = binding
        .host_features
        .iter()
        .any(|name| name == SESSION_STORAGE_MODEL_STEPS_FEATURE);
    let paged_resume = binding
        .host_features
        .iter()
        .any(|name| name == SESSION_STORAGE_PAGED_RESUME_FEATURE);
    let resume_prefix = cfg!(unix)
        && paged_resume
        && binding
            .host_features
            .iter()
            .any(|name| name == SESSION_STORAGE_PREFIX_RESUME_FEATURE);
    let compact_commit_ack = binding
        .host_features
        .iter()
        .any(|feature| feature == commit_reply::FEATURE);
    let commit_prefix = compact_commit_ack
        && binding
            .host_features
            .iter()
            .any(|f| f == commit_reply::PREFIX);
    let checkpoint_suffix = binding
        .host_features
        .iter()
        .any(|feature| feature == SESSION_STORAGE_CHECKPOINT_SUFFIX_FEATURE);
    let checkpoint_rebase = checkpoint_suffix
        && binding
            .host_features
            .iter()
            .any(|feature| feature == SESSION_STORAGE_CHECKPOINT_REBASE_FEATURE);
    let standard = SessionStorageExport::new(binding, backend.clone())?;
    let features = standard.manifest().module_features;
    let projection_negotiated = features
        .iter()
        .any(|feature| feature == SESSION_STORAGE_DISPLAY_PROJECTION_FEATURE);
    let tail_negotiated = features
        .iter()
        .any(|feature| feature == SESSION_STORAGE_DISPLAY_TAIL_FEATURE);
    Ok(Box::new(StorageExport {
        history_match,
        paged_resume,
        resume_prefix,
        model_steps,
        usage_summary,
        standard,
        backend,
        projection_negotiated,
        tail_negotiated,
        compact_commit_ack,
        commit_prefix,
        checkpoint_suffix,
        checkpoint_rebase,
        model_request_summary: features
            .iter()
            .any(|feature| feature == SESSION_STORAGE_MODEL_REQUEST_SUMMARY_FEATURE),
        retention_negotiated: features
            .iter()
            .any(|feature| feature == SESSION_STORAGE_ATTACHMENT_RETENTION_FEATURE),
    }))
}
fn main() {
    proteus_module_runtime::initialize_process();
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
            proteus_module_sdk::run_record_store(record_store::load(SqliteAggregateV1))
        } else if mode == JsonlAggregateV1.worker_control() {
            proteus_module_sdk::run_jsonl_record_store(record_store::load(JsonlAggregateV1))
        } else if mode == SqliteExecutionLogV1.worker_control() {
            proteus_module_sdk::run_sqlite_execution_log(record_store::load(SqliteExecutionLogV1))
        } else if mode == JsonlExecutionLogV1.worker_control() {
            proteus_module_sdk::run_jsonl_execution_log(record_store::load(JsonlExecutionLogV1))
        } else {
            Err(anyhow::anyhow!(
                "invalid private RecordStore worker launch mode"
            ))
        };
    }
    match std::env::args_os().skip(1).collect::<Vec<_>>().as_slice() {
        [] => proteus_module_sdk::run(load),
        [flag] if flag == "--version" => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => bail!("usage: proteus-session-storage-module [--version]"),
    }
}
