import { createServer } from 'node:http';
import { Effect } from '../../../workflow/opencode-runtime/node_modules/effect/dist/index.js';
import { LayerNode } from '../../../workflow/opencode-runtime/node_modules/@opencode/util/dist/effect/layer-node.js';
import * as ModelsDev from '../../../workflow/opencode-runtime/node_modules/@opencode/core/dist/models-dev.js';

export function bundledSnapshots(options) {
    return Effect.runPromise(Effect.scoped(Effect.gen(function* () {
        return yield* (yield* ModelsDev.Service).get();
    }).pipe(Effect.provide(LayerNode.compile(ModelsDev.configured({ fetch: false }), options)))));
}

export async function startLoopback(t, respond) {
    const host = '127.0.0.1';
    const server = createServer(respond);
    await new Promise(resolve => server.listen(0, host, resolve));
    t.after(() => new Promise(resolve => { server.closeAllConnections(); server.close(resolve); }));
    return `http://${host}:${server.address().port}`;
}
