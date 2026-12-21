import { performance } from "node:perf_hooks";
import { Effect, Layer } from '../../workflow/opencode-runtime/node_modules/effect/dist/index.js';
import { LayerNode } from '../../workflow/opencode-runtime/node_modules/@opencode/util/dist/effect/layer-node.js';
import { FSUtil } from '../../workflow/opencode-runtime/node_modules/@opencode/util/dist/fs-util.js';
import * as ModelsDev from '../../workflow/opencode-runtime/node_modules/@opencode/core/dist/models-dev.js';
import * as KV from '../../workflow/opencode-runtime/node_modules/@opencode/core/dist/kv.js';
import * as Bus from '../../workflow/opencode-runtime/node_modules/@opencode/core/dist/bus.js';
import { deferredImport } from './deferred-import.mjs';
import { mergeOverlay } from '../../workflow/opencode-runtime/node_modules/@opencode/core/dist/provider.js';
import { hasPackageCatalogSeed, readPackageCatalogSeed } from './catalog-seed.mjs';
import { metadataReads } from '../../components/model-runtime-js/metadata-read.mjs';
import { chatDescriptor } from '../../components/model-runtime-js/descriptor.mjs';
import { catalogEntry } from './catalog-presentation.mjs';

const nativeResolveModel = deferredImport(
    () => import('../../workflow/opencode-runtime/node_modules/@opencode/core/dist/model-resolver.js'),
    ({ resolveModel }) => {
        if (typeof resolveModel !== 'function') throw new Error('Invalid OpenCode model resolver');
        return resolveModel;
    });

const CACHE_MS = 300_000;
// Exact @opencode/core 2.0.22 key for the default public source.
const NATIVE_CATALOG_KEY = 'models-dev:catalog';
// ModelsDev's native KV and event bus both acquire the complete session database.
// A metadata lookup owns only transient catalog state and has no external subscribers.
function catalogStateReplacements(onNativeCatalogWrite) {
    const kv = Layer.sync(KV.Service, () => {
        const values = new Map();
        return KV.Service.of({
            get: key => Effect.sync(() => values.get(key)),
            set: (key, value) => Effect.sync(() => {
                values.set(key, value);
                if (onNativeCatalogWrite && key === NATIVE_CATALOG_KEY) onNativeCatalogWrite();
            }),
            remove: key => Effect.sync(() => { values.delete(key); }),
            // ModelsDev only reads, writes and removes its cache key. Reject any
            // new dependency on database-style enumeration when the SDK changes.
            scan: () => Effect.die(new Error('Unexpected KV scan in OpenCode catalog scope')),
        });
    });
    const bus = Layer.succeed(Bus.Service, Bus.Service.of({
        publish: definition => definition === ModelsDev.Event.Refreshed ? Effect.void :
            Effect.die(new Error('Unexpected event in OpenCode catalog scope')),
    }));
    return [KV.node.replace(kv), Bus.node.replace(bus)];
}
// A single provider snapshot is retained, within a logical metadata budget.
// Oversized catalogs still work but are not retained; this is not a heap/RSS estimate.
function cacheable(value) {
    let bytes = 0, nodes = 0;
    const seen = new WeakSet();
    function visit(item, depth) {
        if (++nodes > 65_536 || depth > 64) return false;
        bytes += typeof item === 'string' ? Buffer.byteLength(item) : 8;
        if (bytes > 4 * 1024 * 1024) return false;
        if (item === null || typeof item !== 'object' || seen.has(item)) return true;
        seen.add(item);
        for (const key in item) if (Object.hasOwn(item, key)) {
            bytes += Buffer.byteLength(key);
            if (!visit(item[key], depth + 1)) return false;
        }
        return true;
    }
    return visit(value, 0);
}
// This export implements canonical chat; the full native metadata remains available
// to its owner, while image/audio generators and zero-token decision rows cannot run here.
const supportsChat = model => model.capabilities.input.includes('text') &&
    model.capabilities.output.includes('text') && model.limit.context > 0 && model.limit.output > 0;
function descriptor(model) {
    return chatDescriptor('opencode', {
        tools: model.capabilities.tools,
        parallel: model.capabilities.tools,
        reasoning: model.variants.length > 0 || !!model.compatibility?.reasoningField,
        image: model.capabilities.input.includes('image'),
        inputLimit: model.limit.input ?? model.limit.context,
        outputLimit: model.limit.output,
    });
}

function snapshotReader(providerID, load, now, cacheMs, packaged = false, retainedSeed) {
    let cache, pending;
    async function snapshot(signal) {
        signal?.throwIfAborted();
        if (cache) {
            if (packaged) return cache.value;
            const age = now() - cache.at;
            if (age >= 0 && age < cacheMs) return cache.value;
            // A missed live TTL retires this generation before loading another.
            // A stalled refresh must not retain it or let a clock rollback revive it.
            cache = undefined;
        }
        const join = pending ??= metadataReads('Catalog lookup canceled', 'Catalog readers canceled');
        const reader = join(providerID, signal, (controller, current) => {
            // A later or in-flight seed normalization cannot change this live flight.
            const resident = retainedSeed?.();
            return Promise.resolve().then(() =>
                resident ? load(controller.signal, resident) : load(controller.signal),
            ).then(snapshots => {
                // Some loaders settle after their last reader has canceled.
                controller.signal.throwIfAborted();
                const value = snapshots.find(item => item.info.id === providerID);
                if (!value) throw new Error('OpenCode provider is absent from the model catalog: ' + providerID);
                // Only the immutable package keeps its validated index. Live snapshots
                // may change and must still be read in the order supplied by the SDK.
                const ids = packaged ? new Map() : new Set();
                for (const model of value.models) {
                    if (!model.id?.trim() || ids.has(model.id)) throw new Error('Invalid OpenCode model catalog identity');
                    if (packaged) ids.set(model.id, model);
                    else ids.add(model.id);
                }
                const result = packaged ? { source: value, byId: ids } : { source: value, lastModelIndex: undefined };
                if (current()) {
                    const fits = cacheable(value);
                    if (packaged && !fits) throw new Error('OpenCode packaged model catalog exceeds the retention budget');
                    cache = fits ? { at: now(), value: result } : undefined;
                }
                return result;
            });
        });
        try {
            return await reader.wait();
        } finally {
            reader.release();
        }
    }
    if (packaged) snapshot.retained = () => cache?.value.source;
    return snapshot;
}

// Private path token: only the in-memory scoped FSUtil below can open it.
const seedFile = 'proteus:opencode:packaged-model-catalog';

// Catalog freshness uses monotonic elapsed time rather than the wall clock.
export function createNativeRuntime(config, { loadSnapshots, now = () => performance.now(), cacheMs = CACHE_MS } = {}) {
    const providerID = config.provider;
    // A covered exact model always resolves from this package, regardless of
    // previous RPC order, which Worker is alive, or a later remote catalog miss.
    const seed = !loadSnapshots && hasPackageCatalogSeed(config) ?
        snapshotReader(providerID, loadSeed, now, Infinity, true) : null;
    const retainedSeed = config.models_file === undefined && config.models_url === undefined ? seed?.retained : undefined;
    const snapshot = snapshotReader(providerID, loadSnapshots ?? loadNative, now, cacheMs, false, retainedSeed);

    async function loadSeed(signal) {
        const catalog = await readPackageCatalogSeed(providerID, signal);
        const seedFS = FSUtil.node.replace(Layer.succeed(FSUtil.Service, FSUtil.Service.of({
            readJson(path) {
                return path === seedFile ? Effect.succeed(catalog) : Effect.die(new Error('Unexpected catalog seed path'));
            },
        })));
        return loadNative(signal, undefined, { seedFS });
    }
    function loadNative(signal, resident, packaged) {
        const source = ModelsDev.configured(packaged ? { file: seedFile, fetch: false, snapshot: false } : {
            fetch: false, ...(config.models_file ? { file: config.models_file } : {}),
            ...(config.models_url ? { url: config.models_url, snapshot: false } : {}),
            ...(resident ? { snapshot: false } : {}),
        });
        let nativeCatalogWritten = false;
        const replacements = catalogStateReplacements(resident ? () => { nativeCatalogWritten = true; } : undefined);
        if (packaged) replacements.push(packaged.seedFS);
        return Effect.runPromise(Effect.scoped(Effect.gen(function* () {
            const service = yield* ModelsDev.Service;
            // Only live, non-file discovery owns a refresh, within this scope.
            if (!packaged && !config.models_file) yield* service.refresh(false);
            const snapshots = yield* service.get();
            if (!resident || nativeCatalogWritten || snapshots.length) return snapshots;
            signal.throwIfAborted();
            // No live write: reuse the normalized package instead of the SDK's all-provider cache.
            return [resident];
        }).pipe(Effect.provide(LayerNode.compile(source, { replacements })))), { signal });
    }
    const eligible = model => model.providerID === providerID && supportsChat(model);
    function packagedModel(bundle, id) {
        const model = bundle?.byId.get(id);
        return model && eligible(model) ? model : undefined;
    }
    async function lookup(id, signal, project) {
        const bundle = seed && id !== undefined ? await seed(signal) : undefined;
        let snap = bundle?.source;
        let model = packagedModel(bundle, id);
        // Environment lookup only needs the provider generation, even on a live model miss.
        if (!project) return model ? snap : (await snapshot(signal)).source;
        if (!model) {
            const live = await snapshot(signal);
            snap = live.source;
            // Describe and sampling usually ask for the same model. Keep
            // only its array position, owned by this exact live generation.
            let index = live.lastModelIndex;
            model = index === undefined ? undefined : snap.models[index];
            if (!model || model.id !== id) {
                index = snap.models.findIndex(row => row.id === id);
                model = index < 0 ? undefined : snap.models[index];
            }
            if (!model || model.providerID !== providerID) throw new Error('OpenCode model unavailable: ' + id);
            if (!supportsChat(model)) throw new Error('OpenCode model does not support canonical chat: ' + id);
            live.lastModelIndex = index;
        }
        return project(model, snap.info);
    }
    function effectiveInfo(model, provider) {
        return { ...model, package: model.package ?? provider.package,
            settings: mergeOverlay(provider.settings, model.settings) };
    }
    return {
        async catalog(signal) {
            const { source: live } = await snapshot(signal);
            const models = live.models.filter(eligible);
            const bundle = seed && models.length ? await seed(signal) : undefined;
            const local = bundle?.source === live ? undefined : bundle;
            // Live owns discovery and display; choose the effort source before projection.
            for (let index = 0; index < models.length; index++) {
                const model = models[index];
                models[index] = catalogEntry(model, local && packagedModel(local, model.id));
            }
            return { models };
        },
        describe(id, signal) { return lookup(id, signal, descriptor); },
        async environment(signal, id) { return (await lookup(id, signal)).environment; },
        async resolve(id, effort, credential, signal) {
            const modelInfo = await lookup(id, signal, effectiveInfo);
            if (effort != null && !modelInfo.variants.some(variant => variant.id === effort))
                throw new Error('Unsupported OpenCode reasoning effort: ' + effort);
            signal?.throwIfAborted();
            const resolveModel = nativeResolveModel.value ?? await nativeResolveModel.load();
            signal?.throwIfAborted();
            const model = await Effect.runPromise(resolveModel(modelInfo, effort ?? undefined, credential), { signal });
            return { model, modelInfo };
        },
    };
}
