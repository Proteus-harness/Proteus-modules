//! Non-shipping physical journals for corruption, archive and swap tests.
use anyhow::{Result, bail};
use proteus_module_sdk::{
    Export,
    contracts::contracts::{
        ProcessComponentExportInitialize, SessionStorageRequest, SessionStorageResponse,
    },
    session_storage::{SessionStorageExport, SessionStorageModule},
};
use session_storage::{BackendKind, StorageService};

struct Journal(StorageService);

impl SessionStorageModule for Journal {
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

pub(super) fn load(binding: ProcessComponentExportInitialize) -> Result<Box<dyn Export>> {
    let kind = match binding.module_id.as_str() {
        "jsonl" => BackendKind::Jsonl,
        "sqlite" => BackendKind::Sqlite,
        other => bail!("unknown test journal {other}"),
    };
    Ok(Box::new(SessionStorageExport::new(
        binding,
        Journal(StorageService::new(kind)),
    )?))
}
