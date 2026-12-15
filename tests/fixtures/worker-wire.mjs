import { createInterface } from "node:readline";

// Only test wire mechanics; each suite owns spawn, shutdown and protocol assertions.
export function workerWire(child, onUnexpected) {
    const pending = new Map();
    const lines = createInterface({ input: child.stdout });
    lines.on("line", line => {
        try {
            const frame = JSON.parse(line);
            const resolve = pending.get(frame.id);
            if (!resolve) return onUnexpected?.(frame);
            pending.delete(frame.id);
            resolve(frame);
        } catch (error) {
            if (!onUnexpected) throw error;
            onUnexpected(error);
        }
    });

    const write = frame => child.stdin.write(`${JSON.stringify(frame)}\n`);
    return { write, register: (id, resolve) => pending.set(id, resolve), closeReader: () => lines.close() };
}
