//! Factory for one private, callback-free aggregate RecordStore slot.
use anyhow::{Result, bail, ensure};
use proteus_contracts::record_store::{
    ACCEPTED, APPEND_ACCEPTED, CONTRACT_VERSION, JSONL_MODULE_ID, MODULE_ID, RecordStoreFormat,
    SLOT, execution_log::ExecutionLogInit,
};
use proteus_module_sdk::{
    Export,
    contracts::contracts::{
        ProcessComponentExportInitialize, ProcessComponentExportManifest, ProcessModuleComposition,
    },
    hosts::HostBridge,
};
use serde_json::Value;
mod accepted_record;
mod jsonl;
mod slot;
mod sqlite;

use self::{jsonl::JsonlRecordStore, sqlite::RecordStore};

enum Store {
    Sqlite(RecordStore),
    Jsonl(JsonlRecordStore),
    ExecutionSqlite(RecordStore),
    ExecutionJsonl(JsonlRecordStore),
}

pub(super) fn load(binding: ProcessComponentExportInitialize) -> Result<Box<dyn Export>> {
    bind(binding, MODULE_ID)
}

pub(super) fn load_jsonl(binding: ProcessComponentExportInitialize) -> Result<Box<dyn Export>> {
    bind(binding, JSONL_MODULE_ID)
}

pub(super) fn load_sqlite_execution(
    binding: ProcessComponentExportInitialize,
) -> Result<Box<dyn Export>> {
    bind_execution(binding, RecordStoreFormat::SqliteExecutionLogV1)
}

pub(super) fn load_jsonl_execution(
    binding: ProcessComponentExportInitialize,
) -> Result<Box<dyn Export>> {
    bind_execution(binding, RecordStoreFormat::JsonlExecutionLogV1)
}

fn bind_execution(
    binding: ProcessComponentExportInitialize,
    expected: RecordStoreFormat,
) -> Result<Box<dyn Export>> {
    validate_export(&binding, expected.module_id())?;
    let init: ExecutionLogInit = serde_json::from_value(binding.module_config)?;
    ensure!(
        init.format == expected,
        "unexpected private execution log format"
    );
    let host_root = std::env::current_dir()?;
    Ok(Box::new(match expected {
        RecordStoreFormat::SqliteExecutionLogV1 => {
            Store::ExecutionSqlite(RecordStore::bind_execution(&host_root, init)?)
        }
        RecordStoreFormat::JsonlExecutionLogV1 => {
            Store::ExecutionJsonl(JsonlRecordStore::bind_execution(&host_root, init)?)
        }
        _ => bail!("invalid ExecutionLog/v1 worker"),
    }))
}

fn bind(binding: ProcessComponentExportInitialize, expected: &str) -> Result<Box<dyn Export>> {
    validate_export(&binding, expected)?;
    let init = serde_json::from_value(binding.module_config)?;
    let host_root = std::env::current_dir()?;
    Ok(Box::new(match expected {
        MODULE_ID => Store::Sqlite(RecordStore::bind(&host_root, init)?),
        JSONL_MODULE_ID => Store::Jsonl(JsonlRecordStore::bind(&host_root, init)?),
        _ => bail!("invalid private RecordStore worker"),
    }))
}

fn validate_export(binding: &ProcessComponentExportInitialize, expected: &str) -> Result<()> {
    ensure!(
        binding.slot == SLOT
            && binding.module_id == expected
            && binding.contract_version == CONTRACT_VERSION
            && binding.composition == ProcessModuleComposition::SelectOne
            && binding.host_features.is_empty(),
        "invalid private RecordStore binding"
    );
    Ok(())
}

impl Export for Store {
    fn manifest(&self) -> ProcessComponentExportManifest {
        ProcessComponentExportManifest {
            slot: SLOT.into(),
            module_id: match self {
                Self::Sqlite(_) | Self::ExecutionSqlite(_) => MODULE_ID,
                Self::Jsonl(_) | Self::ExecutionJsonl(_) => JSONL_MODULE_ID,
            }
            .into(),
            contract_version: CONTRACT_VERSION.into(),
            composition: ProcessModuleComposition::SelectOne,
            module_features: Vec::new(),
            config_schema: None,
        }
    }

    fn invoke(&self, method: &str, params: Value, _host: &HostBridge) -> Result<Value> {
        Ok(match (self, method) {
            (Self::Sqlite(store), APPEND_ACCEPTED) => {
                serde_json::to_value(store.append_accepted(serde_json::from_value(params)?)?)?
            }
            (Self::Jsonl(store), APPEND_ACCEPTED) => {
                serde_json::to_value(store.append_accepted(serde_json::from_value(params)?)?)?
            }
            (Self::ExecutionSqlite(store), APPEND_ACCEPTED) => {
                serde_json::to_value(store.append_execution(serde_json::from_value(params)?)?)?
            }
            (Self::ExecutionJsonl(store), APPEND_ACCEPTED) => {
                serde_json::to_value(store.append_execution(serde_json::from_value(params)?)?)?
            }
            (Self::Sqlite(store), ACCEPTED) => {
                serde_json::to_value(store.accepted(serde_json::from_value(params)?)?)?
            }
            (Self::Jsonl(store), ACCEPTED) => {
                serde_json::to_value(store.accepted(serde_json::from_value(params)?)?)?
            }
            (Self::ExecutionSqlite(store), ACCEPTED) => {
                serde_json::to_value(store.read_execution(&serde_json::from_value(params)?)?)?
            }
            (Self::ExecutionJsonl(store), ACCEPTED) => {
                serde_json::to_value(store.read_execution(&serde_json::from_value(params)?)?)?
            }
            _ => bail!("unsupported private RecordStore method"),
        })
    }
}
