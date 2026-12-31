import assert from "node:assert/strict";
import test from "node:test";
import {
  createPresenceController,
  PresenceExpiredError,
  PresencePermanentError,
  PresenceSupersededError,
  PresenceTransientError,
  type PresenceClock,
  type PresenceSnapshot,
  type PresenceTransport,
} from "./presence.ts";

class FakeClock implements PresenceClock {
  time = 0;
  next = 0;
  jobs = new Map<number, { at: number; callback: () => void }>();
  setTimeout(callback: () => void, delayMs: number) {
    const id = ++this.next;
    this.jobs.set(id, { at: this.time + delayMs, callback });
    return id;
  }
  clearTimeout(handle: unknown) { this.jobs.delete(handle as number); }
  tick(ms: number) {
    const until = this.time + ms;
    while (true) {
      const due = [...this.jobs].find(([, job]) => job.at <= until);
      if (!due) break;
      this.jobs.delete(due[0]);
      this.time = due[1].at;
      due[1].callback();
    }
    this.time = until;
  }
}

const session = (activity: string, sessionId = "s1"): PresenceSnapshot => ({
  sessionId,
  sessionFile: `/sessions/${sessionId}.json`,
  activity,
});
const flush = async () => { for (let i = 0; i < 30; i += 1) await Promise.resolve(); };

function harness(overrides: Partial<PresenceTransport> = {}) {
  const clock = new FakeClock();
  const calls: string[] = [];
  const transport: PresenceTransport = {
    publish: async (value, request) => { calls.push(`publish:${value.activity}:${request.activationId}`); return "lease"; },
    update: async (_handle, _activationId, sequence, value) => { calls.push(`update:${sequence}:${value.activity}`); },
    renew: async (_handle, _activationId, sequence, value) => { calls.push(`renew:${sequence}:${value.activity}`); },
    stop: async (handle) => { calls.push(`stop:${String(handle)}`); },
    ...overrides,
  };
  const controller = createPresenceController({
    transport,
    clock,
    operationTimeoutMs: 5,
    createActivationId: () => "activation-1",
    createAttemptId: () => "attempt-1",
  });
  return { clock, calls, controller };
}

test("publishes promptly and renews with the latest full activity snapshot", async () => {
  const { clock, calls, controller } = harness();
  controller.activate(session("idle"));
  await flush();
  controller.report(session("working"));
  await flush();
  clock.tick(30_000);
  await flush();
  assert.deepEqual(calls, ["publish:idle:activation-1", "update:1:working", "renew:2:working"]);
  await controller.shutdown();
  assert.equal(calls.at(-1), "stop:lease");
});

test("retries a failed acquire idempotently with the latest snapshot", async () => {
  let fail = true;
  const { clock, calls, controller } = harness({
    publish: async (value, request) => {
      calls.push(`publish:${value.activity}:${request.activationId}:${request.attemptId}`);
      if (fail) throw new Error("response lost");
      return "lease";
    },
  });
  controller.activate(session("idle"));
  await flush();
  controller.report(session("working"));
  await flush();
  assert.deepEqual(calls, ["publish:idle:activation-1:attempt-1"]);
  fail = false;
  clock.tick(30_000);
  await flush();
  assert.deepEqual(calls.slice(-2), [
    "publish:idle:activation-1:attempt-1",
    "update:1:working",
  ]);
  await controller.shutdown();
});

test("aborts stale acquisition and never stops the replacement activation", async () => {
  let finish: (() => void) | undefined;
  let oldSignal: AbortSignal | undefined;
  const { clock, calls, controller } = harness({
    publish: async (value, request) => {
      calls.push(`publish:${value.sessionId}`);
      if (value.sessionId === "s1") {
        oldSignal = request.signal;
        await new Promise<void>((resolve) => { finish = resolve; });
        return "old-lease";
      }
      return "new-lease";
    },
  });
  controller.activate(session("idle"));
  await flush();
  await controller.switchTo(session("working", "s2"));
  assert.equal(oldSignal?.aborted, true);
  finish?.();
  await flush();
  assert.equal(calls.includes("publish:s2"), true);
  await controller.shutdown();
  assert.equal(calls.at(-1), "stop:new-lease");
  clock.tick(60_000);
  await flush();
  assert.equal(calls.filter((call) => call.startsWith("stop:")).length, 1);
});

test("stops after a definitive superseded outcome instead of reacquiring", async () => {
  const { clock, calls, controller } = harness({
    publish: async (value, request) => {
      calls.push(`publish:${value.activity}:${request.activationId}:${request.attemptId}`);
      throw new PresenceSupersededError();
    },
  });
  controller.activate(session("idle"));
  await flush();
  clock.tick(120_000);
  await flush();
  assert.deepEqual(calls, ["publish:idle:activation-1:attempt-1"]);
  controller.report(session("working"));
  await flush();
  assert.deepEqual(calls, ["publish:idle:activation-1:attempt-1"]);
});

test("report racing with a superseded PUT cannot restart the old activation", async () => {
  let rejectStale!: (error: Error) => void;
  const calls: string[] = [];
  const clock = new FakeClock();
  const controller = createPresenceController({
    transport: {
      publish: async () => "lease",
      update: async (_handle, _activationId, _sequence, value) => {
        calls.push(`update:${value.activity}`);
        await new Promise<void>((_resolve, reject) => { rejectStale = reject; });
      },
      renew: async () => {},
      stop: async () => {},
    },
    clock,
  });
  controller.activate(session("idle"));
  await flush();
  controller.report(session("working"));
  await flush();
  controller.report(session("blocked"));
  rejectStale(new PresenceSupersededError());
  await flush();
  controller.report(session("idle"));
  clock.tick(120_000);
  await flush();
  assert.deepEqual(calls, ["update:working"]);
});

test("expired lease retries with a fresh attempt and the same activation", async () => {
  let attempts = 0;
  let expired = false;
  const clock = new FakeClock();
  const calls: string[] = [];
  const controller = createPresenceController({
    transport: {
      publish: async (value, request) => {
        calls.push(`publish:${request.activationId}:${request.attemptId}`);
        return "lease";
      },
      update: async () => {},
      renew: async () => {
        if (!expired) {
          expired = true;
          throw new PresenceExpiredError();
        }
      },
      stop: async () => {},
    },
    clock,
    createActivationId: () => "activation-1",
    createAttemptId: () => `attempt-${++attempts}`,
  });
  controller.activate(session("idle"));
  await flush();
  clock.tick(30_000);
  await flush();
  clock.tick(30_000);
  await flush();
  assert.deepEqual(calls, [
    "publish:activation-1:attempt-1",
    "publish:activation-1:attempt-2",
  ]);
  await controller.shutdown();
});

test("switch before the first microtask cannot mix old path with new activation IDs", async () => {
  let ids = 0;
  const calls: string[] = [];
  const controller = createPresenceController({
    transport: {
      publish: async (value, request) => {
        calls.push(`publish:${value.sessionId}:${request.activationId}`);
        return "lease";
      },
      update: async () => {},
      renew: async () => {},
      stop: async () => {},
    },
    createActivationId: () => `activation-${++ids}`,
    createAttemptId: () => `attempt-${ids}`,
  });
  controller.activate(session("idle", "A"));
  const switched = controller.switchTo(session("working", "B"));
  await switched;
  await flush();
  assert.deepEqual(calls, ["publish:B:activation-2"]);
  await controller.shutdown();
});

test("waits for A close before opening B", async () => {
  const { calls, controller } = harness();
  controller.activate(session("idle", "A"));
  await flush();
  await controller.switchTo(session("working", "B"));
  assert.deepEqual(calls, ["publish:idle:activation-1", "stop:lease", "publish:working:activation-1"]);
  await controller.shutdown();
});

test("reports during open preserve its idempotent body then update latest state", async () => {
  let finish!: (handle: string) => void;
  const calls: string[] = [];
  const controller = createPresenceController({
    transport: {
      publish: async (value) => {
        calls.push(`publish:${value.activity}`);
        return new Promise<string>((resolve) => { finish = resolve; });
      },
      update: async (_handle, _activationId, sequence, value) => { calls.push(`update:${sequence}:${value.activity}`); },
      renew: async () => {},
      stop: async () => {},
    },
    clock: new FakeClock(),
    createActivationId: () => "activation",
    createAttemptId: () => "attempt",
  });
  controller.activate(session("idle"));
  await flush();
  controller.report(session("working"));
  finish("lease");
  await flush();
  assert.deepEqual(calls, ["publish:idle", "update:1:working"]);
  await controller.shutdown();
});

test("shutdown aborts and ignores a late acquire response", async () => {
  let finish!: (handle: string) => void;
  let signal: AbortSignal | undefined;
  const calls: string[] = [];
  const clock = new FakeClock();
  const controller = createPresenceController({
    transport: {
      publish: async (_value, request) => {
        signal = request.signal;
        return new Promise<string>((resolve) => { finish = resolve; });
      },
      update: async () => {},
      renew: async () => {},
      stop: async () => { calls.push("stop"); },
    },
    clock,
  });
  controller.activate(session("idle"));
  await flush();
  const shutdown = controller.shutdown();
  assert.equal(signal?.aborted, true);
  finish("late-lease");
  await shutdown;
  await flush();
  clock.tick(60_000);
  await flush();
  assert.deepEqual(calls, []);
});

test("uses increasing PUT sequences after a timed-out snapshot", async () => {
  let finishOld!: () => void;
  const clock = new FakeClock();
  const calls: string[] = [];
  const controller = createPresenceController({
    transport: {
      publish: async () => "lease",
      update: async (_handle, _activationId, sequence, value) => {
        calls.push(`update:${sequence}:${value.activity}`);
        if (sequence === 1) await new Promise<void>((resolve) => { finishOld = resolve; });
      },
      renew: async (_handle, _activationId, sequence, value) => { calls.push(`renew:${sequence}:${value.activity}`); },
      stop: async () => {},
    },
    clock,
    operationTimeoutMs: 10,
  });
  controller.activate(session("idle"));
  await flush();
  controller.report(session("waiting"));
  await flush();
  controller.report(session("working"));
  clock.tick(10);
  await flush();
  assert.deepEqual(calls, ["update:1:waiting"]);
  clock.tick(30_000);
  await flush();
  assert.deepEqual(calls, ["update:1:waiting", "renew:2:working"]);
  finishOld();
  await flush();
  await controller.shutdown();
});

test("awaits an ordinary close, bounded by the operation deadline", async () => {
  let finish!: () => void;
  const clock = new FakeClock();
  const controller = createPresenceController({
    transport: {
      publish: async () => "lease",
      update: async () => {},
      renew: async () => {},
      stop: async () => new Promise<void>((resolve) => { finish = resolve; }),
    },
    clock,
    operationTimeoutMs: 10,
  });
  controller.activate(session("idle"));
  await flush();
  let closed = false;
  const shutdown = controller.shutdown().then(() => { closed = true; });
  await flush();
  assert.equal(closed, false);
  finish();
  await shutdown;
  assert.equal(closed, true);
});

test("stable permanent failures do not retry on ordinary reports", async () => {
  const clock = new FakeClock();
  const calls: string[] = [];
  const controller = createPresenceController({
    transport: {
      publish: async (value) => {
        calls.push(`publish:${value.activity}`);
        throw new PresencePermanentError("unauthorized");
      },
      update: async () => {},
      renew: async () => {},
      stop: async () => {},
    },
    clock,
  });
  controller.activate(session("idle"));
  await flush();
  controller.report(session("working"));
  clock.tick(120_000);
  await flush();
  assert.deepEqual(calls, ["publish:idle"]);
});

test("transient retry-after blocks ordinary reports until the deadline", async () => {
  const clock = new FakeClock();
  const calls: string[] = [];
  let unavailable = true;
  const controller = createPresenceController({
    transport: {
      publish: async (value) => {
        calls.push(`publish:${value.activity}`);
        if (unavailable) throw new PresenceTransientError(90_000);
        return "lease";
      },
      update: async () => {},
      renew: async () => {},
      stop: async () => {},
    },
    clock,
  });
  controller.activate(session("idle"));
  await flush();
  controller.report(session("working"));
  assert.deepEqual(calls, ["publish:idle"]);
  clock.tick(89_999);
  await flush();
  assert.deepEqual(calls, ["publish:idle"]);
  unavailable = false;
  clock.tick(1);
  await flush();
  assert.deepEqual(calls, ["publish:idle", "publish:idle"]);
  await controller.shutdown();
});

test("shutdown retains an acquired handle after a transient PUT failure", async () => {
  const calls: string[] = [];
  const controller = createPresenceController({
    transport: {
      publish: async () => "lease",
      update: async () => { throw new PresenceTransientError(60_000); },
      renew: async () => {},
      stop: async (handle) => { calls.push(`stop:${String(handle)}`); },
    },
    clock: new FakeClock(),
  });
  controller.activate(session("idle"));
  await flush();
  controller.report(session("working"));
  await flush();
  await controller.shutdown();
  assert.deepEqual(calls, ["stop:lease"]);
});

test("stages the destination even when the old close fails", async () => {
  const calls: string[] = [];
  const controller = createPresenceController({
    transport: {
      publish: async (value) => { calls.push(`publish:${value.sessionId}`); return value.sessionId; },
      update: async () => {},
      renew: async () => {},
      stop: async () => { calls.push("close"); throw new Error("network down"); },
    },
  });
  controller.activate(session("idle", "A"));
  await flush();
  await controller.switchTo(session("working", "B"));
  assert.deepEqual(calls, ["publish:A", "close", "publish:B"]);
  await controller.shutdown();
});
