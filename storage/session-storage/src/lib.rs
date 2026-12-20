//! Подтверждённое хранение сессий: JSONL и самостоятельный SQLite journal.
//! Реализация не зависит от proteus-core и не исполняет модель или tools.
pub mod archive;
pub mod backend;
pub mod blob_codec;
mod codec;
mod diagnostics;
mod display;
mod fold;
mod identity;
mod io;
mod lease {
    pub(crate) use record_store::SlotWriterLease as SessionWriteOwnership;
}
mod metadata;
mod path_identity;
mod service;
mod snapshot;
mod workspace_dir;

pub use backend::BackendKind;
pub use service::StorageService;

#[cfg(all(unix, feature = "private-conversation"))]
pub use service::conversation_migration::rollback_conversation;
#[cfg(all(unix, feature = "private-conversation"))]
pub use service::{activate_conversation, conversation_migration};

#[cfg(test)]
mod tests;

#[cfg(all(unix, feature = "private-conversation"))]
pub use service::{RepackReport, export_repacked};
