# Agent ID Presence HTTP API v1

This document is the wire contract for multi-machine Agent ID presence. The API is JSON over HTTP under `/v1/agent-id`. It is independent of any server framework or storage schema. It does not define SSE, machine enrollment, runtime/multiplexer watchers, historical import, or messaging.

## Address and durable identity

A canonical address is `{ "machine": "<configured stable machine name>", "session_file": "<exact absolute harness session-file string>" }`. Machine names are configured by the service; each is a lowercase ASCII label of 1–63 characters using letters, digits, and interior hyphens. It is not a DNS address, a hostname inferred from a connection, or a client-selected fleet key. `session_file` must be absolute at registration and is otherwise opaque: the server stores and compares the exact string without resolving symlinks, canonicalizing, or normalizing it. The optional `harness_id` is the actual harness session ID for compatibility, never an address component. Bare harness session IDs are not globally unique and are not selectors.

Two machines may register the same path and receive distinct durable identities:

```json
{"address":{"machine":"laptop-a","session_file":"/home/alice/.pi/sessions/abc.json"},"name":"calm-fox","slug":"calm-fox"}
{"address":{"machine":"workstation-b","session_file":"/home/alice/.pi/sessions/abc.json"},"name":"bright-tern","slug":"bright-tern"}
```

Names and slugs are globally unique aliases. A name/slug resolves to its durable address even when its machine is offline. Exact address lookup and alias lookup are the only supported lookup forms. Alias resolution must never depend on a live lease.

## Transport and authorization

Production deployments MUST use HTTPS or an equivalently protected private transport. The service MUST bind only to loopback by default; a non-loopback listener requires explicit configuration and protected transport. Every request uses a bearer credential. The service maps each credential to one configured machine and obtains the mutation owner from that mapping, never from an untrusted request field. A mutation for another machine's address is `403 forbidden`. Reads may be fleet-wide for any authenticated configured publisher. Missing/invalid credentials return `401 unauthorized`; do not leak whether an address exists before authentication.

A server deployment explicitly configures stable machine names and credentials. Configuration changes must not silently reassign an existing credential to another machine while requests are in flight. Credentials must not appear in logs or error bodies.

## Routes

Success bodies are JSON except successful `DELETE /presence`, which returns `204 No Content`; all errors use the JSON error shape below. Unknown routes and versions return `404`; unsupported methods on v1 routes return `501 unsupported`. The server may include an HTTP `Retry-After` header for transient failures.

| Method and path | Purpose | Auth |
|---|---|---|
| `POST /v1/agent-id/assignments` | Idempotently register this machine's address | publisher |
| `GET /v1/agent-id/lookup?machine=...&session_file=...` | Exact address lookup | publisher |
| `GET /v1/agent-id/lookup?alias=...` | Name/slug lookup | publisher |
| `PATCH /v1/agent-id/assignments` | Update summary only | owning publisher |
| `POST /v1/agent-id/presence` | Open/replace the publisher's live instance lease | owning publisher |
| `GET /v1/agent-id/presence/generation?machine=...&session_file=...` | Read current generation, including closed/expired tombstones | owning publisher |
| `PUT /v1/agent-id/presence` | Replace current snapshot and renew lease | owning publisher |
| `DELETE /v1/agent-id/presence` | Close current lease | owning publisher |
| `POST /v1/agent-id/discover` | Fleet discovery | publisher |

`PATCH /assignments` accepts `{"address":{"machine":"laptop-a","session_file":"/home/alice/.pi/sessions/abc.json"},"summary":"..."}` or `"summary":null` to clear it. The target address never establishes authorization. Registration and annotation do not open, renew, or close a presence lease. `PUT` and `DELETE /presence` carry `lease_id`, `activation_id`, and `generation` in the JSON body; these fields are not duplicated in a URL.

Registration body:

```json
{"session_file":"/home/alice/.pi/sessions/abc.json","harness_id":"01a2c7d2-8b53-734b-8daa-450be5862bf9","realm":"earth","family":"calm"}
```

The service derives `machine` from the authenticated publisher. `harness_id`, when supplied, is the actual harness session ID (not a harness kind such as `pi` or `omp`). Re-registration for the same address returns the same assignment, name, slug, creation time, and `updated_at` without changing ordering; it must be safe to retry. A collision during new alias allocation is retried atomically. Registration never changes an active lease.

Assignment response:

```json
{"address":{"machine":"laptop-a","session_file":"/home/alice/.pi/sessions/abc.json"},"name":"calm-fox","slug":"calm-fox","realm":"earth","harness_id":"01a2c7d2-8b53-734b-8daa-450be5862bf9","created_at":"2026-12-31T01:00:00Z","updated_at":"2026-12-31T01:00:00Z","summary":null}
```

Lookup response is `{"assignment": <assignment>, "presence": <presence-or-null>}`. Offline assignments remain resolvable; their lookup response has `presence: null`. Discovery uses `POST` so filters have a stable JSON shape:

```json
{"include_offline":false,"recent_hours":24,"realm":"earth","limit":20}
```

Response is `{"agents":[{"assignment":...,"liveness":"live","last_seen_at":"...","activity":"idle","activity_updated_at":"...","location":{"cwd":"/home/alice/project","verified_locator":"mux-session-opaque"}}]}`. By default only live agents are returned. `include_offline: true` adds offline durable assignments with last-seen data where known; offline records omit `activity` and `location`. When `recent_hours` is present, retain assignments whose durable `updated_at` is within that many hours. Results order by durable assignment `updated_at` descending, then canonical address (machine, session_file) ascending as a deterministic tie-breaker. Lease renewals do not update durable `updated_at`, and therefore do not reorder discovery. A limit is applied after filtering and ordering.

## Presence leases and race safety

Presence is ephemeral and separate from durable assignment/summary metadata. Each open returns a server-generated opaque `lease_id`, monotonically increasing per-address `generation`, and server-clock `expires_at`. A successful open atomically supersedes any prior lease for that address, including an unexpired one. The initial lease duration is 90 seconds; publishers should renew every 30 seconds. The server's clock is authoritative for expiry. An expired lease is offline immediately, even if cleanup has not run.

Open body:

```json
{"address":{"machine":"laptop-a","session_file":"/home/alice/.pi/sessions/abc.json"},"activation_id":"runtime-uuid","expected_generation":7,"client_attempt_id":"request-uuid","activity":"idle","observed_at":"2026-12-31T01:00:00Z","location":{"cwd":"/home/alice/project","verified_locator":"mux-session-opaque"}}
```

`activation_id` is a client-generated stable ID for one running publisher instance. `client_attempt_id` is a unique request ID (UUIDs recommended), scoped by authenticated machine and exact address. Before opening, the publisher reads `/presence/generation`, which returns JSON `{"generation":7,"presence":...}` with the latest generation including closed and expired leases (zero if never acquired); `presence` is null when there is no live lease. It sends that value as `expected_generation`. Acquisition atomically compares this generation and increments it; a mismatch returns `409 stale_lease` (not generic `conflict`) without changing state. A retry after an ambiguous timeout MUST reuse the same request ID and body. The server records the request-to-result mapping durably and atomically with lease creation; it must not expire that deduplication record while a late retry could otherwise create a lease. Replaying a request returns the same lease ID, activation, generation, and the current expiry only while the lease remains current and unexpired. A replay never renews the lease; otherwise return typed `stale_lease` or `expired_lease`, never allocate or supersede. A fresh request ID with a fresh generation read is required to reacquire after expiry. `location` is optional live metadata: `cwd` and a coarse verified locator, neither part of canonical addressing. Publishers should omit unverifiable fields.

Renew/update body:

```json
{"lease_id":"opaque-server-value","activation_id":"runtime-uuid","generation":8,"sequence":1,"activity":"working","observed_at":"2026-12-31T01:00:30Z","location":{"cwd":"/home/alice/project","verified_locator":"mux-session-opaque"}}
```

Close body is `{"lease_id":"opaque-server-value","activation_id":"runtime-uuid","generation":8}`. PUT replaces activity/location and renews; DELETE closes conditionally and returns `204 No Content` on success.

`PUT` renews and replaces the complete current activity snapshot. The publisher assigns increasing positive `sequence` numbers per lease, including for heartbeats. Generations and sequence numbers must fit in signed 64-bit integers. For a current, unexpired lease, a sequence at or below the last accepted number is a successful no-op: it cannot replace activity or extend expiry. A timed-out request can arrive after a newer snapshot without undoing it. Activity is descriptive state (`working`, `idle`, `waiting`, `blocked`, `stopped`, `unknown`), not proof of liveness. Update timestamps and expiry use the server clock. Lease renewal does not change the durable assignment timestamp, alias, summary, or discovery ordering.

A lease update or close succeeds only when lease ID, activation ID, and generation match the currently active lease and the authenticated machine owns the address. An update/close for the current lease after its deadline returns `409 expired_lease`; one targeting a superseded lease returns `409 stale_lease`. Both change nothing. A successful open allocates `expected_generation + 1`, so a delayed request from an older process cannot resurrect or hide the newer instance. After expiry, an incumbent may reacquire with a new attempt ID only if the latest generation still equals the incumbent's prior generation. A superseded activation must stop publishing until a new explicit lifecycle activation. Clients must stop using the prior token after receiving a successful open.

Clean shutdown closes the current lease. Abrupt shutdown/network loss is represented by expiry. Reconnect opens a fresh lease with a full current snapshot. `register`, `lookup`, `annotate`, and `discover` do not renew leases. Offline records retain durable identity and summary; they do not retain a live activity claim. `last_seen_at` is the last server-observed successful open or renewal, not a client timestamp.

## Errors and retry behavior

Error body:

```json
{"error":"stale_lease","message":"presence lease is no longer current","retry_after_seconds":null}
```

| HTTP | `error` | Meaning / client behavior |
|---|---|---|
| 400 | `invalid_request` | Invalid JSON, missing fields, or non-absolute session path; do not retry unchanged |
| 401 | `unauthorized` | Missing/invalid credential; do not retry without fixing credentials |
| 403 | `forbidden` | Authenticated publisher does not own target machine; do not retry unchanged |
| 404 | `not_found` | Exact address or alias does not exist; do not create a substitute identity during lookup |
| 409 | `conflict`, `stale_lease`, or `expired_lease` | Durable uniqueness conflict, superseded lease, or elapsed lease deadline; superseded publishers stop; an expired incumbent may reacquire if the generation is unchanged |
| 501 | `unsupported` | Version/operation unsupported; do not retry unchanged |
| 503 | `unavailable` | Transient service/storage failure; bounded exponential backoff with jitter, honoring `Retry-After` |
| 500 | `internal` | Unexpected server failure; bounded retry only for idempotent requests |

Network timeout, TLS failure, and 5xx responses are explicit registry failures. Clients must not silently fall back to a local registry, because that would create divergent identities. Register and summary updates are retry-safe. An ambiguous presence `POST` retry uses the same `client_attempt_id`, generation, and body. A presence `PUT` retry uses the same lease ID, sequence, and body; a newer snapshot uses a higher sequence. Never restart a superseded activation after a `409 stale_lease`. Use bounded connection and total request deadlines. Do not retry authentication, validation, unsupported, or not-found errors.

## Rust types

`src/presence/protocol.rs` contains the shared Serde wire types and constants. They intentionally introduce no HTTP client or server dependency. Implementations must preserve the semantics above even if their internal persistence representation differs.
