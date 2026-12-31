import { execFile, execFileSync } from "node:child_process";
import { promisify } from "node:util";
import path from "node:path";

import {
  createPresenceController,
  PresenceExpiredError,
  PresencePermanentError,
  PresenceSupersededError,
  PresenceTransientError,
  type PresenceSnapshot,
  type PresenceTransport,
} from "./lib/presence.ts";
import {
  AGENT_ID_CURRENT_COMMAND,
  createHostAdapter,
  type ExtensionAPI,
  type HostAdapter,
  type SessionContext,
  type SummaryModel,
} from "./lib/host.ts";

export { AGENT_ID_CURRENT_COMMAND, createHostAdapter, IDENTITY_UI_KEY, isOmpContext, withIdentity } from "./lib/host.ts";
export type { ExtensionAPI, HostAdapter, SessionContext } from "./lib/host.ts";

type MessageContent = string | Array<{ type: string; text?: string }>;

type AgentMessageLike = {
  role: string;
  content?: MessageContent;
  synthetic?: boolean;
  steering?: boolean;
  timestamp?: number;
};

type SessionEntryLike = {
  type: string;
  customType?: string;
  data?: unknown;
};

type AgentEndEvent = {
  type: "agent_end";
  messages: AgentMessageLike[];
  /** OMP: an automatic continuation is already scheduled. Absent on Pi. */
  willContinue?: boolean;
};

export const ACTIVITY_STATE_VALUES = [
  "working",
  "idle",
  "waiting",
  "blocked",
  "stopped",
] as const;
type ActivityStateValue = (typeof ACTIVITY_STATE_VALUES)[number];
type ActivityUpdate = {
  summary?: string;
  clear_summary?: boolean;
  cwd?: string;
  clear_cwd?: boolean;
  extensions?: Record<string, unknown>;
};

type Assignment = {
  session_id: string;
  name: string;
  slug: string;
  first_name: string;
  family_name: string;
  realm: string;
};

type RemoteLease = {
  leaseId: string;
  generation: number;
  activationId: string;
  sessionId: string;
  sessionFile: string;
};

type IdentityResult = {
  output: string;
  assignment: Assignment;
  registered: boolean;
};

/**
 * Compatibility constant for consumers that need the OMP metadata namespace.
 * Host-specific writers use `omp` on OMP and `pi` on Pi; Herdr reads both.
 */
export const SESSION_METADATA_OWNER = "omp";

function requiredString(value: Record<string, unknown>, key: string): string {
  const result = value[key];
  if (typeof result !== "string" || result.length === 0) {
    throw new Error(`agent-id JSON field ${key} is missing or invalid`);
  }
  return result;
}

function parseAssignment(output: string, fallbackSessionId?: string): Assignment {
  const value: unknown = JSON.parse(output);
  if (typeof value !== "object" || value === null) {
    throw new Error("agent-id JSON output is not an object");
  }
  const root = value as Record<string, unknown>;
  const record =
    typeof root.assignment === "object" && root.assignment !== null
      ? (root.assignment as Record<string, unknown>)
      : root;
  const name = requiredString(record, "name");
  const sessionId =
    (typeof record.session_id === "string" && record.session_id) ||
    (typeof record.harness_id === "string" && record.harness_id) ||
    fallbackSessionId;
  if (!sessionId) throw new Error("agent-id JSON field session_id is missing or invalid");
  const names = name.split(/\s+of\s+/, 2);
  return {
    session_id: sessionId,
    name,
    slug: requiredString(record, "slug"),
    first_name: typeof record.first_name === "string" ? record.first_name : (names[0] ?? name),
    family_name: typeof record.family_name === "string" ? record.family_name : (names[1] ?? ""),
    realm: requiredString(record, "realm"),
  };
}

// One wall-clock budget per event, including queue time and the lookup /
// register fallback. The CLI handles SQLite busy retries for up to 15s.
const HOST_BUDGET_MS = 20_000;
const execute = promisify(execFile);

async function runAgentId(
  args: string[],
  deadline: number,
  options: { env?: NodeJS.ProcessEnv; signal?: AbortSignal } = {},
): Promise<string> {
  const timeout = Math.ceil(deadline - performance.now());
  if (timeout <= 0) throw new Error("activity update deadline expired");
  const { stdout } = await execute("agent-id", args, {
    encoding: "utf8",
    timeout,
    env: options.env,
    signal: options.signal,
  });
  return stdout;
}

function rexExtension(): Record<string, unknown> | undefined {
  const blockId = process.env.REX_BLOCK;
  if (!blockId) return undefined;
  try {
    const session = JSON.parse(
      execFileSync("rex", ["session", "inspect", "--json"], {
        env: { ...process.env },
        encoding: "utf8",
        stdio: ["ignore", "pipe", "ignore"],
        timeout: 1500,
      }),
    ) as Record<string, unknown>;
    const sessionId = typeof session.session_id === "string" ? session.session_id : undefined;
    const windows = Array.isArray(session.windows) ? session.windows : [];
    let hostId: string | undefined;
    for (const window of windows) {
      if (typeof window !== "object" || window === null) continue;
      const layers = Array.isArray((window as Record<string, unknown>).layers)
        ? ((window as Record<string, unknown>).layers as unknown[])
        : [];
      for (const layer of layers) {
        if (typeof layer !== "object" || layer === null) continue;
        const blocks = Array.isArray((layer as Record<string, unknown>).blocks)
          ? (layer as Record<string, unknown>).blocks as unknown[]
          : [];
        for (const block of blocks) {
          if (typeof block !== "object" || block === null) continue;
          const record = block as Record<string, unknown>;
          if (record.block_id === blockId && typeof record.host_id === "string") {
            hostId = record.host_id;
          }
        }
      }
    }
    if (!sessionId || !hostId) return undefined;
    return { rex: { session_id: sessionId, block_id: blockId, host_id: hostId } };
  } catch {
    return undefined;
  }
}

async function lookupIdentity(sessionId: string, deadline: number): Promise<IdentityResult> {
  const output = await runAgentId(["lookup", "--session-id", sessionId, "--json"], deadline);
  return { output, assignment: parseAssignment(output), registered: false };
}

async function registerIdentity(sessionId: string, deadline: number): Promise<IdentityResult> {
  const output = await runAgentId(["register", "--session-id", sessionId, "--json"], deadline);
  return { output, assignment: parseAssignment(output), registered: true };
}

export function buildAnnotateArgs(
  sessionId: string,
  update: ActivityUpdate,
): string[] {
  const args = ["annotate", "--session-id", sessionId, "--json"];
  if (update.summary !== undefined) {
    args.push("--summary", update.summary);
  }
  if (update.clear_summary) {
    args.push("--clear-summary");
  }
  if (update.cwd !== undefined) {
    args.push("--cwd", update.cwd);
  }
  if (update.clear_cwd) {
    args.push("--clear-cwd");
  }
  for (const [owner, data] of Object.entries(update.extensions ?? {})) {
    args.push("--extension", `${owner}=${JSON.stringify(data)}`);
  }
  return args;
}

async function annotateIdentity(
  sessionId: string,
  update: ActivityUpdate,
  deadline: number,
  remote?: { sessionFile: string },
): Promise<IdentityResult> {
  if (remote) {
    const args = ["annotate", "--session-file", remote.sessionFile, "--json"];
    if (update.summary !== undefined) args.push("--summary", update.summary);
    if (update.clear_summary) args.push("--clear-summary");
    const output = await runAgentId(args, deadline, {
      env: remoteEnvironment(sessionId, remote.sessionFile),
    });
    return { output, assignment: parseAssignment(output, sessionId), registered: false };
  }
  const output = await runAgentId(buildAnnotateArgs(sessionId, update), deadline);
  return { output, assignment: parseAssignment(output), registered: false };
}

async function ensureIdentity(
  sessionId: string,
  deadline: number,
): Promise<IdentityResult> {
  try {
    return await lookupIdentity(sessionId, deadline);
  } catch (lookupError) {
    try {
      return await registerIdentity(sessionId, deadline);
    } catch (registerError) {
      // A second process may have registered the identity between lookup and
      // register. Retry lookup before reporting a real failure.
      try {
        return await lookupIdentity(sessionId, deadline);
      } catch (retryError) {
        throw new Error(
          `lookup failed: ${lookupError instanceof Error ? lookupError.message : String(lookupError)}; register failed: ${registerError instanceof Error ? registerError.message : String(registerError)}; retry failed: ${retryError instanceof Error ? retryError.message : String(retryError)}`,
        );
      }
    }
  }
}

function remoteEnvironment(sessionId: string, sessionFile: string): NodeJS.ProcessEnv {
  return {
    ...process.env,
    AGENT_ID_SESSION_ID: sessionId,
    AGENT_ID_SESSION_FILE: sessionFile,
  };
}

function remoteDetail(error: unknown): string {
  if (typeof error === "object" && error !== null && "stderr" in error) {
    const stderr = (error as { stderr?: unknown }).stderr;
    if (typeof stderr === "string" && stderr.trim()) return stderr.trim();
  }
  return error instanceof Error ? error.message : String(error);
}

export function classifyPresenceError(error: unknown): Error {
  const detail = remoteDetail(error);
  const apiError = /HTTP registry ([a-z_]+):/.exec(detail)?.[1];
  if (apiError === "stale_lease") return new PresenceSupersededError();
  if (apiError === "expired_lease") return new PresenceExpiredError();
  const proxyFailure = /HTTP registry returned status (?:429|500|502|503|504)\b/.test(detail);
  if (apiError === "unavailable" || apiError === "internal" || proxyFailure) {
    const seconds = Number(/\[retry_after_seconds=(\d+)\]/.exec(detail)?.[1] ?? 0);
    const delay = Math.min(seconds * 1000, 2_147_483_647);
    return new PresenceTransientError(delay, detail);
  }
  if (/HTTP registry request failed|read HTTP registry response|timed out|aborted/i.test(detail)) {
    return new PresenceTransientError(0, detail);
  }
  return new PresencePermanentError(detail);
}

function cliJson<T>(output: string): T {
  try {
    return JSON.parse(output) as T;
  } catch {
    throw new PresencePermanentError("agent-id presence command returned invalid JSON");
  }
}

function createCliPresenceTransport(
  register: (snapshot: PresenceSnapshot, signal: AbortSignal) => Promise<void>,
): PresenceTransport {
  type OpenPlan = { generation: number; snapshot: PresenceSnapshot };
  const plans = new Map<string, OpenPlan>();
  const generations = new Map<string, { generation: number; sessionFile: string }>();
  const planKey = (activationId: string, attemptId: string) => `${activationId}::${attemptId}`;
  const forgetActivation = (activationId: string) => {
    generations.delete(activationId);
    const prefix = `${activationId}::`;
    for (const key of plans.keys()) {
      if (key.startsWith(prefix)) plans.delete(key);
    }
  };
  const invoke = async (
    snapshot: PresenceSnapshot,
    args: string[],
    signal: AbortSignal,
  ) => {
    try {
      return await runAgentId(args, performance.now() + HOST_BUDGET_MS, {
        env: remoteEnvironment(snapshot.sessionId, snapshot.sessionFile),
        signal,
      });
    } catch (error) {
      throw classifyPresenceError(error);
    }
  };
  const updateArgs = (
    lease: RemoteLease,
    sequence: number,
    snapshot: PresenceSnapshot,
  ) => {
    const args = [
      "presence", "update",
      "--lease-id", lease.leaseId,
      "--activation-id", lease.activationId,
      "--generation", String(lease.generation),
      "--sequence", String(sequence),
      "--activity", snapshot.activity,
      "--json",
    ];
    if (snapshot.locator?.cwd !== undefined) args.push("--cwd", snapshot.locator.cwd);
    if (snapshot.locator?.verifiedLocator !== undefined) {
      args.push("--locator", snapshot.locator.verifiedLocator);
    }
    return args;
  };
  return {
    async publish(snapshot, request) {
      const key = planKey(request.activationId, request.attemptId);
      let plan = plans.get(key);
      if (!plan) {
        await register(snapshot, request.signal);
        if (request.signal.aborted) throw new Error("presence registration aborted");
        const previous = generations.get(request.activationId);
        if (previous && previous.sessionFile !== snapshot.sessionFile) {
          throw new PresenceSupersededError();
        }
        const output = await invoke(
          snapshot,
          ["presence", "generation", "--session-file", snapshot.sessionFile, "--json"],
          request.signal,
        );
        if (request.signal.aborted) throw new Error("presence acquisition aborted");
        const observed = cliJson<{ generation: number }>(output).generation;
        if (!Number.isSafeInteger(observed) || observed < 0) {
          throw new PresencePermanentError("presence generation response is invalid");
        }
        if (previous && observed !== previous.generation) throw new PresenceSupersededError();
        plan = {
          generation: previous?.generation ?? observed,
          snapshot: { ...snapshot, locator: snapshot.locator ? { ...snapshot.locator } : undefined },
        };
        plans.set(key, plan);
      }
      if (request.signal.aborted) throw new Error("presence acquisition aborted");
      const args = [
        "presence", "open",
        "--session-file", plan.snapshot.sessionFile,
        "--generation", String(plan.generation),
        "--activation-id", request.activationId,
        "--attempt-id", request.attemptId,
        "--activity", plan.snapshot.activity,
        "--json",
      ];
      if (plan.snapshot.locator?.cwd !== undefined) args.push("--cwd", plan.snapshot.locator.cwd);
      if (plan.snapshot.locator?.verifiedLocator !== undefined) {
        args.push("--locator", plan.snapshot.locator.verifiedLocator);
      }
      let output: string;
      try {
        output = await invoke(plan.snapshot, args, request.signal);
      } catch (error) {
        // An expired idempotent replay proves the original open advanced the
        // fence once. Preserve that incumbent generation for the next CAS.
        if (error instanceof PresenceExpiredError) {
          generations.set(request.activationId, {
            generation: plan.generation + 1,
            sessionFile: plan.snapshot.sessionFile,
          });
        } else if (error instanceof PresenceSupersededError) {
          forgetActivation(request.activationId);
        }
        throw error;
      }
      const opened = cliJson<{ lease_id: string; generation: number; activation_id: string }>(output);
      if (
        typeof opened.lease_id !== "string" ||
        !Number.isSafeInteger(opened.generation) ||
        opened.activation_id !== request.activationId
      ) {
        throw new PresencePermanentError("presence open response is invalid");
      }
      generations.set(request.activationId, {
        generation: opened.generation,
        sessionFile: plan.snapshot.sessionFile,
      });
      return {
        leaseId: opened.lease_id,
        generation: opened.generation,
        activationId: opened.activation_id,
        sessionId: plan.snapshot.sessionId,
        sessionFile: plan.snapshot.sessionFile,
      } satisfies RemoteLease;
    },
    async update(handle, activationId, sequence, snapshot, signal) {
      const lease = handle as RemoteLease;
      if (
        lease.activationId !== activationId ||
        lease.sessionFile !== snapshot.sessionFile ||
        lease.sessionId !== snapshot.sessionId
      ) throw new PresencePermanentError("presence activation mismatch");
      try {
        await invoke(snapshot, updateArgs(lease, sequence, snapshot), signal);
      } catch (error) {
        if (error instanceof PresenceSupersededError) forgetActivation(activationId);
        throw error;
      }
    },
    async renew(handle, activationId, sequence, snapshot, signal) {
      const lease = handle as RemoteLease;
      if (
        lease.activationId !== activationId ||
        lease.sessionFile !== snapshot.sessionFile ||
        lease.sessionId !== snapshot.sessionId
      ) throw new PresencePermanentError("presence activation mismatch");
      // The CLI renew form omits location. Use its complete PUT/update form so
      // heartbeat always publishes the latest activity and location snapshot.
      try {
        await invoke(snapshot, updateArgs(lease, sequence, snapshot), signal);
      } catch (error) {
        if (error instanceof PresenceSupersededError) forgetActivation(activationId);
        throw error;
      }
    },
    async stop(handle, activationId, signal) {
      const lease = handle as RemoteLease;
      if (lease.activationId !== activationId) throw new PresencePermanentError("presence activation mismatch");
      try {
        await invoke(snapshotForLease(lease), [
          "presence", "close",
          "--lease-id", lease.leaseId,
          "--activation-id", activationId,
          "--generation", String(lease.generation),
          "--json",
        ], signal);
      } finally {
        forgetActivation(activationId);
      }
    },
  };
}

function snapshotForLease(lease: RemoteLease): PresenceSnapshot {
  return { sessionId: lease.sessionId, sessionFile: lease.sessionFile, activity: "stopped" };
}

export function sessionFileExtension(
  context: SessionContext,
  state?: ActivityStateValue,
  owner: "omp" | "pi" = "omp",
): Record<string, unknown> | undefined {
  let sessionFile: string | undefined;
  try {
    sessionFile = context.sessionManager.getSessionFile?.();
  } catch {
    sessionFile = undefined;
  }
  const data: Record<string, string> = {};
  if (
    typeof sessionFile === "string" &&
    (path.posix.isAbsolute(sessionFile) || path.win32.isAbsolute(sessionFile))
  ) {
    data.session_file = sessionFile;
  }
  if (state !== undefined) data.state = state;
  return Object.keys(data).length > 0 ? { [owner]: data } : undefined;
}

export const AUTO_SUMMARY_ENTRY_TYPE = "dev.derekstride.agent-id.auto-summary";
export const AUTO_SUMMARY_LIMIT = 3;
export const AUTO_SUMMARY_MAX_CHARS = 80;
const AUTO_SUMMARY_MAX_TOKENS = 64;
const AUTO_SUMMARY_INPUT_CHARS = 2000;
const AUTO_SUMMARY_TIMEOUT_MS = 20_000;

const AUTO_SUMMARY_PROMPT = [
  "Write a short present-tense phrase naming the concrete work of a coding session.",
  "",
  "Rules:",
  `- At most ${AUTO_SUMMARY_MAX_CHARS} characters.`,
  "- Describe the work, not the conversation.",
  "- Never mention the user, the assistant, or an agent identity.",
  "- Never describe progress or completion state.",
  '- Never begin with "Working on".',
  "- Return the phrase alone, without quotes or a trailing period.",
].join("\n");

export type AutoSummaryState = {
  version: 1;
  generations: number;
  turnKey: string;
  summary: string;
};

export type SummaryExchange = {
  turnKey: string;
  request: string;
  response: string;
};

type SummarySession = {
  state: AutoSummaryState | null;
  queue: Promise<void>;
  abort: AbortController;
  epoch: number;
};

function messageText(content: MessageContent | undefined): string {
  if (typeof content === "string") return content.trim();
  if (!Array.isArray(content)) return "";
  return content
    .filter((block) => block.type === "text" && typeof block.text === "string")
    .map((block) => block.text)
    .join("\n")
    .trim();
}

export function latestExchange(
  messages: readonly AgentMessageLike[],
): SummaryExchange | null {
  let response = "";
  for (let index = messages.length - 1; index >= 0; index--) {
    const message = messages[index];
    if (!message) continue;
    if (message.role === "assistant") {
      if (!response) response = messageText(message.content);
      continue;
    }
    if (message.role !== "user" || message.synthetic || message.steering) {
      continue;
    }
    const request = messageText(message.content);
    if (!request) continue;
    return {
      turnKey: String(message.timestamp ?? index),
      request: request.slice(0, AUTO_SUMMARY_INPUT_CHARS),
      response: response.slice(0, AUTO_SUMMARY_INPUT_CHARS),
    };
  }
  return null;
}

export function buildSummaryInput(
  exchange: SummaryExchange,
  previous: string | null,
): string {
  const sections: string[] = [];
  if (previous) sections.push(`Previous summary:\n${previous}`);
  sections.push(`Latest request:\n${exchange.request}`);
  if (exchange.response) {
    sections.push(`Latest response:\n${exchange.response}`);
  }
  return sections.join("\n\n");
}

export function normalizeAutoSummary(raw: string): string | null {
  const firstLine = raw.split(/\r?\n/).find((line) => line.trim().length > 0);
  if (!firstLine) return null;
  const collapsed = firstLine.trim().replace(/\s+/g, " ");
  const unquoted = collapsed.replace(/^["'`]+|["'`]+$/g, "");
  const trimmed = unquoted.replace(/\.+$/, "").trim();
  if (!trimmed) return null;
  if (trimmed.length <= AUTO_SUMMARY_MAX_CHARS) return trimmed;
  const cut = trimmed.slice(0, AUTO_SUMMARY_MAX_CHARS);
  const boundary = cut.lastIndexOf(" ");
  return (boundary > 0 ? cut.slice(0, boundary) : cut).trim() || null;
}

function isAutoSummaryState(value: unknown): value is AutoSummaryState {
  if (typeof value !== "object" || value === null) return false;
  return (
    "version" in value &&
    value.version === 1 &&
    "generations" in value &&
    typeof value.generations === "number" &&
    "turnKey" in value &&
    typeof value.turnKey === "string" &&
    "summary" in value &&
    typeof value.summary === "string"
  );
}

export function restoreAutoSummaryState(
  entries: readonly SessionEntryLike[],
): AutoSummaryState | null {
  for (let index = entries.length - 1; index >= 0; index--) {
    const entry = entries[index];
    if (!entry || entry.type !== "custom") continue;
    if (entry.customType !== AUTO_SUMMARY_ENTRY_TYPE) continue;
    if (isAutoSummaryState(entry.data)) return entry.data;
  }
  return null;
}

export function shouldSummarize(
  state: AutoSummaryState | null,
  turnKey: string,
): boolean {
  if (!state) return true;
  if (state.generations >= AUTO_SUMMARY_LIMIT) return false;
  return state.turnKey !== turnKey;
}

async function summarizeExchange(
  host: HostAdapter,
  context: SessionContext,
  sessionId: string,
  input: string,
  signal: AbortSignal,
): Promise<string | null> {
  const model: SummaryModel | undefined = host.resolveSummaryModel(context);
  if (!model) return null;
  const response = await host.complete(context, sessionId, model, {
    systemPrompt: AUTO_SUMMARY_PROMPT,
    input,
    maxTokens: AUTO_SUMMARY_MAX_TOKENS,
    signal,
  });
  if (!response) return null;
  if (response.stopReason === "error" || response.stopReason === "aborted") {
    return null;
  }
  return normalizeAutoSummary(messageText(response.content));
}

export default function agentIdExtension(pi: ExtensionAPI): void {
  // All mutable runtime state belongs to this extension instance.
  let host: HostAdapter | undefined;
  let currentSessionId: string | undefined;
  const summarySessions = new Map<string, SummarySession>();
  let backendMode: "http" | "local" | undefined;
  let backendProbe: Promise<boolean> | undefined;
  let presenceController: ReturnType<typeof createPresenceController> | undefined;
  const remoteAssignments = new Map<string, { sessionId: string; assignment: Assignment }>();
  let lifecycleEpoch = 0;
  let remoteContext: { sessionId: string; sessionFile: string; context: SessionContext; host: HostAdapter } | undefined;

  async function isHttpBackend(deadline: number): Promise<boolean> {
    if (backendMode) return backendMode === "http";
    backendProbe ??= runAgentId(["presence", "probe", "--json"], deadline)
      .then((output) => {
        const response = cliJson<{ http?: unknown }>(output);
        backendMode = response.http === true ? "http" : "local";
        return backendMode === "http";
      })
      .catch(() => {
        // Old binaries and local backends do not recognize this no-network probe.
        backendMode = "local";
        return false;
      });
    return backendProbe;
  }

  function showRemoteIdentity(snapshot: PresenceSnapshot, assignment: Assignment): void {
    if (!remoteContext || remoteContext.sessionId !== snapshot.sessionId ||
        remoteContext.sessionFile !== snapshot.sessionFile) return;
    remoteContext.host.showIdentity(remoteContext.context, assignment.slug);
    displayedSessionId = snapshot.sessionId;
  }

  // Register inside the bounded publisher operation so an idle session can
  // retry initial registration after an outage without another host event.
  async function registerRemote(snapshot: PresenceSnapshot, signal: AbortSignal): Promise<void> {
    const { sessionId, sessionFile } = snapshot;
    if (remoteAssignments.get(sessionFile)?.sessionId === sessionId) return;
    try {
      const epoch = lifecycleEpoch;
      const output = await runAgentId(
        ["register", "--session-file", sessionFile, "--harness-id", sessionId, "--json"],
        performance.now() + HOST_BUDGET_MS,
        { env: remoteEnvironment(sessionId, sessionFile), signal },
      );
      if (signal.aborted || epoch !== lifecycleEpoch) return;
      const assignment = parseAssignment(output, sessionId);
      remoteAssignments.set(sessionFile, { sessionId, assignment });
      showRemoteIdentity(snapshot, assignment);
    } catch (error) {
      throw classifyPresenceError(error);
    }
  }

  // Serialize lifecycle writes so an earlier blocked transition cannot
  // overwrite a later one. Capture session metadata before yielding.
  let activity = Promise.resolve();
  let displayedSessionId: string | undefined;
  function updateActivityState(
    active: HostAdapter,
    context: SessionContext,
    value: ActivityStateValue,
    activating = false,
  ) {
    const sessionId = context.sessionManager.getSessionId();
    if (!sessionId) return activity;
    const epoch = lifecycleEpoch;
    const deadline = performance.now() + HOST_BUDGET_MS;
    const sessionFile = active.sessionFile(context);
    const cwd = context.cwd;
    const update = {
      cwd,
      extensions: {
        ...sessionFileExtension(context, value, active.kind),
        ...rexExtension(),
      },
    };
    if (value === "stopped" || (displayedSessionId && displayedSessionId !== sessionId)) {
      active.showIdentity(context, undefined);
      displayedSessionId = undefined;
    }
    activity = activity.then(async () => {
      if (await isHttpBackend(deadline)) {
        if (value === "stopped") {
          await presenceController?.shutdown();
          return;
        }
        if (epoch !== lifecycleEpoch || currentSessionId !== sessionId || !sessionFile) return;
        presenceController ??= createPresenceController({
          transport: createCliPresenceTransport(registerRemote),
          operationTimeoutMs: 3_000,
        });
        remoteContext = { sessionId, sessionFile, context, host: active };
        const snapshot: PresenceSnapshot = { sessionId, sessionFile, activity: value, locator: { cwd } };
        const cached = remoteAssignments.get(sessionFile);
        if (cached?.sessionId === sessionId) showRemoteIdentity(snapshot, cached.assignment);
        if (activating) presenceController.activate(snapshot);
        else presenceController.report(snapshot);
        return;
      }
      const { assignment } = await ensureIdentity(sessionId, deadline);
      if (value !== "stopped" && (epoch !== lifecycleEpoch || currentSessionId !== sessionId)) return;
      if (value !== "stopped" && currentSessionId === sessionId) {
        active.showIdentity(context, assignment.slug);
        displayedSessionId = sessionId;
      }
      await annotateIdentity(sessionId, update, deadline);
    }).catch((error) => {
      // A failed write doesn't invalidate the identity returned by lookup.
      const detail = error instanceof Error ? error.message : String(error);
      console.warn(`agent-id: unable to update the activity state: ${detail}`);
    });
    return activity;
  }

  function adapter(context: SessionContext): HostAdapter {
    if (!host) {
      host = createHostAdapter(context);
      host.subscribe(pi, {
        sessionChanged: activateSession,
        beforeSessionChange: abortSummarySession,
        settled: (ctx) => {
          if (ctx.sessionManager.getSessionId() !== currentSessionId) return;
          return updateActivityState(adapter(ctx), ctx, "idle");
        },
      });
    }
    return host;
  }

  function summarySession(sessionId: string): SummarySession {
    const existing = summarySessions.get(sessionId);
    if (existing) return existing;
    const created: SummarySession = {
      state: null,
      queue: Promise.resolve(),
      abort: new AbortController(),
      epoch: 0,
    };
    summarySessions.set(sessionId, created);
    return created;
  }

  function restoreSummarySession(context: SessionContext): void {
    const sessionId = context.sessionManager.getSessionId();
    if (!sessionId) return;
    const session = summarySession(sessionId);
    session.abort.abort();
    session.abort = new AbortController();
    session.epoch += 1;
    try {
      session.state = restoreAutoSummaryState(context.sessionManager.getBranch());
    } catch (error) {
      const detail = error instanceof Error ? error.message : String(error);
      console.warn(`agent-id: unable to restore the summary state: ${detail}`);
      session.state = null;
    }
  }

  function abortSummarySession(context: SessionContext): void {
    const sessionId = context.sessionManager.getSessionId();
    if (!sessionId) return;
    const session = summarySessions.get(sessionId);
    if (!session) return;
    session.abort.abort();
    session.epoch += 1;
  }

  function activateSession(context: SessionContext): Promise<void> {
    const active = adapter(context);
    void presenceController?.switchTo();
    remoteContext = undefined;
    lifecycleEpoch += 1;
    currentSessionId = context.sessionManager.getSessionId();
    restoreSummarySession(context);
    return updateActivityState(active, context, "idle", true);
  }

  async function maintainAutoSummary(
    context: SessionContext,
    sessionId: string,
    session: SummarySession,
    event: AgentEndEvent,
    controller: AbortController,
    epoch: number,
  ): Promise<void> {
    try {
      if (session.epoch !== epoch || controller.signal.aborted) return;
      const exchange = latestExchange(event.messages);
      if (!exchange) return;
      if (!shouldSummarize(session.state, exchange.turnKey)) return;

      const signal = AbortSignal.any([
        controller.signal,
        AbortSignal.timeout(AUTO_SUMMARY_TIMEOUT_MS),
      ]);
      const summary = await summarizeExchange(
        adapter(context),
        context,
        sessionId,
        buildSummaryInput(exchange, session.state?.summary ?? null),
        signal,
      );
      if (
        !summary ||
        signal.aborted ||
        session.epoch !== epoch ||
        controller.signal.aborted
      ) {
        return;
      }
      if (context.sessionManager.getSessionId() !== sessionId) return;

      const deadline = performance.now() + HOST_BUDGET_MS;
      const sessionFile = adapter(context).sessionFile(context);
      const http = await isHttpBackend(deadline);
      if (session.epoch !== epoch || controller.signal.aborted) return;
      if (http && (!sessionFile || remoteAssignments.get(sessionFile)?.sessionId !== sessionId)) return;
      if (!http) await ensureIdentity(sessionId, deadline);
      if (session.epoch !== epoch || controller.signal.aborted) return;
      await annotateIdentity(sessionId, { summary }, deadline, http && sessionFile ? { sessionFile } : undefined);
      if (session.epoch !== epoch || controller.signal.aborted || currentSessionId !== sessionId) return;

      const state: AutoSummaryState = {
        version: 1,
        generations: (session.state?.generations ?? 0) + 1,
        turnKey: exchange.turnKey,
        summary,
      };
      session.state = state;
      pi.appendEntry(AUTO_SUMMARY_ENTRY_TYPE, state);
    } catch (error) {
      const detail = error instanceof Error ? error.message : String(error);
      console.warn(`agent-id: unable to update the session summary: ${detail}`);
    }
  }

  pi.on("session_before_switch", (_event, context) => abortSummarySession(context));
  pi.on("session_before_tree", (_event, context) => abortSummarySession(context));
  pi.on("tool_call", (event, context) =>
    adapter(context).injectIdentity(event, context.sessionManager.getSessionId() ?? currentSessionId),
  );
  pi.on("session_start", (_event, context) => activateSession(context));
  pi.on("session_tree", (_event, context) => activateSession(context));
  pi.on("agent_start", (_event, context) => {
    const active = adapter(context);
    currentSessionId = context.sessionManager.getSessionId();
    return updateActivityState(active, context, "working");
  });
  pi.on("session_shutdown", async (event, context) => {
    const active = adapter(context);
    const endsSession = active.endsSession(event);
    const previousActivity = activity;
    const closePresence = presenceController?.shutdown() ?? Promise.resolve();
    remoteContext = undefined;
    lifecycleEpoch += 1;
    currentSessionId = undefined;
    for (const session of summarySessions.values()) session.abort.abort();
    summarySessions.clear();
    await previousActivity;
    if (endsSession) {
      if (backendMode === "http") {
        active.showIdentity(context, undefined);
        displayedSessionId = undefined;
      } else {
        await updateActivityState(active, context, "stopped");
      }
    }
    await closePresence;
  });

  pi.on("agent_end", async (event, context) => {
    const end = event as AgentEndEvent;
    if (end.willContinue) return;
    const sessionId = context.sessionManager.getSessionId();
    if (!sessionId || sessionId !== currentSessionId) return;
    const active = adapter(context);
    const session = summarySession(sessionId);
    const controller = session.abort;
    const epoch = session.epoch;
    session.queue = session.queue.then(async () => {
      if (
        session.epoch !== epoch ||
        controller.signal.aborted ||
        currentSessionId !== sessionId
      ) {
        return;
      }
      if (active.idleOnAgentEnd) await updateActivityState(active, context, "idle");
      await maintainAutoSummary(context, sessionId, session, end, controller, epoch);
    });
    await session.queue;
  });
}
