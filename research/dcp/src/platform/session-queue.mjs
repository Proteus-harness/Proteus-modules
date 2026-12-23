// One running DCP transaction per session. Stop removes queued jobs without
// holding their conversation snapshots until the current transaction finishes.
export function sessionQueue() {
  const sessions = new Map();

  async function drain(session, jobs) {
    for (const job of jobs) {
      jobs.delete(job);
      job.signal.removeEventListener("abort", job.cancel);
      try {
        job.signal.throwIfAborted();
        job.resolve(await job.operation());
      } catch (error) {
        job.reject(error);
      }
    }
    sessions.delete(session);
  }

  return (session, signal, operation) => new Promise((resolve, reject) => {
    signal.throwIfAborted();
    let jobs = sessions.get(session);
    if (!jobs) {
      jobs = new Set();
      sessions.set(session, jobs);
      const live = jobs;
      queueMicrotask(() => { void drain(session, live); });
    }
    const job = { signal, operation, resolve, reject, cancel: () => {
      jobs.delete(job);
      reject(signal.reason);
    } };
    jobs.add(job);
    signal.addEventListener("abort", job.cancel, { once: true });
  });
}
