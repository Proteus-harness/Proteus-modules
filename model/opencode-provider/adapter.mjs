import { randomUUID } from 'node:crypto';
import { deferredImport } from './deferred-import.mjs';
import { Effect, Stream } from '../../workflow/opencode-runtime/node_modules/effect/dist/index.js';
import { LLMClient } from '../../workflow/opencode-runtime/node_modules/@opencode/ai/dist/route/client.js';
import { RequestExecutor } from '../../workflow/opencode-runtime/node_modules/@opencode/ai/dist/route/executor.js';
import { createNativeRuntime } from './runtime.mjs';
import { createCredentialReader } from './credentials.mjs';
import { configSchema, validConfig } from './config-schema.mjs';
import { modelManifest } from '../../components/model-runtime-js/descriptor.mjs';
import { createGoQuotaReader } from '../../components/model-runtime-js/opencode-go-quota.mjs';
import { modelEventDelivery } from '../../components/model-runtime-js/event-delivery.mjs';

const streamParts = deferredImport(
    () => Promise.all([import('./messages.mjs'), import('./response.mjs')]),
    parts => {
        if (typeof parts[0].toNativeRequest !== 'function' || typeof parts[1].NativeResponseCollector !== 'function')
            throw new Error('Invalid OpenCode stream projections');
        return parts;
    });

export function modelFailure(error, { signal, started = false } = {}) {
    const reason = error?.reason ?? error;
    let kind = 'other';
    if (signal?.aborted || error?.name === 'AbortError') kind = 'interrupted';
    else if (reason?.classification === 'context-overflow' || reason?.classification === 'payload-too-large') kind = 'context_window_exceeded';
    else if (reason?._tag === 'RateLimit' || reason?._tag === 'ProviderInternal')
        kind = { retryable: { retry_delay_ms: Number.isSafeInteger(reason.retryAfterMs) && reason.retryAfterMs >= 0 ? reason.retryAfterMs : null } };
    else if (reason?._tag === 'Transport' || reason?._tag === 'Timeout' || error?.code === 'OPENCODE_PREMATURE_EOF' ||
        (reason?._tag === 'InvalidProviderOutput' && reason.classification === 'incomplete-stream'))
        kind = started ? 'stream_disconnected' : { retryable: { retry_delay_ms: null } };
    // Never expose native error objects: diagnostics can contain credentials or request bodies.
    let message = error?.code === 'OPENCODE_MISSING_SESSION' ?
        'OpenCode Go requires client_metadata.session_id for stable session routing' :
        reason?._tag === 'Authentication' ? 'OpenCode provider authentication failed' :
        reason?._tag === 'InvalidRequest' ? 'OpenCode provider rejected the model request' :
        kind === 'context_window_exceeded' ? 'OpenCode model context limit exceeded' :
        kind === 'interrupted' ? 'OpenCode model request interrupted' :
        kind === 'stream_disconnected' ? 'OpenCode model stream disconnected before completion' :
        typeof kind === 'object' ? 'OpenCode provider request can be retried' : 'OpenCode model request failed';
    // Only schema-owned categories and numeric status are public. Native
    // messages, bodies, URLs and response headers may contain request secrets.
    const tags = ['Authentication', 'InvalidRequest', 'QuotaExceeded', 'RateLimit',
        'ProviderInternal', 'Transport', 'Timeout', 'InvalidProviderOutput',
        'UnsupportedOperation', 'ProviderConfiguration', 'NoRoute'];
    const details = [];
    if (tags.includes(reason?._tag)) details.push(reason._tag);
    const status = reason?.http?.status;
    if (Number.isInteger(status) && status >= 100 && status <= 599) details.push('HTTP ' + status);
    if (details.length) message += ' (' + details.join('; ') + ')';
    return { kind, message, completed_messages: [] };
}

export function modelExport(binding, dependencies = {}) {
    const config = binding.module_config;
    if (binding.slot !== 'model' || typeof binding.module_id !== 'string' || !binding.module_id.trim() ||
        binding.module_id !== binding.module_id.trim() || binding.module_id === '*' || /[\x00-\x1f\x7f]/.test(binding.module_id) || binding.contract_version !== 'v1' ||
        !validConfig(config))
        throw new Error('Invalid OpenCode model configuration');
    const runtime = dependencies.runtime ?? createNativeRuntime(config);
    const quota = config.provider === 'opencode-go' ? (dependencies.quota ?? createGoQuotaReader()) : null;
    async function credential(signal, modelID) {
        return (dependencies.credential ?? createCredentialReader({ providerID: config.provider,
            databasePath: config.database_path, apiKey: config.api_key,
            envNames: config.api_key === undefined ? await runtime.environment(signal, modelID) : [] }))(signal);
    }
    async function quotaCredential(signal) {
        // Keep explicit sources and injected adapters on the existing path.
        if (config.api_key !== undefined || config.models_file !== undefined || config.models_url !== undefined ||
            dependencies.runtime != null || dependencies.credential != null)
            return credential(signal);
        return createCredentialReader({
            providerID: config.provider, databasePath: config.database_path,
            resolveEnvNames: signal => runtime.environment(signal),
        })(signal);
    }
    const streamOverride = dependencies.stream;
    const stream = streamOverride ?? (async (request, signal, accept) => {
        await Effect.runPromise(Stream.runForEach(LLMClient.stream(request), event => Effect.promise(() => accept(event))).pipe(
            Effect.provide(LLMClient.layer), Effect.provide(RequestExecutor.fetchLayer)), { signal });
    });
    return {
        manifest: modelManifest(binding.module_id,
            ['model.catalog.v1', ...(quota ? ['model.quota.v1'] : [])], configSchema(binding)),
        async invoke(method, params, { signal, hostCall }) {
            if (method === 'catalog') return runtime.catalog(signal);
            if (method === 'quota') {
                if (!quota) throw new Error('OpenCode quota is unsupported for this provider');
                return quota(async () => (await quotaCredential(signal)).key, signal);
            }
            if (method === 'describe') return runtime.describe(params.model.model, signal);
            if (method !== 'stream') throw new Error('Unsupported OpenCode model operation');
            const delivery = modelEventDelivery(hostCall);
            let collector;
            try {
                const r = params.request;
                if (r.operation !== undefined && r.operation !== 'Complete')
                    throw new Error('OpenCode provider bridge does not support native model compaction');
                signal?.throwIfAborted();
                const [{ toNativeRequest }, { NativeResponseCollector }] = streamParts.value ?? await streamParts.load();
                signal?.throwIfAborted();
                collector = new NativeResponseCollector(randomUUID());
                const resolved = await runtime.resolve(r.model.model, r.reasoning.effort, await credential(signal, r.model.model), signal);
                const request = await toNativeRequest(r, resolved.model, { signal, modelInfo: resolved.modelInfo });
                await stream(request, signal, async event => {
                    // A native callback can already be queued when Stop arrives.
                    signal?.throwIfAborted();
                    if (streamOverride == null && !params.stream) collector.acceptFinal(event);
                    else {
                        const events = collector.accept(event, params.stream);
                        if (params.stream) for (const frame of events) {
                            // One native finish can yield several host frames.
                            // Recheck between acknowledgements, not just between events.
                            signal?.throwIfAborted();
                            await delivery.emit(frame);
                        }
                    }
                });
                signal?.throwIfAborted();
                return { event_count: delivery.count, terminal: { kind: 'response', response: collector.finish() } };
            } catch (error) {
                // The transport may retain its event callback after rejecting.
                // Retire partial output without keeping the native error or
                // discarding completed messages used by failure recovery.
                collector?.closeIncomplete();
                const started = collector?.started ?? false;
                const failure = modelFailure(error, { signal, started });
                if (collector) failure.completed_messages = collector.completedMessages;
                return { event_count: delivery.count, terminal: { kind: started ? 'stream_error' : 'request_error',
                    failure } };
            }
        },
    };
}
