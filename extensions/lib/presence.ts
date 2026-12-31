export type PresenceSnapshot = {
  sessionId: string;
  sessionFile: string;
  activity: string;
  locator?: Readonly<{ cwd?: string; verifiedLocator?: string }>;
};

export type PresenceLeaseHandle = unknown;

export type PresenceTransport = {
  /**
   * Capture expected_generation and the immutable initial body once per
   * activation/attempt. Ambiguous retries must reuse both; on confirmed expiry,
   * reacquire only if the current generation still equals this activation's
   * prior generation, otherwise throw PresenceSupersededError.
   */
  publish(
    snapshot: PresenceSnapshot,
    request: { activationId: string; attemptId: string; signal: AbortSignal },
  ): Promise<PresenceLeaseHandle>;
  update(
    handle: PresenceLeaseHandle,
    activationId: string,
    sequence: number,
    snapshot: PresenceSnapshot,
    signal: AbortSignal,
  ): Promise<void>;
  renew(
    handle: PresenceLeaseHandle,
    activationId: string,
    sequence: number,
    snapshot: PresenceSnapshot,
    signal: AbortSignal,
  ): Promise<void>;
  stop(handle: PresenceLeaseHandle, activationId: string, signal: AbortSignal): Promise<void>;
};

export type PresenceClock = {
  setTimeout(callback: () => void, delayMs: number): unknown;
  clearTimeout(handle: unknown): void;
};

export class PresencePermanentError extends Error {
  constructor(message = "presence transport is not retryable") {
    super(message);
    this.name = "PresencePermanentError";
  }
}

export class PresenceTransientError extends Error {
  readonly retryAfterMs: number;

  constructor(retryAfterMs = 0, message = "presence transport is temporarily unavailable") {
    super(message);
    this.name = "PresenceTransientError";
    this.retryAfterMs = retryAfterMs;
  }
}

export class PresenceExpiredError extends Error {
  constructor() {
    super("presence lease expired");
    this.name = "PresenceExpiredError";
  }
}

export class PresenceSupersededError extends Error {
  constructor() {
    super("presence activation was superseded");
    this.name = "PresenceSupersededError";
  }
}

export type PresenceController = {
  activate(snapshot: PresenceSnapshot): void;
  report(snapshot: PresenceSnapshot): void;
  switchTo(snapshot?: PresenceSnapshot): Promise<void>;
  shutdown(): Promise<void>;
};

const systemClock: PresenceClock = {
  setTimeout: (callback, delayMs) => setTimeout(callback, delayMs),
  clearTimeout: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
};

const DEFAULT_RENEW_INTERVAL_MS = 30_000;
const DEFAULT_OPERATION_TIMEOUT_MS = 2_000;

function newActivationId(): string {
  return globalThis.crypto?.randomUUID?.() ?? `presence-${Date.now()}-${Math.random().toString(36).slice(2)}`;
}

/**
 * Own a best-effort remote presence lease for one extension instance. Transport
 * calls are serialized, bounded, and always operate on the latest snapshot.
 */
export function createPresenceController(options: {
  transport: PresenceTransport;
  clock?: PresenceClock;
  renewIntervalMs?: number;
  operationTimeoutMs?: number;
  createActivationId?: () => string;
  createAttemptId?: () => string;
}): PresenceController {
  const clock = options.clock ?? systemClock;
  const renewIntervalMs = options.renewIntervalMs ?? DEFAULT_RENEW_INTERVAL_MS;
  const operationTimeoutMs = options.operationTimeoutMs ?? DEFAULT_OPERATION_TIMEOUT_MS;
  const createId = options.createActivationId ?? newActivationId;
  const createAttemptId = options.createAttemptId ?? newActivationId;
  let generation = 0;
  let activationId = "";
  let attemptId = "";
  let openSnapshot: PresenceSnapshot | undefined;
  let sequence = 0;
  let terminal = false;
  let retryBlocked = false;
  let permanentlyBlocked = false;
  let active: PresenceSnapshot | undefined;
  let lease: PresenceLeaseHandle;
  let hasLease = false;
  let timer: unknown;
  let busy = false;
  let dirty = false;
  let renewing = false;
  let inFlight: AbortController | undefined;
  let stopping: {
    handle: PresenceLeaseHandle;
    activationId: string;
    generation: number;
    next?: PresenceSnapshot;
    resolve: () => void;
  } | undefined;

  const cancelTimer = () => {
    if (timer !== undefined) clock.clearTimeout(timer);
    timer = undefined;
  };

  const bounded = async <T>(operation: (signal: AbortSignal) => Promise<T>): Promise<T> => {
    const abort = new AbortController();
    inFlight = abort;
    let timeout: unknown;
    try {
      return await Promise.race([
        Promise.resolve().then(() => operation(abort.signal)),
        new Promise<never>((_resolve, reject) => {
          timeout = clock.setTimeout(() => {
            abort.abort();
            reject(new Error("presence operation timed out"));
          }, operationTimeoutMs);
        }),
      ]);
    } finally {
      if (timeout !== undefined) clock.clearTimeout(timeout);
      if (inFlight === abort) inFlight = undefined;
    }
  };

  const scheduleRenewal = (expectedGeneration: number) => {
    cancelTimer();
    if (!active || expectedGeneration !== generation) return;
    timer = clock.setTimeout(() => {
      timer = undefined;
      if (expectedGeneration !== generation || !active) return;
      retryBlocked = false;
      dirty = true;
      renewing = true;
      void drain(expectedGeneration);
    }, renewIntervalMs);
  };

  const finishStop = async () => {
    if (busy || !stopping) return;
    const request = stopping;
    stopping = undefined;
    busy = true;
    try {
      await bounded((signal) => options.transport.stop(request.handle, request.activationId, signal));
    } catch {
      // Stop is best effort; the remote lease expires on its own.
    } finally {
      busy = false;
      if (request.next && request.generation === generation && !active) start(request.next);
      else if (dirty && active) void drain(generation);
      request.resolve();
    }
  };

  const scheduleRetry = (expectedGeneration: number, retryAfterMs = 0) => {
    retryBlocked = true;
    cancelTimer();
    if (!active || expectedGeneration !== generation) return;
    timer = clock.setTimeout(() => {
      timer = undefined;
      if (expectedGeneration !== generation || !active) return;
      retryBlocked = false;
      dirty = true;
      renewing = true;
      void drain(expectedGeneration);
    }, Math.max(renewIntervalMs, retryAfterMs));
  };

  const drain = async (expectedGeneration: number): Promise<void> => {
    if (busy || stopping || retryBlocked || permanentlyBlocked || !active || expectedGeneration !== generation) return;
    busy = true;
    try {
      while (dirty && active && expectedGeneration === generation) {
        dirty = false;
        const snapshot = active;
        const requestActivationId = activationId;
        const requestAttemptId = attemptId;
        const currentLease = lease;
        const hasCurrentLease = hasLease;
        const isRenewal = renewing;
        renewing = false;
        try {
          if (!hasCurrentLease) {
            const openingSnapshot = openSnapshot ?? snapshot;
            const acquired = await bounded((signal) => {
              if (signal.aborted) throw new Error("presence operation aborted");
              return options.transport.publish(openingSnapshot, {
                activationId: requestActivationId,
                attemptId: requestAttemptId,
                signal,
              });
            });
            if (expectedGeneration !== generation || !active) return;
            lease = acquired;
            hasLease = true;
            openSnapshot = undefined;
            sequence = 0;
            if (active !== openingSnapshot) dirty = true;
          } else if (isRenewal) {
            sequence += 1;
            const requestSequence = sequence;
            await bounded((signal) => {
              if (signal.aborted) throw new Error("presence operation aborted");
              return options.transport.renew(currentLease, requestActivationId, requestSequence, snapshot, signal);
            });
            if (expectedGeneration !== generation || !active) return;
          } else {
            sequence += 1;
            const requestSequence = sequence;
            await bounded((signal) => {
              if (signal.aborted) throw new Error("presence operation aborted");
              return options.transport.update(currentLease, requestActivationId, requestSequence, snapshot, signal);
            });
            if (expectedGeneration !== generation || !active) return;
          }
          retryBlocked = false;
          scheduleRenewal(expectedGeneration);
        } catch (error) {
          if (expectedGeneration !== generation || !active) return;
          if (error instanceof PresenceSupersededError) {
            active = undefined;
            terminal = true;
            permanentlyBlocked = true;
            hasLease = false;
            dirty = false;
            cancelTimer();
            return;
          }
          if (error instanceof PresencePermanentError) {
            permanentlyBlocked = true;
            dirty = false;
            cancelTimer();
            return;
          }
          if (error instanceof PresenceExpiredError) {
            hasLease = false;
            attemptId = createAttemptId();
            openSnapshot = active;
          }
          // Ambiguous opens reuse their exact body and attempt key. Definitive
          // expiry uses a fresh attempt and the latest complete snapshot.
          dirty = false;
          scheduleRetry(
            expectedGeneration,
            error instanceof PresenceTransientError ? error.retryAfterMs : 0,
          );
        }
      }
    } finally {
      busy = false;
      if (stopping) void finishStop();
      else if (dirty && active) void drain(generation);
    }
  };

  const start = (snapshot: PresenceSnapshot) => {
    generation += 1;
    activationId = createId();
    attemptId = createAttemptId();
    openSnapshot = snapshot;
    sequence = 0;
    terminal = false;
    retryBlocked = false;
    permanentlyBlocked = false;
    active = snapshot;
    hasLease = false;
    dirty = true;
    renewing = false;
    cancelTimer();
    void drain(generation);
  };

  const stop = (next?: PresenceSnapshot): Promise<void> => {
    const previousLease = lease;
    const previousActivationId = activationId;
    const hadLease = hasLease;
    generation += 1;
    active = undefined;
    hasLease = false;
    dirty = false;
    renewing = false;
    cancelTimer();
    inFlight?.abort();
    if (hadLease) {
      let resolve!: () => void;
      const completed = new Promise<void>((done) => { resolve = done; });
      stopping = { handle: previousLease, activationId: previousActivationId, generation, next, resolve };
      if (!busy) void finishStop();
      return completed;
    }
    if (next) start(next);
    return Promise.resolve();
  };

  return {
    activate(snapshot) { start(snapshot); },
    report(snapshot) {
      if (terminal) return;
      if (!active || snapshot.sessionId !== active.sessionId || snapshot.sessionFile !== active.sessionFile) {
        stop(snapshot);
        return;
      }
      active = snapshot;
      dirty = true;
      void drain(generation);
    },
    switchTo(snapshot) { return stop(snapshot); },
    shutdown() { return stop(); },
  };
}
