//! Reference provider implementations linked exclusively into component workers.
pub(crate) use proteus_contracts::{contracts, domain, model_standard};

pub mod adapters;
pub mod fake;
mod module;

pub use module::register_model;

fn response_once(response: model_standard::CanonicalModelResponse) -> contracts::ModelEventStream {
    Box::pin(futures_util::stream::once(async move {
        Ok(model_standard::ModelStreamEvent::Response { response })
    }))
}

#[cfg(test)]
mod test_storage;
