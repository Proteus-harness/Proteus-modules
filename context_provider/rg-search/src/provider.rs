use proteus_contracts::{
    contracts::ProcessContextProviderRequest,
    domain::{ContextChunk, SearchQuery},
    process_module::{
        ContextProviderModule, ModuleInvocation, ProcessModuleError, ProcessModuleResult,
    },
};

pub(crate) struct SearchProvider;

impl ContextProviderModule for SearchProvider {
    fn provide_json(&self, input_json: String) -> ProcessModuleResult<String> {
        let request: ProcessContextProviderRequest = serde_json::from_str(&input_json)
            .map_err(|error| ProcessModuleError::new(error.to_string()))?;
        drop(input_json);
        let chunks = self.provide(request)?;
        serde_json::to_string(&chunks).map_err(|error| ProcessModuleError::new(error.to_string()))
    }

    fn provide(
        &self,
        request: ProcessContextProviderRequest,
    ) -> ProcessModuleResult<Vec<ContextChunk>> {
        search(request, || Ok(false))
    }

    fn provide_for_invocation(
        &self,
        request: ProcessContextProviderRequest,
        invocation: &dyn ModuleInvocation,
    ) -> ProcessModuleResult<Vec<ContextChunk>> {
        search(request, || Ok(invocation.is_cancelled()))
    }
}

fn search(
    mut request: ProcessContextProviderRequest,
    cancelled: impl Fn() -> std::io::Result<bool>,
) -> ProcessModuleResult<Vec<ContextChunk>> {
    let query = request.input.metadata.take();
    // Only the typed search query is needed during subprocess capture.
    drop(request);
    let query: SearchQuery = serde_json::from_value(query).map_err(|error| {
        ProcessModuleError::new(format!("invalid search provider query: {error}"))
    })?;
    super::run_rg_cancellable(query, cancelled).map_err(ProcessModuleError::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        contracts::{ExecutionAttribution, ProcessContextProviderInput},
        domain::{AgentTask, new_execution_id},
    };
    use serde_json::{Value, json};

    #[test]
    fn typed_and_json_provider_keep_the_query_validation_boundary() {
        let request = |metadata: Value| ProcessContextProviderRequest {
            input: ProcessContextProviderInput {
                provider_id: "rg_search".into(),
                task: AgentTask::new("not the search term", "fixture".into()),
                metadata,
            },
            attribution: ExecutionAttribution::detached(new_execution_id()),
            skills: Default::default(),
        };
        let valid =
            request(serde_json::to_value(SearchQuery::new("needle", "fixture".into(), 0)).unwrap());
        assert!(SearchProvider.provide(valid.clone()).unwrap().is_empty());
        assert_eq!(
            SearchProvider
                .provide_json(serde_json::to_string(&valid).unwrap())
                .unwrap(),
            "[]"
        );

        let invalid = request(json!({"text": 17}));
        let typed = SearchProvider.provide(invalid.clone()).unwrap_err();
        let json = SearchProvider
            .provide_json(serde_json::to_string(&invalid).unwrap())
            .unwrap_err();
        assert_eq!(typed.message, json.message);
        assert!(typed.message.starts_with("invalid search provider query:"));
    }
}
