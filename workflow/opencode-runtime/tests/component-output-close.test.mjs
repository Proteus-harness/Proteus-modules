import assert from "node:assert/strict";
import { test } from "node:test";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { readFile } from "node:fs/promises";
import { createInterface } from "node:readline";

const component = await readFile(new URL("../../../components/module-runtime-js/component.mjs", import.meta.url), "utf8");
const program = String.raw`
const {runComponent}=await import("data:text/javascript;base64,"+Buffer.from(process.argv[1]).toString("base64"));
function writeStatus(label) { process.stderr.write(label+"\n"); }
await runComponent(binding=>({manifest:{slot:binding.slot,module_id:binding.module_id,contract_version:binding.contract_version,composition:binding.composition,module_features:[]},
 async invoke(method,_args,ctx) {
  if(method==="ping")return {"pong":true};
  if(method==="call") {
    try { return await ctx.hostCall("host.context.build",{fixture:true}); }
    finally{ writeStatus("callback settled"); }
  }
  if(method!=="watch")throw new Error("unexpected fixture action");
  const heartbeat=setInterval(()=>{},5000);
  try {
    writeStatus("watch ready");
    await new Promise((_,reject)=>{
      ctx.signal.throwIfAborted();
      ctx.signal.addEventListener("abort",()=>reject(ctx.signal.reason),{once:true});
    });
  } finally {clearInterval(heartbeat);writeStatus("watch cleaned");}
 }
}));
`;

async function fixture(run) {
    const child = spawn(process.execPath, ["--input-type=module", "-e", program, component], {
        stdio: ["pipe", "pipe", "pipe"],
    });
    const finished = once(child, "close");
    const timeout = setTimeout(() => child.kill(), 5000);
    const lines = createInterface({ input: child.stdout });
    const replies = lines[Symbol.asyncIterator]();
    const watchReady = Promise.withResolvers();
    // Pipe failure is asserted via exit status and captured stderr, not uncaught
    // on the host fixture's own writable end during cleanup.
    child.stdin.on("error", () => {});
    let stderr = "";
    child.stderr.setEncoding("utf8").on("data", chunk => {
        stderr += chunk;
        if (stderr.includes("watch ready\n")) watchReady.resolve();
    });
    const send = value => child.stdin.write(JSON.stringify({ jsonrpc: "2.0", ...value }) + "\n");
    const receive = async () => {
        const { done, value } = await replies.next();
        assert.equal(done, false, stderr);
        return JSON.parse(value);
    };
    const invoke = (n, method) => {
        const id = "h:1:" + n;
        send({ id, method, params: { export: { slot: "workflow", module_id: "fixture" },
            lineage: { root_invocation_id: id, parent_invocation_id: null, depth: 0 }, params: {} } });
    };
    try {
        send({ id: "h:1:0", method: "initialize", params: {
            protocol_version: "proteus.component/v1", component_id: "fixture", exports: [{
                slot: "workflow", module_id: "fixture", contract_version: "v1", composition: "select_one",
                module_config: {}, host_features: [],
            }],
        } });
        assert.equal((await receive()).id, "h:1:0");
        const result = await run({ child, finished, invoke, send, receive, watchReady: watchReady.promise });
        return { result, stderr };
    } finally {
        if (child.exitCode === null && child.signalCode === null) child.kill();
        await finished;
        clearTimeout(timeout);
        lines.close();
    }
}

test("stdout peer shutdown aborts work and callbacks without an uncaught EPIPE", { skip: process.platform === "win32" }, async () => {
    const { result, stderr } = await fixture(async ({ child, finished, invoke, receive, watchReady }) => {
        invoke(1, "watch");
        await Promise.race([watchReady, finished.then(() => assert.fail("worker stopped before watch"))]);
        invoke(2, "call");
        const callback = await receive();
        assert.equal(callback.method, "host.context.build");
        assert.equal(callback.params.invocation_id, "h:1:2");
        child.stdout.destroy();
        // Keep stdin open. An ordinary final reply detects the unwritable peer.
        invoke(3, "ping");
        return await finished;
    });
    // A disconnected reader (EPIPE) is a normal shutdown, not a local I/O error.
    assert.deepEqual(result, [0, null]);
    assert.ok(stderr.includes("watch cleaned"), "running invocation should see the stop signal");
    assert.ok(stderr.includes("callback settled"), "pending callback should be cleaned up");
    assert.ok(!stderr.includes("Unhandled 'error' event"), "stdout loss should not cause an uncaught stream exception");
});

test("ordinary replies and stdin EOF keep their original behavior", async () => {
    const { result, stderr } = await fixture(async ({ child, finished, invoke, send, receive, watchReady }) => {
        invoke(1, "ping");
        assert.deepEqual((await receive()).result, { pong: true });
        invoke(2, "call");
        const callback = await receive();
        send({ id: callback.id, result: { healthy: true } });
        assert.deepEqual((await receive()).result, { healthy: true });
        invoke(3, "watch");
        await Promise.race([watchReady, finished.then(() => assert.fail("worker stopped before watch"))]);
        child.stdin.end();
        const terminal = await receive();
        assert.equal(terminal.id, "h:1:3");
        assert.deepEqual(terminal.error, { code: -32800, message: "Component stdin closed" });
        return await finished;
    });
    assert.deepEqual(result, [0, null]);
    assert.match(stderr, /watch cleaned/);
});
