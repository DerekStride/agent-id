# Deploy Agent ID presence

Run one `agent-id-server` and point each machine at it. The registry does not connect back to clients, Rex, or Herdr. Tailscale is optional: any route to the same HTTPS endpoint works.

## Enroll two machines

Choose stable machine names, such as `hearth` and `workbench`. These are lowercase labels, not DNS addresses. Changing a machine's hostname or connection route does not change its Agent ID addresses.

Generate a different random token file for each machine in a private directory. For example, run the following on each publishing machine, substituting your normal private config directory if `XDG_CONFIG_HOME` is set:

```sh
umask 077
mkdir -p "$HOME/.config/agent-id"
openssl rand -hex 32 > "$HOME/.config/agent-id/presence.token"
tr -d '\r\n' < "$HOME/.config/agent-id/presence.token" | openssl dgst -sha256
```

Keep the raw token only on the publishing machine. Put the corresponding digest in a private TOML file on the registry host:

```toml
[[machines]]
machine = "hearth"
token_sha256 = "<hearth token's 64-digit hex digest>"

[[machines]]
machine = "workbench"
token_sha256 = "<workbench token's 64-digit hex digest>"
```

Every enrolled publisher can read the fleet, including summaries and absolute session-file paths. It can write only for its own machine. Enroll only machines that should see this metadata. Restart the registry to reload credentials; to revoke a token, remove or replace its digest, then restart.

## Run the service

From the Agent ID checkout, install the standalone server with `cargo install --locked --path . --bin agent-id-server`. Then run:

```sh
umask 077
agent-id-server \
  --sqlite-path "$HOME/.local/share/agent-id/presence.sqlite3" \
  --credentials-file "$HOME/.config/agent-id/presence-publishers.toml"
```

Use a fresh server-local SQLite file, not a local Agent ID registry, shared SQLite file, or network mount. The standalone listener binds to `127.0.0.1:7348` by default and refuses non-loopback addresses. For remote access, forward an authenticated HTTPS connection through your reverse proxy to that listener. Preserve the `Authorization` header; don't log it, request bodies, or query strings that may contain session-file paths. Don't expose unused SQ or Agent Mail routes as part of this deployment. Use plaintext only for loopback tests.

On each publisher, merge this into `$XDG_CONFIG_HOME/agent-id/config.toml` (normally `$HOME/.config/agent-id/config.toml`). Use that publisher's machine name and local token path:

```toml
backend = "http"

[http]
url = "https://agents.example.net"
machine = "hearth"
credential_file = "presence.token"
```

Install `agent-id` and the companion extension on the publishing machines, then start fresh Pi or OMP sessions. To inspect the registry from either machine:

```sh
agent-id discover --json
agent-id discover --all --json
agent-id lookup AGENT_SLUG --json
```

The CLI rejects HTTP responses larger than 1 MiB rather than returning partial discovery. For a large registry, narrow discovery with `--limit`, `--recent`, or `--realm`.

## Acceptance check

1. Start a Pi or OMP session on each machine. From both hosts, including from inside a multiplexer, confirm that `discover --json` has both canonical addresses. Wait through a lease renewal while one is idle; it should remain live.
2. Close one harness normally. Confirm it disappears from default discovery and still resolves by alias. Restart it on the same session file and confirm the name and address are unchanged.
3. Abruptly terminate a **test** harness without running its shutdown hook. Confirm it drops out of default discovery within the 90-second lease duration after its last successful update. `discover --all --json` should retain it as offline with a last-seen time, not claim that it stopped.
4. Temporarily interrupt registry connectivity on one publisher. Confirm the other host still sees the reachable publishers, the disconnected publisher expires, and reconnect restores the publisher's current activity after a renewal. Change a registry network route without changing the machine IDs and confirm lookup addresses remain stable.

The registry URL, machine enrollment, and token distribution are operator configuration. Agent ID does not discover peers on the network or deliver Agent Mail to them.
