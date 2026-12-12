//! Only narrow the parallelism of a batch which the host already admitted.
use anyhow::{Result, ensure};
use proteus_module_sdk::{
    Export,
    contracts::contracts::{
        ProcessComponentExportInitialize, ProcessComponentExportManifest,
        agent_coordination::{
            CONTRACT_VERSION, SCHEDULE_TASKS_METHOD, SLOT, ScheduleTasks, TaskBatchSchedule,
        },
    },
    hosts::HostBridge,
};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    max_parallel_batch: u16,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_parallel_batch: 4,
        }
    }
}

impl Settings {
    fn parse(value: Value) -> Result<Self> {
        let settings: Self = if value.is_null() {
            Self::default()
        } else {
            serde_json::from_value(value)?
        };
        ensure!(
            (1..=64).contains(&settings.max_parallel_batch),
            "max_parallel_batch must be in 1..=64"
        );
        Ok(settings)
    }

    fn schedule(&self, request: ScheduleTasks) -> TaskBatchSchedule {
        if u16::from(request.count) <= self.max_parallel_batch {
            TaskBatchSchedule::Parallel
        } else {
            TaskBatchSchedule::Serial
        }
    }
}

struct Coordinator {
    manifest: ProcessComponentExportManifest,
    settings: Settings,
}

pub fn load(binding: ProcessComponentExportInitialize) -> Result<Box<dyn Export>> {
    ensure!(
        binding.slot == SLOT
            && binding.contract_version == CONTRACT_VERSION
            && binding.module_id == "small_batches"
            && binding.host_features.is_empty(),
        "expected the callback-free small_batches coordinator"
    );
    Ok(Box::new(Coordinator {
        settings: Settings::parse(binding.module_config)?,
        manifest: ProcessComponentExportManifest {
            slot: binding.slot,
            module_id: binding.module_id,
            contract_version: binding.contract_version,
            composition: binding.composition,
            module_features: Vec::new(),
            config_schema: None,
        },
    }))
}

impl Export for Coordinator {
    fn manifest(&self) -> ProcessComponentExportManifest {
        self.manifest.clone()
    }

    fn invoke(&self, method: &str, params: Value, _: &HostBridge) -> Result<Value> {
        ensure!(method == SCHEDULE_TASKS_METHOD, "expected schedule_tasks");
        let request: ScheduleTasks = serde_json::from_value(params)?;
        Ok(serde_json::to_value(self.settings.schedule(request))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_threshold_never_splits_a_large_batch_or_promotes_ineligible_work() {
        let request = |count: u16| serde_json::from_value(json!({"count":count})).unwrap();
        for n in [1, 2, 4, 64] {
            let settings = Settings::parse(json!({"max_parallel_batch": n})).unwrap();
            for count in 2..=64 {
                assert_eq!(
                    settings.schedule(request(count)) == TaskBatchSchedule::Parallel,
                    count <= n
                );
            }
        }
        for value in [Value::Null, json!({})] {
            let settings = Settings::parse(value).unwrap();
            assert_eq!(settings.schedule(request(4)), TaskBatchSchedule::Parallel);
            assert_eq!(settings.schedule(request(5)), TaskBatchSchedule::Serial);
        }
    }

    #[test]
    fn invalid_or_unrecognized_settings_fail_during_binding() {
        for invalid in [
            json!({"max_parallel_batch":0}),
            json!({"max_parallel_batch":65}),
            json!({"max_parallel_batch":1.5}),
            json!({"max_parallel_batch":"3"}),
            json!({"unknown":true}),
        ] {
            assert!(Settings::parse(invalid).is_err());
        }
    }
}
