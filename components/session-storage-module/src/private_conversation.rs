//! One host-selected Conversation writer. The factory owns trusted launch
//! authority and root selection; this leaf owns no discovery or fallback.

use std::{path::Path, sync::Mutex};

use anyhow::{Result, ensure};
use proteus_contracts::{
    contracts::{
        ProcessComponentExportInitialize, ProcessComponentExportManifest, ProcessModuleComposition,
        StorageRevision,
    },
    domain::ExecutionId,
    record_store::conversation as wire,
};
use proteus_module_sdk::{Export, hosts::HostBridge};
use record_store::sqlite_conversation as disk;
use serde_json::Value;

struct BoundConversation {
    launch: wire::Launch,
    writer: Mutex<disk::SqliteConversationWriter>,
}

pub(super) fn load(binding: ProcessComponentExportInitialize) -> Result<Box<dyn Export>> {
    ensure!(
        binding.slot == wire::SLOT
            && binding.module_id == wire::MODULE_ID
            && binding.contract_version == wire::CONTRACT_VERSION
            && binding.composition == ProcessModuleComposition::SelectOne
            && binding.host_features.is_empty(),
        "invalid private Conversation worker binding"
    );
    let launch = serde_json::from_value(binding.module_config)
        .map_err(|_| anyhow::anyhow!("invalid private Conversation launch"))?;
    // The launcher selects the root before this process sees any IPC.
    let root = std::env::current_dir()?;
    Ok(Box::new(BoundConversation::open(&root, launch)?))
}

impl Export for BoundConversation {
    fn manifest(&self) -> ProcessComponentExportManifest {
        ProcessComponentExportManifest {
            slot: wire::SLOT.into(),
            module_id: wire::MODULE_ID.into(),
            contract_version: wire::CONTRACT_VERSION.into(),
            composition: ProcessModuleComposition::SelectOne,
            module_features: Vec::new(),
            config_schema: None,
        }
    }

    fn invoke(&self, method: &str, params: Value, _host: &HostBridge) -> Result<Value> {
        ensure!(
            method == wire::METHOD,
            "unsupported private Conversation method"
        );
        Ok(serde_json::to_value(
            self.exchange(serde_json::from_value(params)?)?,
        )?)
    }
}

impl BoundConversation {
    fn open(trusted_root: &Path, launch: wire::Launch) -> Result<Self> {
        launch.validate()?;
        ensure!(
            launch.mode == wire::LaunchMode::ContinueExisting,
            "private Conversation worker requires ContinueExisting"
        );
        let binding = disk::ConversationBinding {
            scope: launch.binding.scope,
            log_id: launch.binding.log_id.into_uuid(),
            session_id: launch.binding.session_id,
            generation: launch.binding.incarnation,
            base_history_revision: launch.base_history_revision,
            base_seal_sha256: launch.base_seal_sha256.as_str().into(),
        };
        let expected = match &launch.expected_head {
            wire::ExpectedHead::SealedBase {} => None,
            wire::ExpectedHead::Terminal { receipt } => Some(receipt),
        };
        let mut writer = disk::SqliteConversationWriter::open_quiescent(
            trusted_root,
            &binding,
            disk::ExpectedTip {
                boundary: to_disk_boundary(launch.expected_revision()),
                terminal: expected.map(|receipt| disk::TerminalPin {
                    owner: to_disk_owner(receipt.owner),
                    record_sha256: receipt.record_sha256.as_str(),
                }),
            },
        )?;
        if let Some(expected) = expected {
            // The lease is already held. Check the additional typed launch
            // receipt fields against the actual original body, not the
            // caller's description of that body.
            let disk::OwnedTerminalStatus::Committed {
                open,
                receipt,
                body,
            } = writer.owned_terminal_status(to_disk_owner(expected.owner))?
            else {
                anyhow::bail!("selected private Conversation terminal is not committed");
            };
            let body = wire::BoundedBody::from_bytes(body)?;
            ensure!(
                from_disk_boundary(open.previous) == expected.predecessor
                    && terminal_receipt(
                        launch.binding,
                        from_disk_owner(open.owner),
                        receipt,
                        &body,
                    )? == *expected,
                "selected private Conversation terminal differs from launch receipt"
            );
        }
        Ok(Self {
            launch,
            writer: Mutex::new(writer),
        })
    }

    fn exchange(&self, request: wire::Request) -> Result<wire::Response> {
        self.launch.validate_request(&request)?;
        let mut writer = self
            .writer
            .lock()
            .map_err(|_| anyhow::anyhow!("private Conversation writer lock poisoned"))?;
        let binding = self.launch.binding;
        let response = match &request.request {
            wire::Operation::Open {
                owner,
                predecessor,
                body,
            } => match writer.open_attempt(
                to_disk_owner(*owner),
                to_disk_boundary(*predecessor),
                body.as_bytes(),
            )? {
                disk::OpenOutcome::Opened(open) => {
                    ensure!(
                        open.fact_count == 0,
                        "fresh private Conversation open has facts"
                    );
                    wire::Outcome::Opened {
                        owner: from_disk_owner(open.owner),
                        predecessor: from_disk_boundary(open.previous),
                    }
                }
                disk::OpenOutcome::Existing(status) => {
                    let open = match status {
                        disk::AttemptStatus::Unconfirmed(open)
                        | disk::AttemptStatus::Terminal { open, .. } => open,
                    };
                    wire::Outcome::Existing {
                        owner: from_disk_owner(open.owner),
                        predecessor: from_disk_boundary(open.previous),
                    }
                }
            },
            wire::Operation::Fact {
                owner,
                fact_id,
                prior_count,
                body,
            } => {
                let fact = writer.append_attempt_fact(
                    to_disk_owner(*owner),
                    *fact_id,
                    *prior_count,
                    body.as_bytes(),
                )?;
                wire::Outcome::FactStored {
                    owner: from_disk_owner(fact.owner),
                    fact_id: fact.fact_id,
                    fact_count: fact.fact_count,
                    record_sha256: wire::Sha256::new(fact.record_sha256)?,
                }
            }
            wire::Operation::Finish {
                owner,
                predecessor,
                fact_count,
                next_history_revision,
                body,
            } => {
                let receipt = writer.finish_attempt(
                    to_disk_owner(*owner),
                    *fact_count,
                    disk::TurnAppend {
                        operation_id: owner.terminal_operation_id,
                        expected: to_disk_boundary(*predecessor),
                        history_revision: *next_history_revision,
                        body: body.as_bytes(),
                    },
                )?;
                // The transaction committed these very bytes. A native
                // exact-operation ACK from an older row requires byte equality
                // too. No reserialization or full prefix scan on successful
                // write; TerminalStatus instead reads the actual stored body.
                wire::Outcome::Finished {
                    terminal: wire::Terminal {
                        receipt: terminal_receipt(binding, *owner, receipt, body)?,
                        body: body.clone(),
                    },
                }
            }
            wire::Operation::TerminalStatus { owner } => {
                match writer.owned_terminal_status(to_disk_owner(*owner))? {
                    disk::OwnedTerminalStatus::Absent => wire::Outcome::Absent { owner: *owner },
                    disk::OwnedTerminalStatus::Unconfirmed(open) => wire::Outcome::Unconfirmed {
                        owner: from_disk_owner(open.owner),
                        predecessor: from_disk_boundary(open.previous),
                        fact_count: open.fact_count,
                    },
                    disk::OwnedTerminalStatus::Committed {
                        open,
                        receipt,
                        body,
                    } => {
                        let body = wire::BoundedBody::from_bytes(body)?;
                        let receipt =
                            terminal_receipt(binding, from_disk_owner(open.owner), receipt, &body)?;
                        ensure!(
                            receipt.predecessor == from_disk_boundary(open.previous),
                            "private Conversation committed status lost its opening boundary"
                        );
                        wire::Outcome::Committed {
                            terminal: wire::Terminal { receipt, body },
                        }
                    }
                }
            }
        };
        let response = wire::Response { binding, response };
        response.validate_for(&request)?;
        Ok(response)
    }
}

fn terminal_receipt(
    binding: wire::Binding,
    owner: wire::AttemptOwner,
    receipt: disk::TurnReceipt,
    body: &wire::BoundedBody,
) -> Result<wire::TerminalReceipt> {
    ensure!(
        receipt.operation_id == owner.terminal_operation_id
            && receipt.generation == binding.incarnation,
        "foreign private Conversation terminal receipt"
    );
    Ok(wire::TerminalReceipt {
        owner,
        predecessor: from_disk_boundary(receipt.previous),
        current: from_disk_boundary(receipt.current),
        record_sha256: wire::Sha256::new(receipt.record_sha256)?,
        body_sha256: wire::Sha256::of_bytes(body.as_bytes()),
    })
}

fn to_disk_boundary(revision: StorageRevision) -> disk::Boundary {
    disk::Boundary {
        sequence: revision.session_seq,
        history_revision: revision.history_revision,
    }
}

fn from_disk_boundary(boundary: disk::Boundary) -> StorageRevision {
    StorageRevision {
        session_seq: boundary.sequence,
        history_revision: boundary.history_revision,
    }
}

fn to_disk_owner(owner: wire::AttemptOwner) -> disk::AttemptOwner {
    disk::AttemptOwner {
        opened_id: owner.opened_id,
        execution_id: owner.execution_id.into_uuid(),
        terminal_operation_id: owner.terminal_operation_id,
    }
}

fn from_disk_owner(owner: disk::AttemptOwner) -> wire::AttemptOwner {
    wire::AttemptOwner {
        opened_id: owner.opened_id,
        execution_id: ExecutionId::from_uuid(owner.execution_id),
        terminal_operation_id: owner.terminal_operation_id,
    }
}
