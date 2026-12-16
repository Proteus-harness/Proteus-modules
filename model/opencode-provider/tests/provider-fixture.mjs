import { createServer } from 'node:http';
import { Effect, Layer } from '../../../workflow/opencode-runtime/node_modules/effect/dist/index.js';
import { LayerNode } from '../../../workflow/opencode-runtime/node_modules/@opencode/util/dist/effect/layer-node.js';
import * as ModelsDev from '../../../workflow/opencode-runtime/node_modules/@opencode/core/dist/models-dev.js';

import * as KV from '../../../workflow/opencode-runtime/node_modules/@opencode/core/dist/kv.js';
import * as Bus from '../../../workflow/opencode-runtime/node_modules/@opencode/core/dist/bus.js';

export function bundledSnapshots() {
    // Only the pinned SDK's bundled snapshot: no test account database or refresh.
    const replacements = [
        KV.node.replace(Layer.succeed(KV.Service, KV.Service.of({ get: () => Effect.undefined }))),
        Bus.node.replace(Layer.succeed(Bus.Service, Bus.Service.of({}))),
    ];
    return Effect.runPromise(Effect.scoped(Effect.gen(function* () {
        return yield* (yield* ModelsDev.Service).get();
    }).pipe(Effect.provide(LayerNode.compile(ModelsDev.configured({ fetch: false }), { replacements })))));
}

export async function startLoopback(t, respond) {
    const host = '127.0.0.1';
    const server = createServer(respond);
    await new Promise(resolve => server.listen(0, host, resolve));
    t.after(() => new Promise(resolve => { server.closeAllConnections(); server.close(resolve); }));
    return `http://${host}:${server.address().port}`;
}
