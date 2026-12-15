// The SDK gets a fresh identity, not the host's entire model selection.
export const nativeModelRef = ref => ({ providerID: ref.provider, id: ref.model });

// Only for the native step and retry policy, never for the provider's cache key.
export const stepSessionId = runtime => runtime.conversation?.session_id ?? runtime.execution_id;
