// Node 24 and the built agent-id on PATH. Exercise both host adapters with
// real WAL readers and blocked writers, without a provider or host install.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { DatabaseSync } from "node:sqlite";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import extension from "../extensions/agent-id.ts";

function host(session: string, omp: boolean) {
  const handlers = new Map();
  const statuses: Array<string | undefined> = [];
  const context = {
    cwd: process.cwd(),
    sessionManager: { getSessionId: () => session, getBranch: () => [] },
    ui: { setStatus: (_key: string, text?: string) => statuses.push(text) },
    ...(omp ? { models: { resolve() {} }, modelRegistry: { resolver() {} } } : {}),
  };
  extension({
    on(event, handler) { handlers.set(event, handler); },
    appendEntry() {},
  });
  return {
    statuses,
    emit: (event: string) => handlers.get(event)({ reason: "quit" }, context),
    read: () => JSON.parse(execFileSync("agent-id", ["lookup", session, "--json"], { encoding: "utf8" })),
  };
}

test("long peer write keeps the host responsive and shutdown ordered", async (t) => {
  const root = mkdtempSync(path.join(tmpdir(), "agent-id-host-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  Object.assign(process.env, {
    AGENT_ID_BACKEND: "sqlite",
    AGENT_ID_SQLITE_PATH: path.join(root, "registry.sqlite3"),
    AGENT_ID_HOME: root,
    XDG_CONFIG_HOME: root,
    AGENT_REALM: "Darkwood",
  });
  delete process.env.REX_BLOCK;
  delete process.env.HERDR_ENV;
  const pi = host("pi-held", false);
  const omp = host("omp-held", true);
  await Promise.all([pi.emit("session_start"), omp.emit("session_start")]);
  const slug = pi.read().slug;
  assert.equal(omp.read().extensions.omp.data.state.value, "idle");
  const db = new DatabaseSync(process.env.AGENT_ID_SQLITE_PATH!);
  t.after(() => db.close());
  db.exec("BEGIN IMMEDIATE");
  const start = performance.now();
  const working = pi.emit("agent_start");
  const stopping = omp.emit("session_shutdown");
  await delay(250);
  assert.ok(performance.now() - start < 3000, "host event loop stalled");
  await delay(5250);
  assert.equal(pi.statuses.at(-1), slug);
  assert.equal(pi.read().state.value, "idle");
  db.exec("COMMIT");
  await Promise.all([working, stopping]);
  assert.equal(pi.read().state.value, "working");
  assert.equal(omp.read().state.value, "stopped");
  assert.equal(omp.statuses.at(-1), undefined);
});
