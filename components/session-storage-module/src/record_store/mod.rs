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

// Only the launch mode selects the decoder and backend; never infer them
// from an incoming config or an existing slot.
pub(super) fn load(
    expected: RecordStoreFormat,
) -> impl Fn(ProcessComponentExportInitialize) -> Result<Box<dyn Export>> {
    use RecordStoreFormat::*;
    move |binding| {
        ensure!(
            binding.slot == SLOT
                && binding.module_id == expected.module_id()
                && binding.contract_version == CONTRACT_VERSION
                && binding.composition == ProcessModuleComposition::SelectOne
                && binding.host_features.is_empty(),
            "invalid private RecordStore binding"
        );
        let store = match expected {
            SqliteAggregateV1 | JsonlAggregateV1 => {
                let init = serde_json::from_value(binding.module_config)?;
                let root = std::env::current_dir()?;
                if expected == SqliteAggregateV1 {
                    Store::Sqlite(RecordStore::bind(&root, init)?)
                } else {
                    Store::Jsonl(JsonlRecordStore::bind(&root, init)?)
                }
            }
            SqliteExecutionLogV1 | JsonlExecutionLogV1 => {
                let init: ExecutionLogInit = serde_json::from_value(binding.module_config)?;
                ensure!(
                    init.format == expected,
                    "unexpected private execution log format"
                );
                let root = std::env::current_dir()?;
                if expected == SqliteExecutionLogV1 {
                    Store::ExecutionSqlite(RecordStore::bind_execution(&root, init)?)
                } else {
                    Store::ExecutionJsonl(JsonlRecordStore::bind_execution(&root, init)?)
                }
            }
        };
        Ok(Box::new(store))
    }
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

    fn invoke(&self, method: &str, input: Value, _host: &HostBridge) -> Result<Value> {
        fn call<I: serde::de::DeserializeOwned, O: serde::Serialize>(
            input: Value,
            op: impl FnOnce(I) -> Result<O>,
        ) -> Result<Value> {
            let request = serde_json::from_value(input)?;
            let reply = op(request)?;
            Ok(serde_json::to_value(reply)?)
        }

        match (self, method) {
            (Self::Sqlite(db), APPEND_ACCEPTED) => call(input, |r| db.append_accepted(r)),
            (Self::Jsonl(db), APPEND_ACCEPTED) => call(input, |r| db.append_accepted(r)),
            (Self::ExecutionSqlite(db), APPEND_ACCEPTED) => call(input, |r| db.append_execution(r)),
            (Self::ExecutionJsonl(db), APPEND_ACCEPTED) => call(input, |r| db.append_execution(r)),
            (Self::Sqlite(db), ACCEPTED) => call(input, |r| db.accepted(r)),
            (Self::Jsonl(db), ACCEPTED) => call(input, |r| db.accepted(r)),
            (Self::ExecutionSqlite(db), ACCEPTED) => call(input, |r| db.read_execution(&r)),
            (Self::ExecutionJsonl(db), ACCEPTED) => call(input, |r| db.read_execution(&r)),
            _ => bail!("unsupported private RecordStore method"),
        }
    }
}
