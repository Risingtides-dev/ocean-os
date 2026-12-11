# Ocean runtime operator guide

Status: extended configuration/API/troubleshooting reference. Start with the
current concise runbook in [`OPERATIONS.md`](OPERATIONS.md). This file contains
more detailed subsystem guidance accumulated over time; exact routes, fields,
model aliases, and deployment behavior remain subordinate to current typed
source, tracked scripts, and tests.

This guide is for operators running the `ocean-rs` Rust-native agent runtime and
its clients.

## Operating model

`ocean-daemon` is the runtime authority. It owns agent execution, sessions, request state, permission waiters, and event emission. Clients (`ocean-rs`, `ocean-tui`, GUI clients, curl) should treat the daemon as the source of truth and should not run a second agent loop.

`ocean-tui` is the active terminal workbench over this harness. Operators steer turns, inspect native sessions, edit/browse project files, use the graph and terminal dock, and handle approvals while the daemon keeps runtime authority.

Current crates in the operator path:

- `ocean-daemon` — local HTTP daemon, default bind `127.0.0.1:4780`.
- `ocean-agent` — in-process prompt/runtime facade used by the daemon.
- `ocean-cli` — command named `ocean-rs`; thin CLI client.
- `ocean-tui` — ratatui chat/session/files/editor/graph/terminal workbench.
- `ocean-core` — shared protocol types for health, prompts, requests, permissions, sessions, and events.

## Startup

Build in the repository, then start the absolute daemon binary from a neutral
working directory. Do not bypass the repository-cwd guard: an unbound fallback
turn must never inherit this checkout accidentally.

```bash
cargo build -p ocean-daemon
export OCEAN_DAEMON_BIN="$(pwd)/target/debug/ocean-daemon"
(cd "$HOME" && "$OCEAN_DAEMON_BIN")
```

The daemon logs a listening line similar to:

```text
ocean-daemon listening addr=127.0.0.1:4780
```

If another daemon is already bound to the same address, startup fails with `Address already in use`.

For a different bind address:

```bash
(cd "$HOME" && OCEAN_BIND=127.0.0.1:4781 "$OCEAN_DAEMON_BIN")
```

Keep `OCEAN_BIND` loopback-only unless the operator has explicitly approved remote exposure and a security layer. CORS is now restricted to a localhost whitelist by default (see [Trust boundary](#trust-boundary-permissions--cors)); the daemon should still be treated as local-only.

## Configuration

### Trust boundary: permissions & CORS

The daemon is a local trust boundary. Two env vars control how strict it is.
**Both default to the safe setting** — you only set them to loosen the daemon.

#### Permission approval modes

The daemon owns one persisted global approval mode, captured when each turn
starts. In the TUI, run `/permissions` and choose:

- **Manually approve** (`manual`) — pause for every known tool action.
- **Automatically approve** (`automatic`, the default) — run safe/read-only
  tools and pause for tools the runtime classifies as mutating or side-effecting.
- **Skip all approvals** (`skip_all`) — never pause, even for unsafe actions.

A mode is captured when a turn starts. If the TUI is already waiting on a
permission and the daemon confirms `skip_all`, the TUI authorizes only the
already-active request and releases its pending and later same-turn prompts
through the normal token-bound decision endpoint. That bridge authorization is
cleared when the request finishes and never applies to a new turn.

The call active lane is stricter and independent of that wrapper: every
`client_type: "call-voice"` turn uses the Voice harness profile, forces
`yolo: false`, and disables the complete tool registry. `OCEAN_YOLO=1` does not
loosen this posture, so a call answer cannot execute tools or raise a permission
request.

```bash
# Read the saved and effective mode.
curl -s http://127.0.0.1:4780/v1/settings/permissions
# {"ok":true,"persisted":null,"effective":"automatic"}

# Persist a choice for subsequent turns.
curl -s -X POST http://127.0.0.1:4780/v1/settings/permissions \
  -H 'content-type: application/json' -d '{"mode":"manual"}'
```

`persisted` is the saved choice (`null` before the first selection), `effective`
is what a new turn will use, and `env_override` appears when `OCEAN_YOLO` masks
the saved mode. Existing `yolo_pref=true/false` files migrate on read to
`skip_all`/`automatic`. The legacy `GET/POST /v1/settings/yolo` boolean adapter
remains available and writes the same underlying choice.

`OCEAN_YOLO=1` forces `skip_all`. `OCEAN_YOLO=0` prohibits `skip_all`, but keeps a
saved distinction between `manual` and `automatic`; a saved `skip_all` becomes
effectively `automatic`. The legacy `PromptRequest.yolo` wire flag is inert and
cannot escalate daemon authority.

Permission decisions remain bound to the submitting turn's `decision_token`
(OCEAN-185). A voice turn without a token is accepted only in effective
`skip_all` mode; otherwise the daemon rejects it up front rather than hanging on
a prompt the spoken interface cannot answer.

#### `OCEAN_ALLOWED_ORIGINS` — CORS whitelist (OCEAN-53)

The daemon previously reflected **any** browser origin (`Access-Control-Allow-Origin: *`),
letting any web page the operator visited drive the local daemon cross-origin.
It now only accepts:

- Loopback web origins on **any** port — `http(s)://localhost`, `http(s)://127.0.0.1`,
  `http(s)://[::1]` (covers `trunk serve` :8080, vite :5173, the surface proxy
  :8790, and the daemon itself).
- `chrome-extension://…` origins — the Ocean side-panel runs from a per-install extension id and already declares the daemon in its MV3 `host_permissions`.
- Tauri webview origins `tauri://localhost` and `https://tauri.localhost`.
- Anything listed in `OCEAN_ALLOWED_ORIGINS` (comma-separated, exact match,
  trailing slash optional) — e.g. a tunnel hostname for phone access.

```bash
# Add a tunnel/host origin for remote (e.g. phone-over-tunnel) access:
(cd "$HOME" && OCEAN_ALLOWED_ORIGINS="https://ocean.mytunnel.dev,https://app.example.com" \
  "$OCEAN_DAEMON_BIN")
```

The surface proxy and other native HTTP callers do not send a browser `Origin`. Direct browser, extension, and Tauri webview requests are origin-checked against the policy above.

#### Cross-site write guard

CORS alone cannot stop a browser "simple" request (no custom header; no body, `text/plain`, form, or multipart), because the browser sends it without a preflight and the handler runs before CORS has a say. So every daemon request whose method is not `GET`, `HEAD`, or `OPTIONS` also passes a guard that answers a fixed 403 with the operator lane's codes:

- a `Cookie` header → `{"ok":false,"code":"ambient_credential_rejected",…}`;
- an `Origin` or `Referer` that is present and not in the trusted set above (the same set, including `OCEAN_ALLOWED_ORIGINS`; the opaque `null` origin is refused) → `{"ok":false,"code":"foreign_origin_rejected",…}`.

A request with neither `Origin` nor `Referer` passes, exactly as on the operator lane, so `ocean`, `ocean-mcp`, the TUI, ACP, and `curl` are unaffected. Reads are not guarded. If a phone or tunnel page talks to the daemon directly rather than through the proxy, its origin must be in `OCEAN_ALLOWED_ORIGINS` for writes as well as for CORS.

**What this guard does not cover: the surface proxy.** The proxy rebuilds every upstream request without the browser's `Origin`, `Referer`, or `Cookie`. That is why the proxy keeps working — a compatibility fact — and it is also why this guard cannot see a cross-site write that is laundered THROUGH the proxy: it arrives here with no `Origin` and passes. With `OCEAN_SURFACE_AUTH=off` the proxy also upgrades `text/plain` bodies to JSON, which makes even the JSON routes reachable that way. The auth-off proxy path is covered only once ocean-surface #230 lands (it gates every non-GET under `/v1` and `/api` on `Origin`/`Referer` in auth-off mode). Until then, a web page can still drive daemon writes through an auth-off proxy on `:8790`; with proxy auth on, the page has no session to ride.

**Cookies.** No first-party client sends a cookie to the daemon. The proxy's own `ocean_session` and `ocean_device` cookies are `HttpOnly; SameSite=Strict` for the proxy's host, and every direct browser call to the daemon (loopback dev pages, the Tauri webview, the Chrome side panel) is a cross-origin `fetch`/`EventSource` in the default `same-origin` credentials mode, which never attaches cookies to a cross-origin request regardless of `SameSite`. The Surface UI never opts into `credentials: "include"`. A future client that does will be refused, on purpose.

**Open follow-up (not changed here).** Any loopback port and any `chrome-extension://` origin are trusted for writes, because that is what CORS already trusted. Narrowing it to known ports and a pinned extension id is a compatibility decision that is still owed (Rooms DoD 3.1).

#### Host allowlist (DNS rebinding) — `OCEAN_ALLOWED_HOSTS`

Origin checks cannot stop DNS rebinding: a page on `evil.example:4780` that re-resolves its name to `127.0.0.1` is same-origin with its own requests, so it can read responses — `GET /v1/fs/file` would return any file under `$HOME`. Every request, on every method, is therefore refused with a fixed-shape 421 that names the refused host and says what to do:

```json
{"ok":false,"code":"host_not_allowed","host":"mini.tailnet.ts.net:4780","hint":"add it to OCEAN_ALLOWED_HOSTS","error":"request Host `mini.tailnet.ts.net:4780` is not an address this daemon answers to"}
```

A request is answered only when its `Host` is one of:

- `localhost`, or any loopback IP literal (`127.0.0.1`, `[::1]` — the IPv6 companion listener), on any port;
- the IP literal of `OCEAN_BIND`, or ANY IP literal when `OCEAN_BIND` is unspecified (`0.0.0.0:4780`), since an IP literal cannot be rebound;
- the host of each `OCEAN_ALLOWED_ORIGINS` entry;
- an entry of `OCEAN_ALLOWED_HOSTS` (comma-separated). An entry may be a host name, `host:port`, `[ipv6]:port`, an IP literal, or a pasted daemon URL such as `http://mini.tailnet.ts.net:4780/`: the scheme and any path are stripped. An entry that still does not parse (a non-numeric port, userinfo, an empty host) fails daemon startup naming the entry, rather than being dropped and turning every request by that name into a 421.

At startup the daemon logs the effective allowlist once (`Host allowlist (DNS-rebinding guard)`): the bind address, the loopback set, the `OCEAN_ALLOWED_HOSTS` entries, the hosts derived from `OCEAN_ALLOWED_ORIGINS`, and `any_ip` (true only when bound unspecified).

The supervised daemon leaves `OCEAN_BIND` unset (loopback), so its clients — the CLI, MCP, TUI, the surface proxy's default `http://127.0.0.1:4780` upstream, the Tauri webview, and the side panel — are unaffected. A daemon reached by NAME from another machine needs that name here, for example the MagicDNS name of an approved tailnet bind (bind the tailnet IP, never `0.0.0.0` — see [Security concern](#security-concern) below):

```bash
(cd "$HOME" && OCEAN_BIND=100.64.0.7:4780 OCEAN_ALLOWED_HOSTS="mini.tailnet.ts.net" "$OCEAN_DAEMON_BIN")
```

The tailnet IP itself needs no entry, since it is the bind address. The same applies to the Buddy development build, which dials `risings-mac-mini.local`: that name must be listed.

A loopback-bound daemon that is exposed through `tailscale serve`, socat, or any other forwarder, and reached by a non-loopback IP or name, gets 421 until that host is in `OCEAN_ALLOWED_HOSTS` whenever the forwarder keeps the client's `Host` (a TCP forwarder such as socat always does).

A literal `null` entry in `OCEAN_ALLOWED_ORIGINS` or `OCEAN_OPERATOR_ALLOWED_ORIGINS` is dropped at parse time; the opaque origin is never trusted.

### Daemon URL for clients

Clients default to `http://127.0.0.1:4780`.

Override with either:

```bash
OCEAN_DAEMON_URL=http://127.0.0.1:4781 cargo run -p ocean-cli -- health
```

or:

```bash
cargo run -p ocean-cli -- --url http://127.0.0.1:4781 health
```

### Model selection

The daemon resolves model selection in this order (`resolve_model_selection` in `crates/ocean-providers/src/lib.rs`):

1. `OCEAN_MODEL` — the explicit choice. The persisted last-used selection is injected here on startup, so a machine that has picked a model before carries it forward as `OCEAN_MODEL`.
2. `OCEAN_DEFAULT_MODEL` — a cold-machine fallback for a box that has never selected anything.
3. **Error.** There is **no** hardcoded default model. With neither variable set (and no persisted selection), the daemon returns `ProviderConfigError::NoModelSelected`:

   > `no model selected — set OCEAN_MODEL or pick one via POST /v1/model (the daemon never defaults to a model for you)`

So a cold start with no model anywhere fails fast rather than silently picking one. Set `OCEAN_MODEL`, or pick a model via `POST /v1/model` (which persists the selection so it flows back in as `OCEAN_MODEL` next time).

Do not copy the model inventory into operational docs: it changes independently of this guide. `ocean-providers::known_models` and `resolve_model_selection` are authoritative, and clients should use the daemon's model catalog/readiness routes. Unknown model IDs use the OpenAI-compatible provider only when `OCEAN_OPENAI_BASE_URL` is set; otherwise they are rejected.

Historical note: earlier audits found `deepseek-v4-flash` falling through to the generic OpenAI-compatible path, and stale Pi-era model environment could shadow the operator's intended model. Ocean now keys off `OCEAN_MODEL` only, and maps `deepseek-v4-pro` explicitly so V4 Pro does not silently become Flash.

### API keys

For DeepSeek models, the daemon looks for a credential in this order (`credential_env_names` in `crates/ocean-providers/src/lib.rs`):

1. `OCEAN_DEEPSEEK_API_KEY` (preferred)
2. `DEEPSEEK_API_KEY`
3. The Ocean auth file, resolved as `$OCEAN_CONFIG_DIR/auth.json` → `$XDG_CONFIG_HOME/ocean-rs/auth.json` → `$HOME/.config/ocean-rs/auth.json`. The DeepSeek key is read at JSON pointer `/providers/deepseek/api_key`, falling back to `/deepseek/api_key` then `/deepseek/key`. (There is no `~/.pi/agent/auth.json` — that path is never used.)

The same `OCEAN_`-prefixed-first precedence holds for the other providers:

- OpenAI / OpenAI-compatible: `OCEAN_OPENAI_API_KEY` → `OPENAI_API_KEY`
- Anthropic: `OCEAN_ANTHROPIC_API_KEY` → `ANTHROPIC_API_KEY`
- MiniMax: `OCEAN_MINIMAX_API_KEY` → `MINIMAX_API_KEY`
- Kimi / Moonshot: `OCEAN_MOONSHOT_API_KEY` → `MOONSHOT_API_KEY` → `KIMI_API_KEY`
- Google / Gemini: `OCEAN_GOOGLE_API_KEY` → `GOOGLE_API_KEY` → `GEMINI_API_KEY`
- OpenAI Codex: no env API key — uses the OAuth token from the `openai-codex` block of the auth file

The current health endpoint reports daemon availability and backend name; it does not fully prove provider credential readiness. Run a prompt smoke test before declaring the runtime healthy.

### Session/config directory

`ocean-agent` chooses its config directory from:

1. `OCEAN_CONFIG_DIR`
2. `$XDG_CONFIG_HOME/ocean-rs`
3. `$HOME/.config/ocean-rs`
4. fallback `.ocean-rs`

Sessions are currently JSON-backed. Same-session load, run, and save is serialized by a per-session execution lock; different sessions can run concurrently.

Two additional SQLite databases live alongside sessions and the config dir:

- `rooms.db` — persistent room store (`SqliteRoomStore`). Survives daemon restarts; override the full path with `OCEAN_DB_PATH`.
- `titles.db` — Longhouse title/escrow registry (firekeeper titles, recall tallies). Survives daemon restarts; override the full path with `OCEAN_TITLES_DB_PATH`.

#### Reading `rooms.db`'s durability settings

Every production open of `rooms.db` applies one named set of PRAGMAs
(`apply_durability_pragmas` in `crates/ocean-store/src/lib.rs`): WAL journaling,
`synchronous = NORMAL` (see the durability trade below), a 5-second busy timeout
so a second writer waits for the lock instead of failing `SQLITE_BUSY`, and
foreign keys.
Writes are serialized in-process by the `Mutex` the daemon holds the store
behind; the busy timeout is what bounds a writer on a SECOND connection.

You do not need `sqlite3` to check any of this. The daemon reads the settings
back off the live connection at startup and logs them on the
`persistent rooms store ready` line:

```
INFO persistent rooms store ready path=/Users/you/.config/ocean-rs/rooms.db
     journal_mode=wal synchronous=normal busy_timeout_ms=5000 foreign_keys=true
```

`journal_mode=delete` or `busy_timeout_ms=0` on that line means the store is
running without the durability posture above. A
`persistent rooms store ready; durability settings unreadable` warn line means
the store opened but the read-back query failed — the daemon does not refuse to
boot over an unreadable diagnostic, so treat that line as the settings being
unknown, not as them being wrong.

**What `synchronous = NORMAL` costs, stated plainly.** A crash of the daemon
process loses nothing that was committed. An **OS crash or power cut** can lose
the most recently committed transactions — including a room message the daemon
already acknowledged to a client. Nothing replays those. The room outbox is not
a redo log for this: it holds locally-authored *federated* events that are still
unconfirmed, it retries the ones that survived the crash, and an ordinary local
room message never gets an outbox row at all. What NORMAL still guarantees is
that a lost transaction is lost **whole** — the database is never left torn or
corrupt, and a partially applied write is not an outcome.

If you are running Ocean on hardware where an unclean power loss is a realistic
operational event and losing the last few seconds of room history is not
acceptable, that is the case for `synchronous = FULL`, which fsyncs on every
commit at a per-write cost. Raise it as a change to
`apply_durability_pragmas`; do not set it by hand on a live database, since the
next `open()` reapplies the crate's value and the startup log would then
disagree with what you set.

### Operator lane (`X-Ocean-Operator`)

Every room mutation that mints authority — authorizing, suspending, or
revoking an agent; writing a profile; granting, suspending, or revoking a
folder; retiring a placeholder participant — runs on the operator lane. The
daemon reads the credential from the `X-Ocean-Operator` header and from
nowhere else (never a cookie, query string, or body), compares it to the
owner-only `operator.key` file in the config directory (created on first
start), and answers 503 `operator_credential_missing` when either the file or
the header is absent, 403 for an invalid value, a request that also carries a
cookie (`ambient_credential_rejected`), or a browser origin not listed in
`OCEAN_OPERATOR_ALLOWED_ORIGINS` (comma-separated origins; the surface proxy
on `:8790` is the usual entry). Clients never hold the key in a browser: the
proxy or the desktop shell injects it. Reads (`inspect`, `profile`,
`resources`, agent listings) are credential-free by design.

### Federated-room Bedrock bridge

Federation configuration is resolved once at daemon startup. An explicit
process environment wins as a pair: if either federation variable is present,
the daemon never falls back to disk and an incomplete pair is invalid. When
both are absent, the daemon reads
`${OCEAN_CONFIG_DIR:-~/.config/ocean-rs}/federation.env`. That file must be a
same-owner, non-symlink regular file at exactly `0600`, no larger than 16 KiB,
and contain exactly one `OCEAN_FEDERATION_URL=...` line plus one
`OCEAN_FEDERATION_OWNER_TOKEN=...` line. Any other entry, duplicate, custody
failure, invalid origin, or invalid token refuses the whole file. Runtime
diagnostics report only that private configuration was invalid; key names and
values never enter logs. The supervised launcher uses the same file as its
fallback immediately before exec and never calls `launchctl setenv`.

Set `OCEAN_FEDERATION_URL` to the Bedrock **origin only** (for example
`https://bedrock.example.com` or trusted-loopback diagnostics such as
`http://127.0.0.1:8787`). The daemon rejects userinfo, paths, query strings,
fragments, non-HTTPS remote origins, and redirects. A loopback origin still
federates, but a minted invite carries no `onboard_url` on it: that address
means this machine, not the invitee's. Loopback is the only base suppressed —
any other origin composes a link, so a LAN-only Bedrock hands out a link that
resolves only for an invitee already on that LAN. Each room bearer remains in
owner-only `rooms.db`; requests use the Authorization header and never a query
token. Missing or invalid configuration moves every credentialed, non-revoked
room to `recovering` instead of leaving stale `live` chrome.

Set daemon-only `OCEAN_FEDERATION_OWNER_TOKEN` when this daemon may bootstrap
an existing Local room as its Bedrock owner and mint invites. The value is read
once at startup, never accepted from a surface request, and after registration
is retained only in owner-only `rooms.db`. Missing owner token disables Local
bootstrap only; existing credentialed rooms and invite redemption still work.

At startup, the AppState-owned federation supervisor enumerates durable room
credentials and starts one cancellable task tree per room. The receiver
reconnects the Bedrock room SSE from the persisted cursor, commits the roster
before the first event, and treats ordered SSE as the **only** confirmation
rail: a ledger POST `201` does not append a transcript row or remove outbox
state. The sender scans durable Pending rows periodically (Notify only reduces
latency), posts one row at a time, and suppresses immediate reposts while the
same connection awaits SSE confirmation. Restart safely retries the exact
producer tuple. Existing rooms start before a background recovery worker
replays every durable pending-redemption triple once per boot with at most four
network exchanges in flight; terminal redeem 403 or self-join 401/403 removes
the triple, while retryable failures retain it.

Operator-visible access states are `connecting`, `recovering`, `live`, and
`revoked` for credentialed rooms (`local` for unfederated rooms). Presence
follows the authenticated SSE lease: during healthy catch-up, the local human
and locally-bound owned agents remain Live even while the state label is
`recovering`; disconnect/resync/auth failure downgrades all projected members
to Unavailable in the same access commit/wake. A room-level revoke closes new
sender admission, fails local Pending rows, persists `revoked` last, emits one
access wake, and stops retries. A Local message keeps the existing immediate
201 transcript/trigger path. Once a room credential is installed, human posts
and bound-agent replies return/enter a 202 Pending outbox only; browser author
claims are ignored, and only ordered SSE appends the confirmed transcript.
Confirmed mentions dispatch only under local policy with positive current User
evidence and a current safe locally-owned Agent roster member plus private
member→folder-agent binding. Claims commit before
nonblocking local dispatch, so replay is at-most-once; federated auto-convene
and failure rows never create divergent unconfirmed transcript entries.

The daemon exposes owner invite creation, restart-safe idempotent redemption,
and safe local-agent registration under `/v1/rooms/persistent`. Invite success
is the only response that carries an invite code. Bearers cross only in
Bedrock-bound daemon requests (Authorization or the durable redeem exchange),
and deterministic registration keys cross only in the Bedrock agent batch.
Neither enters a surface request, projection, transcript, log, or error; local
paths, tools, provider credentials, and permission posture never cross Bedrock.

Room attachment BYTES live in `room-attachments/` beside `rooms.db` — one
subdirectory per room, named by a one-way hash of the room key — so
`OCEAN_DB_PATH` moves a room's metadata and its files together.

#### Room retention and maintenance

Neither `rooms.db` nor the blob tree shrinks on its own. A transcript row is
written and never removed, and a blob is removed only when somebody deletes the
row naming it, so a long-lived daemon grows monotonically. Two sweeps run on one
loop every **6 hours** to bound that, and both report to the `room_maintenance`
card on `GET /health`:

- **Transcript retention** cuts rooms that have been CLOSED longer than
  `OCEAN_ROOM_RETENTION_DAYS`. It removes the transcript, the attachment rows
  and their bytes, the read cursors, and the room's federation dedup index, in
  one transaction per room. The `rooms` row itself STAYS, so a cut room still
  answers `closed: true` on `/snapshot` — frozen and empty — rather than 404ing
  as one that never existed.
- **Attachment orphan GC** unlinks blob bytes no `room_attachments` row claims:
  the residue of an upload that fsynced its bytes and then failed to commit its
  row, `.tmp` files from a crash mid-upload, and whole directories belonging to
  no room the store knows. Anything modified within the last **hour** is left
  alone — that grace is what stops the sweep racing an upload in progress.

`OCEAN_ROOM_RETENTION_DAYS` is read ONCE at startup, so the window a sweep
applies is always the one `/health` reports; changing it needs a restart.

- **Unset or `0` means NEVER, and that is the default.** A transcript cut is
  unrecoverable, so retention is opt-in: upgrading the daemon must not start
  deleting history nobody asked it to delete.
- Anything that is not a non-negative integer — a typo, a `30d`, a negative —
  also means never, with a warning at startup. The one safe direction to fail
  on a knob that deletes transcripts is "keep everything"; a mis-parse must
  never become a SHORTER window than the operator wrote.
- If you want a window, **90 days** is the number to reach for unless you have
  a reason for another: it outlasts any review or incident cycle that would
  send somebody back to a finished room's history, and it still puts a closed
  room's rows out of the store inside the same quarter it was closed. Set it
  in the daemon's own environment (`OCEAN_ROOM_RETENTION_DAYS=90`) and confirm
  it on `/health` — `retention_days` on the card is the daemon's own word for
  what it will act on.

Retention never touches an OPEN room, at any age: the window is measured from
the close, so a room that has been running for years is not eligible until
somebody closes it with `POST /v1/rooms/persistent/{key}/close`. A room that
has already been cut stops being eligible too: eligibility asks whether a cut
would still remove something, so an archive of emptied rooms is not re-swept
forever and `rooms_cut` never counts an empty no-op.

Closing a federated room also stops its federation task, and the store refuses
confirmed Bedrock events for a closed room outright. Both halves are deliberate:
the store's refusal is what makes the invariant true under a slow or restarted
supervisor, and stopping the task is what keeps that refusal from becoming a
reconnect loop. Nothing is sent to Bedrock — the room's credential and outbox
are untouched — so a closed room can still be inspected upstream; it simply
stops accepting new transcript rows locally.

`POST /v1/rooms/maintenance/run` runs both sweeps immediately under operator
authentication and answers with the same card, which is the fast way to confirm
a newly set window does what you expect without waiting out the interval.

The `room_maintenance` card on `GET /health` carries the configuration
(`interval_secs`, `retention_days`, `orphan_grace_secs`) as well as the last
run's `last_run_at`, `last_run_ms`, `runs_total`, counts (`rooms_cut`,
`messages_removed`, `attachment_rows_removed`, `cursors_removed`,
`federated_index_rows_removed`, `orphan_files_removed`, `orphan_dirs_removed`),
`bytes_reclaimed`, `blobs_unlink_failed`, and `last_error` (`null` when the last
sweep was clean). `bytes_reclaimed` counts a blob only once its file is actually
gone, so a nonzero `blobs_unlink_failed` beside a reclaim figure short of what
was cut is the signature of a blob tree the daemon can read but not write — the
one failure here that is otherwise invisible, since the rows commit and every
other count looks healthy while disk never comes back. The
configuration is on the card deliberately: `rooms_cut: 0` on its own cannot tell
you whether retention swept and found nothing or was never turned on, and those
two have opposite remedies.

## Common commands

### CLI help

```bash
cargo run -p ocean-cli -- --help
```

The binary command name is `ocean-rs` and supports:

```text
ocean-rs health
ocean-rs prompt [--yolo] [--max-turns N] <prompt...>
ocean-rs sessions
```

When running from Cargo, include the Cargo separator before CLI args:

```bash
cargo run -p ocean-cli -- health
```

### Health

```bash
cargo run -p ocean-cli -- health
curl http://127.0.0.1:4780/health
```

Expected shape:

```text
ok ocean-daemon backend=<backend-name>
```

HTTP JSON includes:

```json
{"ok":true,"service":"ocean-daemon","version":"...","backend":"..."}
```

### Prompt smoke test

```bash
cargo run -p ocean-cli -- prompt "Reply exactly: OCEAN_OK"
```

A healthy prompt path should return assistant text plus a stderr footer like:

```text
[ocean-rs: ok=true wall=<ms>ms rss=daemon]
```

CLI exit-code behavior (fixed, OCEAN-189): the CLI now exits non-zero when the daemon returns `ok=false` (stdout is still printed first, so output isn't lost). The footer also reports per-turn token usage.

### Health & readiness — which probe to use

The daemon exposes two distinct health endpoints with different meanings.
Both are at the **root**, not under `/v1` — `GET /v1/health` does **not**
exist, so a 404 there means "wrong path", not "daemon down". Verified against
the `health` and `ready` route handlers in `crates/ocean-daemon/src/main.rs`.

**`GET /health` — liveness (process is up and serving HTTP).**

- **Always returns HTTP 200** as long as the process is accepting connections.
  The body's `ok` field is hardcoded `true`; it does **not** reflect provider
  state.
- Body: `{"ok":true,"service":"ocean-daemon","version":"<v>","backend":"<name>","persist_failures_total":<n>}`.
  `persist_failures_total` mirrors `ocean_persist_failures_total` in `GET /metrics` — it is the count of dropped call-transcript writes since daemon start. `0` is healthy; a non-zero value means the SQLite room store is silently losing writes.
- The body also carries a `rooms` object: the room and federation metrics (rooms by access state, outbox depth and oldest-item age, federation SSE reconnects and lag, redemption failures, admission refusals, store lock wait, federated actor substitutions), including the per-room `rooms[]` list that the `ocean_room_*` Prometheus families in `GET /metrics` cannot carry because a room id may not be a fixed-cardinality label. Room-derived numbers are sampled without blocking the probe: `rooms.sampled: false` means the store lock was busy and the numbers beside it are the previous sample, aged by `rooms.sample_age_ms`. `rooms[].outbox_oldest_age_seconds` is measured from this daemon process's first sighting of the row (the `outbox` table stores no timestamp), so it restarts at zero when the daemon does.
- Says nothing about whether a provider/credential is configured. A daemon with
  no API key still answers `/health` with 200.

```bash
curl -fsS http://127.0.0.1:4780/health
```

**`GET /ready` — readiness (a provider/model is wired up to execute turns).**

- Calls `runtime.provider_readiness()` and serializes the result. **It also
  always returns HTTP 200** — readiness is carried in the JSON **body**, not the
  HTTP status code. There is no 500 on "not ready".
- Body when ready:
  `{"ok":true,"provider":"<id>","model":"<m>","base_url_host":"<host>","credential_present":true,...}`.
- Body when **not** ready (e.g. no credential for a provider that needs one):
  `{"ok":false,...,"credential_present":false,"error":{"code":"MISSING_CREDENTIAL",...}}` —
  still HTTP 200.
- Therefore an ops probe must inspect the **`ok` field of the body**, not the
  status code, to detect a dead-provider daemon:

```bash
# "ready" only if the body says ok:true — a 200 alone is not enough.
curl -fsS http://127.0.0.1:4780/ready | jq -e '.ok == true' >/dev/null
```

**Which to use where:**

| Check | Endpoint | What "pass" means |
|---|---|---|
| launchd `KeepAlive` (restart-on-death) | `GET /health` | process is alive |
| External readiness / monitoring probe (page on dead provider) | `GET /ready` + assert body `ok:true` | can actually run a turn |

**Tradeoff and recommendation:**

- The launchd job (`dev.risingtides.ocean-daemon`) should key its `KeepAlive` /
  liveness restart on **`/health`**. Restart only when the process is truly
  gone. Wiring `KeepAlive` to `/ready` would restart-thrash the daemon on a
  transient or operator-pending provider issue (e.g. key not yet set), which
  fixes nothing — the credential is still missing after the restart.
- The cost of `/health`-only KeepAlive is that a daemon with a dead/unconfigured
  provider stays "up" and unrestarted. Cover that gap with a **separate external
  readiness probe** that hits `/ready`, asserts body `ok:true`, and **alerts**
  (does not auto-restart). Give that probe a sane timeout (a few seconds) and
  do not let it drive process restarts.
- Liveness restarts processes; readiness alerts humans. Keep them on different
  endpoints.

Restart the launchd-supervised daemon (a restart drops any in-flight session,
so only restart when intended, not to clear a transient `/ready` blip):

```bash
launchctl kickstart -k gui/$(id -u)/dev.risingtides.ocean-daemon
```

### Graceful shutdown

The daemon traps `SIGTERM` and `SIGINT` (Ctrl-C) and **drains in-flight work**
before exiting, in two stages, instead of dropping it mid-stream:

1. **Open HTTP connections** are drained by axum's `with_graceful_shutdown`.
2. **Detached turn tasks.** A turn submitted via `POST /v1/requests` runs in a
   background task — the HTTP call returns immediately while the turn keeps
   running. After connections drain, the daemon waits for these registered turn
   tasks to finish before exiting (it does **not** abort them).

The wait in stage 2 is bounded by `OCEAN_SHUTDOWN_GRACE_SECS` (default **20s**;
set `0` to skip waiting). If the budget elapses with turns still running, the
daemon logs a warning and exits anyway, so a stuck turn can't hang shutdown.

#### `OCEAN_MAX_CONCURRENT_TURNS` — concurrent-turn ceiling (OCEAN-304)

The daemon limits how many agent turns can run simultaneously via a bounded semaphore. When the pool is full, `POST /v1/agent/turns` returns HTTP 429. The lower-level `POST /v1/requests` compatibility route returns its normal HTTP 200 envelope with `ok:false`; neither route queues the turn. Default: **24**. Set `OCEAN_MAX_CONCURRENT_TURNS` to a positive integer to override; a `0` or non-numeric value falls back to the default rather than shutting off intake.

```bash
(cd "$HOME" && OCEAN_MAX_CONCURRENT_TURNS=8 "$OCEAN_DAEMON_BIN")
```

This ceiling is high enough that normal multi-room / multi-client use never trips it; it exists to bound burst or runaway-loop fan-out before it exhausts provider quota or host memory.

Both clients depend on this daemon, so prefer signal-based stops: `launchctl
kickstart -k` (sends `SIGTERM`) or Ctrl-C in the foreground. Avoid `kill -9` /
`SIGKILL`, which still hard-kills the process and aborts whatever turn is in
flight. Note that a long SSE event stream or a running turn will delay exit
until it finishes, disconnects, or the grace budget elapses.

> Known limitation: turns spawned by the room auto-convene path (an `@mention`
> reply) are registered in the request registry but currently do not attach
> their task handle, so stage 2 does not wait on them. The primary
> `POST /v1/requests` turn path is fully drained. (OCEAN-184)

### Sessions

```bash
cargo run -p ocean-cli -- sessions
curl http://127.0.0.1:4780/v1/sessions
```

### TUI steering client

Default coding-agent workspace:

```bash
cargo run -p ocean-tui
```

Default launch opens the sole Ocean terminal workbench. The left rail resumes
UUID-backed daemon sessions natively; it never launches another TUI inside the
terminal dock. The former Track-0 room cockpit, `--legacy` escape hatch, and
`ocean-tui mesh` parity surface have been removed.

Primary controls:

- `Enter` — submit the chat composer or resume the selected session
- `Ctrl-J` — insert a composer newline
- `Ctrl-R` — search prompt history
- `Ctrl-O` — expand/collapse tool drawers
- `Ctrl-Y` / `Ctrl-N` — allow/deny a pending permission request
- `Tab` — complete an active slash/file picker, otherwise cycle focus
- bottom navigation buttons — sessions, chat, editor, graph, terminal, files
- `/new` — start a fresh daemon session in the active project
- `/models`, `/thinking`, `/login`, `/settings` — runtime controls

Bare `/login` separates **Agent models** from **Voice models**. Agent rows keep
their existing OAuth/API-key behavior. Voice keys are entered in the same masked
popup but persist independently: xAI STT/TTS uses the `xai` auth block (or
`XAI_API_KEY`), while OpenAI Realtime uses `openai-realtime` (or
`OCEAN_OPENAI_REALTIME_API_KEY` / `OPENAI_REALTIME_API_KEY`). Realtime voice
does not inherit the agent `openai` API key or Codex OAuth. Embedding choices
are not advertised here until Ocean has a live typed embedding consumer; shared
semantic search remains owned by ocean-bedrock.

Launch targeting:

```bash
cargo run -p ocean-tui -- --project /path/to/repo
cargo run -p ocean-tui -- --project /path/to/repo --session <uuid-or-prefix>
```


`--session` resolves persisted Ocean sessions and binds their transcript/event
stream directly in the workbench. Without it, startup opens the centered chooser
for a new session, explicit resume, blank editor, or graph; it never auto-resumes.
`/new` explicitly starts clean after entering the workbench.


## HTTP API quick reference

Full daemon route table, read from `crates/ocean-daemon/src/main.rs` (the
`Router::route()` calls). The daemon's route-contract test keeps this table and
`GET /` discovery in exact parity with the assembled router:

```bash
cargo test -p ocean-daemon router_contract -- --nocapture
```

Grouped by concern:

```text
# Liveness / observability
GET    /                                  root banner (JSON route list)
GET    /health                            liveness check
GET    /ready                             readiness (model/credentials wired)
GET    /metrics                           Prometheus text (v0.0.4); Content-Type: text/plain; version=0.0.4

# Identity (Rooms S0)
GET    /v1/identity                       who this daemon says its human is — {ok, member_id|null, display_name|null, source: "member.toml"|"env"|"unset"} from <config_dir>/member.toml (member_id = "...", optional display_name = "..."; the dir that holds operator.key and rooms.db) then OCEAN_MEMBER_ID; null when neither is set and NEVER the process user; credential-free; read per request, so writing the file needs no restart. Same file and same rules as ocean-mcp, so a terminal and the desktop app on one box are one person
GET    /v1/host                           load, memory and swap of the daemon's own box — {ok, available, hostname, cores, load1, load5, load15, mem_total_kb, mem_available_kb, swap_total_kb, swap_free_kb} read from /proc at request time (every number null and available=false where there is no /proc). Credential-free; the TUI FLOW rail draws it

# Coding plans (web identity M3) — every route needs X-Ocean-Operator; a Cookie or foreign Origin is refused
GET    /v1/auth/providers                 Claude/Codex OAuth status {providers:[{provider, label, kind, status: signed_in|expired|signed_out|unknown, source: auth_file|env|codex_cli|null, expires_at_ms, login}]}; never a token
POST   /v1/auth/providers/{provider}/login  start a browser login (claude|codex) → 202 {attempt_id, authorize_url, same_machine_required: true}; replaces a pending attempt; 409 login_unavailable when the callback port cannot bind
GET    /v1/auth/providers/{provider}/login/{attempt_id}  poll → {state: pending|succeeded|failed|cancelled, error?}; the flow times out as failed after 300s
DELETE /v1/auth/providers/{provider}/login/{attempt_id}  cancel a pending attempt and release its callback port
POST   /v1/auth/providers/{provider}/logout  remove the provider's auth-file block (other blocks preserved) → {removed}

# Agent product API (session-scoped — first-party surfaces)
POST   /v1/agent/turns                    submit a turn { prompt, cwd, session_id, ... }
POST   /v1/agent/voice                    submit a voice turn (transcribed prompt; voice surface)
GET    /v1/agent/events                   SSE stream; ?session_id=<id> scopes to one session
POST   /v1/agent/canvas/fulfill           Slack canvas bridge posts a fulfilled read/list/create result {session_id, op, result}
GET    /v1/agent/canvas/fulfill           query a stored canvas fulfillment ?session_id=&canvas_id=
POST   /v1/agent/sessions                 create a session before the first turn
GET    /v1/agent/sessions                 list agent sessions
GET    /v1/agent/sessions/{id}            agent session detail
GET    /v1/agent/sessions/{id}/config     session config: model/provider, permission projection, model_source
PATCH  /v1/agent/sessions/{id}/config     repin the session's model { model } (catalog-validated; emits session_config_changed)
GET    /v1/agent/history/search            bounded persisted display-transcript search (?q=<query>&limit=<1..50>, default 20)
POST   /v1/agent/sessions/{id}/messages   append an out-of-turn user message to an existing session

# Voice surface support
POST   /v1/voice/realtime/client-secret   mint an ephemeral OpenAI Realtime client secret
POST   /v1/voice/stt                      transcribe audio through xAI speech-to-text
POST   /v1/voice/tts                      synthesize speech through xAI text-to-speech

# Ocean Buddy (typed attachment ingress; native iPhone/watchOS voice reuses the Realtime secret route above)
POST   /v1/ocean-buddy/events              accept a mocked attached lifecycle event and return a Watch result card

The Realtime secret request defaults to conversation when `purpose` is omitted.
A conversation bound by daemon-owned session `workspace_root`/`cwd` to a registered project or
live linked worktree receives `render_component`, `write_handoff`, and bounded
read-only `list_workspace` / `read_workspace_file` tools. The normalized secret
response includes that canonical `workspace_root` so Surface can freeze tool
fulfillment to the exact daemon-authorized root. Session-less, unknown-session,
and project-less conversations retain render + handoff only. Conversation roots
are never accepted from the browser or model.

The additive Voice Planner request is:

```json
{"purpose":"planner","planner_context":{"project_id":"<uuid>","workspace_root":"/canonical/project-or-worktree"}}
```

The daemon resolves the registered project, canonicalizes the main root and live
Git worktrees, and advertises bounded workspace reads plus one closed
`propose_handoff` tool. The proposal tool is non-executing. Only a human click in
Surface crosses the mutation boundary: both flows create through
`POST /v1/agent/sessions`; Create draft then appends `kind: "planner_handoff"`
through the existing messages route, while Create & start submits exactly one
normal `POST /v1/agent/turns` with a fresh decision token. Planner minting itself
creates no session, message, turn, or filesystem change.

# Legacy / debug prompt + request API
GET    /v1/events                         global SSE stream (debug/legacy)
POST   /v1/prompt                         synchronous one-shot prompt

# Observatory (read-only, scoped observer token required)
GET    /v1/observatory/snapshot           consistent projection at a watermark cursor (nodes, edges, attention, instance ids); ?detail=summary (default) or full — full is reserved and currently returns the summary shape, anything else is 400 invalid_detail
GET    /v1/observatory/events             SSE live tail with durable resume (Last-Event-ID or ?after=), reset/gap frames, 3s keepalive; ?scope=summary only (default) — any other value, including the reserved content, is a single `event: error` frame with invalid_scope
GET    /v1/observatory/replay             ascending bounded JSON event pages (?after=<cursor>&through=&limit=&filter=), 410 on retention-crossed ranges

# Extensions (Stage A §15). Reads are credential-free, never execute package code, and carry the cached runtime summary; a 503 extension_state_busy is retryable. Every mutation needs X-Ocean-Operator (503 when the key or header is absent, 403 for invalid/cookie/foreign-origin authority), names expected_state_revision, and answers the common envelope: pre-commit {ok:false, mutation:{operation_id, committed:false, state_revision}, error:{code, message}}; committed {ok:true, mutation:{operation_id, committed:true, state_revision, id, digest, effective, reconciliation: complete|pending|blocked, reap: not_required|complete|pending}} at 200 when reconciliation is complete and nothing is left to reap, else 202 (the commit stands — reinspect, never retry); 500 committed registry_recovery_required when roll-forward failed (restart to recover); 500 outcome_unknown with committed:null if the mutation task died (reinspect by revision before anything else). Bodies must be Content-Type: application/json (415 unsupported_media_type), checked after the credential
GET    /v1/extensions                     every extension with registry state: {state_revision, extensions:[{extension, runtime}]} (?project_id=<registered-uuid>)
POST   /v1/extensions/install             {expected_state_revision, source:{kind:"local-path", path:"/absolute"} | {kind:"git", url:"https://<public-host>[:443]/<path>[.git]", revision:"<exact 40- or 64-hex commit id>"}} — quarantined acquisition outside the state lock, then journaled publication; grants and starts nothing. A Git source is fetched by host git ≥ 2.37 (fixed paths only) with a stripped environment, one public-only DNS resolution, and one http.curloptResolve-pinned connection per attempt (no redirects, credentials, proxies, submodules, LFS/filters, symlinks, or checkout), under a 60 s deadline and a 512 MiB scratch ceiling. Git refusals: 400 invalid_git_source | git_host_not_public | git_revision_mismatch | git_tree_unsupported | git_acquisition_limit, 502 git_resolution_failed | git_fetch_failed, 504 git_acquisition_timeout, 501 git_connection_pinning_unavailable (no pinnable git here; there is no unpinned fallback), 500 git_process_cleanup_failed
DELETE /v1/extensions/{id}                {expected_state_revision, purge_state:false} — only when every scope is disabled and the service is reaped (else 409 extension_active; 409 reconciliation_in_progress with retryable:true while a supervisor pass is in flight); revokes install, trust, acknowledgement, bindings, enablement
GET    /v1/extensions/{id}/inspect        installed/trusted/enabled projection plus cached runtime summary (?project_id=<registered-uuid>)
GET    /v1/extensions/{id}/doctor         static state/digest/manifest/trust diagnostics plus cached runtime summary (?project_id=<registered-uuid>)
GET    /v1/extensions/{id}/status         supervisor's cached runtime projection only {id, probe_run:false, services:[…]}; starts and probes nothing
POST   /v1/extensions/{id}/trust          {expected_state_revision, digest, capabilities, service_grants:[{service_id, native_process_ack:true, secret_bindings}], confirm_grant_diff:null|"sha256:…"} — without confirmation a 200 preview {applied:false, committed:false, preview:{added, removed, native_authority_notice, confirmation}}; with the exact confirmation the committed envelope
POST   /v1/extensions/{id}/enable         {expected_state_revision, scope:{kind:"global"}|{kind:"project", project_id}} — requires exact-digest trust and complete service grants
POST   /v1/extensions/{id}/disable        same scope shape; commits the filter removal, then 200 only after any no-longer-effective service is stopped and reaped (bounded reap failure is the committed 202 and keeps update/remove refused)
POST   /v1/extensions/{id}/update         {expected_state_revision, source} (local-path or the same pinned Git source) — package must be disabled and reaped; the new digest is untrusted until a separate trust
GET    /v1/requests                       list async requests
POST   /v1/requests                       enqueue an async request
POST   /v1/requests/{id}/cancel           cancel an in-flight request

# Permissions
GET    /v1/permissions                    list pending permission requests
POST   /v1/permissions/{id}/decision      allow/deny a mutating-tool request

# Rooms — persistent lifecycle (SQLite-backed; survives restarts)
GET    /v1/rooms/persistent               list persistent rooms
POST   /v1/rooms/persistent               create a room { key, name, trigger_policy?, workspace_root? }; blank workspace_root is unbound, while a nonblank value must resolve to an existing absolute directory and is persisted canonically (400 invalid_workspace_root otherwise). Agent execution revalidates the stored canonical directory and returns 503 workspace_unavailable instead of inheriting daemon cwd when it is missing, symlink-replaced, relative, or noncanonical.
GET    /v1/rooms/persistent/{key}         room + transcript + access + agent_owners; the transcript is a BOUNDED first page like `/transcript` and `/snapshot` — at most 1000 rows from the START of the log, with next_seq/has_more beside it, so replay the rest as `/transcript?after_seq=next_seq` rather than reading the array as the whole history. Open rooms only; unknown/closed room 404
PATCH  /v1/rooms/persistent/{key}         update mutable metadata { name?, trigger_policy?, workspace_root? }; an absent field is unchanged, trigger_policy: null clears the policy, an unknown field is a 400; 200 { room }, 404 unknown/closed room. workspace_root binds or REBINDS the room's workspace after creation, on the same canonicalization and the same 400 invalid_workspace_root create answers — workspace_root: null (or a blank string, matching create) unbinds. Absent is unchanged rather than a clear precisely because an unbound room's agent turns all fail closed with 503 workspace_unavailable, so a plain rename must never silently switch a room's agents off; until this field existed a room created unbound could not be bound at all, and the only repair was a new room and a lost transcript.
POST   /v1/rooms/persistent/{key}/participants            join { id, display_name, kind? }
DELETE /v1/rooms/persistent/{key}/participants/{participant_id}  leave
POST   /v1/rooms/persistent/{key}/participants/{participant_id}/retire  Rooms S0 — fold a PLACEHOLDER human into a real member under one operator decision (X-Ocean-Operator; 503/403 as every mutation; body {decision_id, successor_id}; replay-safe in the room-wide decision namespace). `{participant_id}` must be `surface-operator` or `web-` + 16 lowercase hex — anything else is 400 participant_not_retirable, so the route can never fold a real person or an agent into someone. The successor must be a live human (else 409 successor_not_human; a placeholder or the same id is 400 invalid_successor_id). One transaction moves the Local room owner role and every room_agent_owners row from the placeholder to the successor, removes the placeholder's roster row, records `from -> to` in room_participant_aliases, and appends one System row (`Participant retired: a -> b`). Bindings keep their frozen owner_member_id; owner/target proofs resolve it through the alias chain, so the successor can suspend/reauthorize what the placeholder authorized. `inspect`, room detail, and `snapshot` carry `aliases: [{from, to, retired_at}]`. Response {ok, changed, alias, owner_moved, agents_moved, owner_member_id, aliases}
POST   /v1/rooms/persistent/{key}/messages                post message { author_id, author_kind?, body }
GET    /v1/rooms/persistent/{key}/transcript              read transcript (?after_seq=N&limit=M)
POST   /v1/rooms/persistent/{key}/artifacts               record what the room produced { id, kind: task|decision|note, title, body?, author_id }; 201 { artifact }. Author must be on the roster (403). 400 invalid_request on a blank or untrimmed id (refused at the route only) or a blank (whitespace-only) title — the TITLE is refused in the store, so the daemon's own callers are held to it too, not only clients. Every create writes a System transcript line in the SAME transaction, so an artifact can never exist that the room's history does not explain.
GET    /v1/rooms/persistent/{key}/artifacts               list this room's artifacts, most recently changed first
GET    /v1/rooms/persistent/{key}/artifacts/{artifact_id}  read one artifact; the cheap half of the CAS loop (409 -> re-read -> retry in one round trip); 404 unknown
POST   /v1/rooms/persistent/{key}/artifacts/{artifact_id}/amend   rewrite in place under compare-and-swap { expected_version, title?, body?, state?, author_id }; 200 { artifact }, 409 { code: artifact_version_conflict, expected_version, actual_version } when the artifact moved on — re-read and retry, never a silent merge; 400 invalid_request when title is present and blank (whitespace-only), refused before any write because blanking a title is unrecoverable and the System line would report the erasure as an ordinary update — an absent title is untouched, which is how the summarize upsert amends a body alone; 404 unknown artifact
POST   /v1/rooms/persistent/{key}/attachments             attach a context file: raw bytes, metadata in the query (?filename=&content_type=&uploader_id=). The request Content-Type header is ignored; the query value is what gets recorded. 201 { attachment }. 8 MiB cap (413 attachment_too_large), roster-checked uploader (403), 403 forged_attachment_author when a client claims an Agent/System identity. Every upload writes a System transcript line in the SAME transaction; its body carries the sanitized filename and a server-computed byte count only — never the declared content type — and its attachment_id field carries the server-minted id, so a client links the line to the file itself instead of correlating filenames.
GET    /v1/rooms/persistent/{key}/attachments             list this room's attachments, newest first; metadata only, no bytes (unknown room -> [], matching artifacts)
GET    /v1/rooms/persistent/{key}/attachments/{attachment_id}  download the bytes. Content-Type is either application/octet-stream or a type DERIVED from the leading bytes against a closed image allowlist (PNG/JPEG/GIF/WebP, never SVG), so a room's screenshot renders from an <img src>; the DECLARED type is never echoed, only recorded, because reflecting an uploader-chosen text/html at a browser origin is stored XSS. X-Content-Type-Options: nosniff and Content-Disposition: attachment are BOTH unconditional — on in every branch, for every filename (the derived Content-Type rests on the attachment disposition, so no name may cost the header). An all-ASCII sanitized filename rides alone in filename=; any other name is carried twice per RFC 6266 §4.3 — an ASCII skeleton in filename= (each character a header parameter cannot spell becomes _, so café.png reads caf_.png) plus the real UTF-8 name RFC 5987-encoded in filename*=UTF-8''…. 400 malformed id (refused before any filesystem access), 404 unknown_attachment, 500 attachment_bytes_missing when the row and the disk disagree on length or sha256
DELETE /v1/rooms/persistent/{key}/attachments/{attachment_id}  remove the row and the bytes (?actor_id=<participant>); 200 { removed } and the transcript records who removed it in a marker whose attachment_id field names the removed row, so a client can retire anything it rendered for that id. 400 malformed id, 403 forged/roster, 404 unknown_attachment
POST   /v1/rooms/persistent/{key}/summarize               summarize the newest `limit` transcript rows into the room's single well-known `room-summary` note { requested_by, limit?, after_seq? }; ONE model turn on roles.summarize -> roles.fast -> the bound model, created at v1 then amended in place. 200 { summarized: true, artifact, created, model, messages_summarized, from_seq, to_seq, has_more }; 200 { summarized: false, code: no_messages | empty_summary | unchanged } are clean answers, not errors; 403 forged_artifact_author / non-roster requested_by; 404 unknown OR soft-closed room (a frozen room must not gain artifacts); 429 at_capacity; 502 summary_provider_error; 504 summary_timeout. Local-only: a Live room's summary does not propagate to peers.
GET    /v1/rooms/persistent/{key}/snapshot                hydrate: room+participants+transcript+last_seq+next_seq+prev_seq+has_more+closed+agent_owners (?after_seq=N&limit=M forward, or ?before_seq=N&limit=M backward). `before_seq` picks which END of the log the page comes from: without it the page runs forward from the start with next_seq as the cursor — which for a 12,000-message room opens hydration at message #1 — and with it the page is the newest `limit` rows whose seq is strictly less than the cursor, still ascending, with prev_seq (the oldest row returned) to page further back. A before_seq above every stored seq is how a client opens at the tail before it knows the last seq; before_seq=0 is a terminal empty page; both cursors at once is a 400 conflicting_transcript_cursors rather than a precedence rule. has_more always means more rows exist in the direction that page was paging. Backward paging is THIS route only — `/transcript` and room detail stay forward-only. Unlike room detail and the SSE tail, this route SERVES a soft-closed room (OCEAN-170 audit replay), in both directions and at any length — `closed` is true exactly when it did, and a hydrating client must read it and present an audit view instead of opening a tail nothing will feed and a composer whose every send 404s. `agent_owners` is the same [{agent_id, owner_id, owner_present}] projection room detail serves — which WORKER owns which agent participant, and whether that worker is still on the roster — carried here because hydration goes through this route, so a field only room detail sent could not reach a client at all; empty for a room with no owned agents
GET    /v1/rooms/persistent/{key}/inspect                 Rooms Phase 2 Stage 2a operator projection, read-only and credential-free: room record (id/name/timestamps/closed/workspace_root/trigger_policy), participants, `access`, `federated` (a bool from RoomCredential presence — the bearer is never serialized), `owner` {member_id, eligible}, `execution` {node:"local", cwd, cwd_source: room_workspace_root | unbound — an authorized turn without a live canonical workspace is REFUSED with workspace_unavailable, never run from the daemon cwd}, and `agents[]`: every Phase 1 binding projection plus its deterministic (room, agent, generation) `session_id`, `session_exists`, and `execution_node`. `profile`, `credential_slots`, and safe `resources` projections are populated by Stages 2b/2c. Each agent reports its effective execution cwd source (resource_grant | room_workspace_root | unbound); resource-grant paths are never projected. Serves a soft-closed room with closed:true like /snapshot; unknown room is 404 room_not_found
GET    /v1/rooms/persistent/{key}/profile                 Rooms Phase 2 Stage 2b, credential-free: the room's declarative profile (`profile`: repos, tools, credential_slots, default_resource_id, agent_defaults, revision, updated_by/at; null when never written) plus `credential_slots[]` — each slot's STATUS on this node (`resolved` | `missing` | `expired` | `resolver_not_open`, with the resolver that satisfied it) computed by walking its `oauth:`/`env:`/`keychain:` resolvers; a value is never read into the projection. Unknown room is 404 room_not_found
PUT    /v1/rooms/persistent/{key}/profile                 operator-authenticated (`X-Ocean-Operator`; 503 when the operator key or header is absent, 403 for invalid/ambient/foreign authority), replay-safe under `decision_id` (identical content → 200 changed:false, different content or an id the agent-binding ledger consumed → 409 decision_replay_mismatch). Body {decision_id, repos[{alias, remote, default_branch?}], tools[{kind: mcp|plugin|builtin, name, allowed[]}], credential_slots[{name, purpose?, required?, resolvers[]}]}. Validation is total and typed (invalid_repo_remote — a URL or scp target, never a path; duplicate_repo_alias; invalid_tool_kind; duplicate_tool; invalid_credential_slot_name — `[A-Z][A-Z0-9_]*`; invalid_resolver; duplicate_credential_slot; profile_too_large) and writes nothing on refusal. Until Stage 2c any resource_id / default_resource_id / agent_defaults is 400 phase_not_open. 201 on first write, else 200; one content-minimal System audit row (counts and revision only) per real write. A REQUIRED slot that does not resolve refuses every later room-agent admission with 409 credential_slot_missing and an audit naming the slot
GET    /v1/rooms/persistent/{key}/resources               Rooms Phase 2 Stage 2c, credential-free: every contributed-folder grant in the room as its SAFE projection — resource_id (opaque, daemon-minted), display_name, resource_kind (folder), access_mode (list|read|write|execute ladder), authorized_agent_member_ids, status (EFFECTIVE: an expired grant reads `revoked`), generation, expires_at, granted_by/at, owner_node local. `local_root` is never in any response. Unknown room is 404
POST   /v1/rooms/persistent/{key}/resources               operator-authenticated, replay-safe under `decision_id` (room-wide namespace shared with agent-binding and profile decisions). Body {decision_id, display_name, local_root, access_mode, authorized_agent_member_ids[], expires_at?}. The root is validated LAST and canonicalized ONCE: 400 invalid_local_root (not absolute / dot components), local_root_not_found, local_root_not_directory (cannot open an O_DIRECTORY|O_NOFOLLOW handle), dangerous_root (the filesystem root, $HOME itself, or a root that canonicalizes elsewhere through a symlink); 409 root_already_granted for a root with a live grant (an EXPIRED live grant is retired in the same transaction and the new grant proceeds). 201 created / 200 exact replay; one content-minimal System audit row (alias, id, mode, generation — never the root)
GET    /v1/rooms/persistent/{key}/resources/{resource_id} one grant's safe projection; 404 resource_not_found
DELETE /v1/rooms/persistent/{key}/resources/{resource_id} operator-authenticated revoke (body {decision_id}); terminal, bumps generation, audit `room.resource.revoked`; anything out of revoked is 409 resource_status_conflict
POST   /v1/rooms/persistent/{key}/resources/{resource_id}/suspend  operator-authenticated (body {decision_id}); available -> suspended, bumps generation; a no-op transition consumes the decision without bumping
POST   /v1/rooms/persistent/{key}/resources/{resource_id}/resume   operator-authenticated (body {decision_id}); suspended -> available, bumps generation. A room-agent turn's cwd follows manifest §5: the agent's `agent_defaults` grant, then the profile `default_resource_id` grant (each must be available, authorize the agent, and still canonicalize to a directory), then `Room.workspace_root`, else the turn is refused workspace_unavailable — `inspect` reports the rule per agent as `agents[].execution.cwd_source` (resource_grant | room_workspace_root | unbound) and never projects a grant's path
POST   /v1/rooms/persistent/{key}/resources/{resource_id}/list    Rooms Phase 2 Stage 2d operator PREVIEW of the admitted `room_list` tool: operator-authenticated (503/403 as every mutation), body {agent_member_id, path?}. Runs the SAME tool the named agent gets in a turn, under that agent's CURRENT active binding generation (409 agent_binding_required otherwise), through the same daemon authority that re-validates the binding and the grant on every call — so the answer is exactly what the agent would see: non-recursive, at most 2,000 entries, names/kinds/sizes only, symlinks reported as links and never followed. Typed refusals ride in the body (`ok:false, error`: resource_not_found | resource_not_available | agent_not_authorized_for_resource | access_mode_not_granted | stale_generation | invalid_relative_path | path_not_found | path_escapes_root | not_a_directory | deadline_exceeded). Every call, refused or not, appends one `room_resource_audit` row with actor `operator_preview` and a path DIGEST, never the path. The response carries `via`, `agent_member_id`, `binding_generation`; never `local_root`
POST   /v1/rooms/persistent/{key}/resources/{resource_id}/read    Rooms Phase 2 Stage 2d operator PREVIEW of the admitted `room_read` tool: body {agent_member_id, path, offset?, max_bytes?}. Same gate and authority as `/list`; returns one UTF-8 chunk (default 64 KiB, max 512 KiB, never split inside a code point) with `next_offset`, `file_size`; files over 8 MiB are `file_too_large`, files with NUL bytes are `binary_not_supported`, plus `not_a_file` and `offset_out_of_range`. In a real turn the agent calls `room_list {resource_id, path?}` / `room_read {resource_id, path, offset?, max_bytes?}` directly; both are reserved tool names an ambient provider can never impersonate, appended after the Phase 1 capability intersection, and present only when at least one grant admits the agent
GET    /v1/rooms/persistent/{key}/events                  SSE: initial full room_access projection (no id) + id-bearing room_message frames via ?after_seq=N / Last-Event-ID replay, then post-commit access-update + message tail; open non-call rooms only
POST   /v1/rooms/persistent/{key}/close                   freeze the room. Two authorities: ?actor_id= naming a roster member (roster-checked in the closing transaction; an Agent's or System's identity claimed off the wire is 403 forged_closer), or an X-Ocean-Operator credential, which is NOT roster-checked and whose presence selects that lane outright — a presented-and-invalid credential is refused, never downgraded to the member lane. One IMMEDIATE transaction appends a System marker naming the closer and sets closed_at, so a frozen room always explains itself. 200 { room, closed: true, marker_seq }, 404 unknown or already-closed room, 400 with neither authority. Afterwards: detail 404s, writes refuse, live /events tails flush the marker and END, and /snapshot answers closed: true with the transcript pageable both ways and the roster and agent_owners intact. Bedrock is untouched.
GET    /v1/rooms/persistent/{key}/read-cursor             fetch the daemon-owned read cursor projection for Local/Live rooms; closed/pending/revoked return typed unsupported
PATCH  /v1/rooms/persistent/{key}/read-cursor             advance the daemon-owned read cursor { read_seq }; Local/Live only, monotonic, publishes room_read_cursor wake on success
POST   /v1/rooms/persistent/{key}/outbox/retry            retry a locally-authored federated event awaiting Bedrock confirmation { client_event_id }; 202 on success, 403 revoked, 404 unknown room/item, 409 pending/local, 400 malformed body, 500 sanitized store error
POST   /v1/rooms/persistent/{key}/invites                 bootstrap owner if Local, then mint invite { recipient_name?, ttl_minutes? }; raw InviteResponse 201 — the four fields it has always had plus `onboard_url`, Bedrock's public onboarding manifest for the minted code (`GET {OCEAN_FEDERATION_URL}/api/v1/invites/{code}/onboard`: the invite's name/role/scopes/expiry, the redeem form, and a one-command bootstrap prompt), so the owner shares a link rather than a bare code. OMITTED, never null, when the daemon cannot compose one — a client written against the old shape is unaffected — and it is omitted for every LOOPBACK `OCEAN_FEDERATION_URL`, because that origin resolves on the invitee's machine and not the owner's. The URL EMBEDS the code, so it is the same bearer grant `code` is and not a pointer to one: it belongs in this 201 body and nowhere else — never a log line, never a ticket, never a screenshot
POST   /v1/rooms/persistent/invites/redeem                restart-safe redeem/self-join { code }; raw RoomRedeemResponse 200 — the RoomAccessProjection's own fields at the TOP level (unchanged, so a client that only checks `state` is unaffected) plus `room_key`, the room the invite's scope resolved to. Only the daemon can know that key; without it a redeemer has to diff its room list before and after, which cannot answer under a concurrent create. No room_name: this path creates the room with name == key
POST   /v1/rooms/persistent/{key}/members/agents          register safe local agent descriptors { agent_names }; raw RoomAccessProjection 200
DELETE /v1/rooms/persistent/{key}/members/{member_id}     remove one federated member via Bedrock; refreshed RoomAccessProjection 200, Bedrock's owner-or-self 403 surfaces as federation_forbidden with the credential intact
GET    /v1/rooms/persistent/{key}/agents                  inspect durable room-agent bindings; no operator credential is returned
POST   /v1/rooms/persistent/{key}/agents                  authorize one exact room member/package/digest under X-Ocean-Operator; missing header or unavailable operator key is 503
POST   /v1/rooms/persistent/{key}/agents/bootstrap        under X-Ocean-Operator, atomically establish/verify the Local Room owner plus package-derived Agent roster tuple; does not authorize execution or consume a decision
GET    /v1/rooms/persistent/{key}/agents/preview/{agent_package_id}  non-authorizing package/digest/capability preview; returns daemon-derived grantable/unavailable capabilities and any existing member/binding
GET    /v1/rooms/persistent/{key}/agents/{agent_member_id}  inspect one binding
DELETE /v1/rooms/persistent/{key}/agents/{agent_member_id}  terminal revoke under X-Ocean-Operator + replay decision
POST   /v1/rooms/persistent/{key}/agents/{agent_member_id}/reauthorize  approve the current full package digest and bump authority generation
POST   /v1/rooms/persistent/{key}/agents/{agent_member_id}/suspend  suspend and cancel older-generation in-flight turns
POST   /v1/rooms/persistent/{key}/agents/{agent_member_id}/resume  resume under a new authority generation
POST   /v1/rooms/persistent/{key}/agents/{agent_member_id}/invoke  explicit-only turn from an authoritative same-room message { invoked_by, message_seq, decision_token? }; 202 returns admission/request/generation/session attribution

# Room workspace — the membership-gated lane to the room's Bedrock container.
# The room's Bedrock bearer NEVER leaves the daemon: a client asserts a roster participant in
# ?actor_id= and the daemon supplies the credential and the upstream actor_member_id itself.
# Three registrations carry sixteen upstream calls; WORKSPACE_ALLOWLIST in
# crates/ocean-daemon/src/room_workspace_proxy.rs is the exposed surface, and Bedrock's own
# gateWorkspaceAccess still runs on every forwarded call. Deliberately NOT exposed:
# workspace secret READ-BACK (the member-gated name list, and any value return — no route
# anywhere returns a stored value, upstream included), workspace file WRITE and DELETE,
# mkdir, flush, hydrate, and port expose/close. Port publication stays
# unreachable until its own accepted implementation manifest authorizes it.
#
# Workspace identity model (2026-08-29 operator ruling). ?actor_id= is a LOCAL roster id;
# Bedrock speaks opaque member ids. On any route that needs one, the daemon DERIVES it and
# never trusts a member id off the wire. A Human participant resolves to the credential's own
# local_human_member_id — this daemon serves exactly one human principal, and every browser
# session on it IS that principal. An Agent participant's roster id is its folder-agent name,
# which resolves through the room_member_bindings map the daemon persisted when it registered
# the agent with Bedrock. Everything else — Bot, Tool, System, an agent never registered —
# resolves to nothing, and a call that needs the id is refused rather than silently attributed
# to the human. Repo bind/unbind and workspace provision/destroy are owner verbs upstream
# (requireRoomOwner, judged against the principal the PRESENTED BEARER speaks for), so the
# daemon forwards them only when the asserted actor resolves to that principal; whether that
# human actually owns the room stays Bedrock's call, and its 403 relays verbatim. Every member
# may still read, clone, and build the binding an owner made.
#
GET    /v1/rooms/persistent/{key}/workspace               room container status (?actor_id=); Bedrock's status body and code relayed verbatim
GET    /v1/rooms/persistent/{key}/workspace/{*leaf}       reads (?actor_id=): leaf `list` (?path=), `execs` (?limit=), `repo`, `repo/ci` (?limit=), `file` (?path=) — the one leaf whose upstream 2xx is raw bytes; the daemon answers a bounded JSON PROJECTION { ok, path, size, encoding: "utf8"|"base64", content } with text-vs-binary derived from the bytes, never from Bedrock's extension-derived content-type, so the browser never receives the bytes as a document. 413 workspace_file_too_large past 1 MiB — the daemon's cap is the only bound in the chain and nothing is ever truncated; Bedrock's own refusals on the leaf (workspace_absent, its path 400s) relay verbatim like every other row's
POST   /v1/rooms/persistent/{key}/workspace/{*leaf}       commands (?actor_id=, JSON object body): leaf `exec`, `repo/clone`, `repo/build`, `repo/ci`. Any client-supplied actor_member_id is stripped and the daemon inserts the actor's RESOLVED member id. 403 forged_workspace_actor for a claimed Agent/System identity, 403 workspace_actor_unmapped for an actor with no derivable member id, 413 workspace_request_too_large over 32 KiB. The daemon waits 960s on these — above Bedrock's own 900s EXEC_TIMEOUT_MAX — so a long `npm test` or build is relayed rather than refused; reads wait 15s. Owner verbs ride two more POST leaves — `repo/bind` ({ remote, branch?, dir? }, forwarded as Bedrock's PUT workspace/repo; validation is upstream and strict deny-extra) and `repo/unbind` ({} — the upstream DELETE reads no body) — because cors.rs does not advertise PUT; the workspace lifecycle rides two more — `provision` ({ spec? }, forwarded as Bedrock's POST workspace; idempotent upstream, 409 workspace_provisioning while another claim is live) and `destroy` ({} — forwarded as the DELETE, which reads no body; ?flush=0 skips the flush-to-Bedrock save, 409 workspace_absent when there is nothing to destroy). The room's secrets ride one more — `secrets/set` ({ secrets: { NAME: value-or-null } }, forwarded as Bedrock's PUT workspace/secrets; null removes a name, validation is upstream and strict deny-extra, e.g. GH_TOKEN so `gh` authenticates CI pulls on a private repo). The set is the ONLY secrets call on the lane and values are never echoed by design — the reply { set, removed, total } is names only, and no route anywhere returns a stored value. 409 workspace_absent until the room is provisioned; a Bedrock host without OCEAN_ROOM_SECRET_KEY answers 501 secrets_unconfigured, relayed verbatim. The exec ledger's take-back rides one more — `execs/purge` ({ exec_id? }, forwarded as Bedrock's POST workspace/execs/purge; owner-gated with no admin bypass, because the tails are the room's output and only the room's owner decides they cannot be un-published — the recovery for a token that leaked before the write-time scrub could know it was a secret, or was rotated after a leak, and so sits in stored exec tails forever; omit exec_id to blank every stored tail, reply { purged, exec_id } with exec_id null for a purge-all; 400 malformed exec_id, 404 well-formed but absent, 409 exec_running while the command still runs — a running row has no stored output yet; the audit event room.workspace.execs_purged carries counts and ids, never content). All six owner leaves forward only for the actor that resolves to the credential's principal (403 workspace_actor_unmapped / 403 workspace_not_owner_principal otherwise); bind/unbind/secrets-set/execs-purge answer promptly out of Bedrock's own tables and carry the 15s read budget, while provision/destroy (hydrate and checkout restore, flush) run container work and carry the 960s command budget.
# Shared refusals on every workspace call, all fail-closed with nothing forwarded: 400
# invalid_request (no ?actor_id= or a non-object body), 403 not_a_room_member, 403
# room_access_revoked, 403 workspace_actor_unmapped (a route needing a member id, asserted by
# an actor the identity model resolves to nothing), 403 workspace_not_owner_principal (an owner
# verb asserted by an actor that resolves to a member id other than the credential's
# principal), 404 room_not_found, 404 workspace_route_not_allowed (a method+leaf the
# allowlist does not name), 409 room_not_federated (the room has no Bedrock credential), 502
# workspace_upstream_protocol (unparseable or over-large upstream reply; the relay bound is
# 4 MiB, six times Bedrock's own 2x256 KiB exec output cap because JSON escaping can cost six
# wire bytes per source byte — except the `file` read, whose 1 MiB over-cap is the typed 413
# above because a big file is a legitimate state, not a broken upstream), 503
# workspace_unavailable.

# Room media — retained independently from the retired projection API
POST   /v1/rooms/{room_id}/livekit-token                  mint a LiveKit join token for web in-room voice/video

# Room maintenance — store-wide, operator only
POST   /v1/rooms/maintenance/run                          run the transcript-retention and attachment-orphan sweeps NOW instead of waiting for the 6-hour loop. Operator-authenticated (X-Ocean-Operator; no member lane — the sweep is store-wide and belongs to no room), 503 when no operator key is configured or the header is absent, 403 on an invalid, cookie-bearing, or foreign-origin credential. 200 { room_maintenance } — the same card GET /health carries, so a hand-run sweep reports its own result.

# Sessions (legacy view)
GET    /v1/sessions                       list sessions
GET    /v1/sessions/{id}                  session detail / transcript
POST   /v1/sessions/{id}/compact          replace transcript and return visible snapshot + SSE fence (404 unknown, 409 busy, 429 capacity)
GET    /v1/sessions/{id}/sync             refresh-only visible snapshot + SSE replay fence

# Folder-as-agent definitions
GET    /v1/agents                         list discoverable agent folders
POST   /v1/agents                         create an agent folder (agent.toml + instructions.md)
GET    /v1/agents/{name}                  resolve one agent folder
PUT    /v1/agents/{name}                  replace an agent folder's definition
DELETE /v1/agents/{name}                  remove an agent folder

# Projects (named directory-bound workspaces)
GET    /v1/projects                       list registered projects
POST   /v1/projects                       create a project bound to a directory
GET    /v1/projects/{id}                  project detail
PATCH  /v1/projects/{id}                  update name and/or config (partial)
DELETE /v1/projects/{id}                  delete a project (sessions become project-less)

# GitHub repository projection (public repositories only; read-only, no PAT or Authorization header)
GET    /v1/repo/github/{project_id}/pulls                         list pull requests (?state=open|closed|all&page=1&per_page=10; max 25)
GET    /v1/repo/github/{project_id}/pulls/{number}                pull request detail
GET    /v1/repo/github/{project_id}/head-sha/{sha}/checks         checks for one admitted full 40-hex head SHA
GET    /v1/repo/github/{project_id}/pulls/{number}/reviews        list pull reviews (?page=1&per_page=10; max 25)
GET    /v1/repo/github/{project_id}/commits                       list commits (?sha=main&page=1&per_page=10; max 25)

These routes resolve only a registered project's workspace-root `origin` and
accept only exact public GitHub remote forms. They never accept or forward a PAT,
never send an `Authorization` header, and expose no aggregate or write route.

# Filesystem and browser surface support
GET    /v1/fs/dirs                        list home-sandboxed directories
GET    /v1/fs/file                        read a home-sandboxed file
GET    /v1/browser/screencast             SSE stream of the agent browser's screencast
POST   /v1/browser/input                  forward pointer/keyboard input to the agent browser

# Model selection
GET    /v1/model                          current provider/model
POST   /v1/model                          set provider/model
GET    /v1/models                         available models for a client picker

# Memory and workspace intelligence
GET    /v1/memory                         list retained long-term memories
GET    /v1/lsp                            list language-server readiness for a workspace

# Settings
GET    /v1/settings/yolo                  legacy boolean approval posture
POST   /v1/settings/yolo                  legacy adapter { enabled: bool }
GET    /v1/settings/permissions           read saved + effective approval mode
POST   /v1/settings/permissions           set approval mode { mode: manual|automatic|skip_all }

# Surface components
POST   /v1/component/event                surface component interaction event

# Longhouse (council / quorum / governance)
POST   /v1/longhouse/demo                 scripted demo harness (fake events)
POST   /v1/longhouse/convene              convene a real council; events on /v1/agent/events
POST   /v1/council/convene                alias of /v1/longhouse/convene (same handler)
POST   /v1/longhouse/prepare              read-only pre-turn prep: compact skill briefs (advisory, no gate bypass)
POST   /v1/longhouse/inspect              explain the exact prep ranking with path-redacted compact matches/counts (advisory, no raw-prompt/body/path echo)
POST   /v1/skills/query                   skill-librarian prefilter: rank skills for an intent (advisory, read-only)
POST   /v1/skills/fetch                   skill-librarian fetch: one skill's full body by id (advisory, read-only)
POST   /v1/subagents/spec                 compatibility: assemble advisory spec only (no spawn; extension migration pending)
GET    /v1/longhouse/topics               list longhouse topics
GET    /v1/longhouse/topics/{topic_id}    longhouse topic detail
POST   /v1/longhouse/claim                ratify a converged outcome against the title registry { title_id, agent_id, token, decision }
POST   /v1/longhouse/board                append a note/evidence mark to a topic's durable board { topic_id, author, kind?, summary }
POST   /v1/longhouse/revoke               operator hard-pull of a live title { title_id, reason? }
POST   /v1/longhouse/recall               cast a no-confidence vote in a seated firekeeper { topic_id, firekeeper_id, voter_id, threshold? }
POST   /v1/longhouse/breach               report a policy breach, accruing a graduated strike { title_id, detail? }
POST   /v1/workflows/prepare              select advisory workflow briefs for a turn

# Calls (Twilio/LiveKit call-intelligence pipeline — ocean-call)
POST   /v1/calls/demo                     scripted call-pipeline demo (fake transcript/events)
POST   /v1/calls/place                    place an outbound call (SIP bridge → LiveKit room)
POST   /v1/calls/webhook                  Twilio/LiveKit inbound webhook (call status, media)
```

### Synchronous prompt

```bash
curl -sS http://127.0.0.1:4780/v1/prompt \
  -H 'content-type: application/json' \
  -d '{"prompt":"Reply exactly: OCEAN_OK","yolo":false}'
```

### Async request

```bash
curl -sS http://127.0.0.1:4780/v1/requests \
  -H 'content-type: application/json' \
  -d '{"prompt":"Reply exactly: OCEAN_OK","yolo":false}'
```

Then inspect:

```bash
curl -sS http://127.0.0.1:4780/v1/requests
```

Cancel a request:

```bash
curl -sS -X POST http://127.0.0.1:4780/v1/requests/<request-id>/cancel
```

### Permission decision

When the daemon emits a permission request, post a decision to:

```bash
curl -sS -X POST http://127.0.0.1:4780/v1/permissions/<permission-id>/decision \
  -H 'content-type: application/json' \
  -d '{"permission_id":"<permission-id>","decision":"deny","reason":"operator denied"}'
```

Use `{"permission_id":"<permission-id>","decision":"allow"}` only when the operator explicitly approves the requested action. Mutating tools without approval should remain denied unless `--yolo` was intentionally used.

### Health/readiness metrics — GET /metrics

`GET /metrics` exposes the daemon's observability surface in Prometheus text exposition format (v0.0.4). Read-only — the scrape never touches the hot agent-turn path or takes a lock. Four metric families:

| Metric | Type | Description |
|---|---|---|
| `ocean_turns_total{outcome="ok"\|"error"}` | counter | Finished turns by outcome |
| `ocean_turns_in_flight` | gauge | Turns currently executing |
| `ocean_turn_duration_seconds` | histogram | Turn wall-clock latency (cumulative buckets + `_sum`/`_count`) |
| `ocean_persist_failures_total` | counter | Dropped call-transcript writes (mirrors `GET /health` `persist_failures_total`); `0` is healthy |

Content-Type is `text/plain; version=0.0.4; charset=utf-8`. Sample scrape:

```bash
curl -s http://127.0.0.1:4780/metrics
# ocean_turns_total{outcome="ok"} 22
# ocean_turns_total{outcome="error"} 3
# ocean_turns_in_flight 0
# ocean_turn_duration_seconds_bucket{le="5"} 13
# ...
# ocean_persist_failures_total 0
```

Point Prometheus or any compatible scraper at `:4780/metrics`. A non-zero `ocean_persist_failures_total` means the SQLite room store is silently losing transcript writes — investigate immediately.

The same body also carries the `ocean_room_*` room and federation families listed under "Reading the bridge" in `docs/OPERATIONS.md`. One of them, `ocean_room_federated_actor_substituted_total{route="post"|"workspace_read"|"workspace_command"}`, counts federated-room writes where the caller named a member other than this node's human and the daemon acted as the node human anyway (the room's single Bedrock identity). It refuses nothing; it is evidence for the member-lane enforcement decision. Each increment also logs one `warn` line with the room key and route, never the member ids. `/health` `rooms.federated_actor_substituted` mirrors it by route with a `_total`.

### Longhouse governance routes

The five Longhouse governance routes implement the firekeeper title lifecycle. All accept JSON, return `{ ok, … }`, and go through the daemon's own unforgeable `Revoker` key (held on `AppState`, never emitted on the wire).

**POST /v1/longhouse/claim** — ratify a converged outcome (OCEAN-272).

```json
{ "title_id": "<uuid>", "agent_id": "<uuid>", "token": "<secret>", "decision": "<uuid>" }
```

Status: `200` on a ratified claim; `403` for a forged/revoked title (`ForgedFirekeeper`); `409` for premature (`NotConverged`) or wrong-proposal (`WrongDecision`) claim; `400` on a malformed UUID. On success the title is released and the topic's validator escrow is freed.

**POST /v1/longhouse/board** — append a note/evidence mark to a tracked topic's durable board (OCEAN-272). `kind` is `note` (default) or `evidence`; quorum-affecting kinds (proposal/endorse/inhibit) are not accepted here.

```json
{ "topic_id": "<uuid>", "author": "<uuid>", "kind": "note", "summary": "…" }
```

Status: `200` on success; `404` if the topic is not tracked; `400` on malformed UUID or empty `summary`.

**POST /v1/longhouse/revoke** — operator hard-pull of a live title (OCEAN-246/272). The daemon presents its own server-minted `RevokerKey` — the caller names the title, but the daemon executes the revocation.

```json
{ "title_id": "<uuid>", "reason": "unsafe tool call" }
```

Status: `200` on success; `404` unknown title; `409` already revoked/released (`NotLive`); `400` malformed UUID.

**POST /v1/longhouse/recall** — cast a no-confidence vote in a seated firekeeper (OCEAN-302, quorum-of-recall). The daemon tallies distinct credentialed votes; when the tally carries (≥ threshold distinct voters) it pulls the title. A single voter casting multiple times counts as one vote.

```json
{ "topic_id": "<uuid>", "firekeeper_id": "<uuid>", "voter_id": "<uuid>", "threshold": 3 }
```

Status: `200` with `{ carried: false, votes, threshold }` while pending; `200` with `{ carried: true, revocation }` when carried and title pulled; `404` if no live firekeeper title for `(topic_id, firekeeper_id)`; `400` on malformed UUID. `threshold` is fixed on the first vote and ignored by subsequent votes.

**POST /v1/longhouse/breach** — report a detected policy breach against a seated title (OCEAN-302, policy-breach trigger). Each report accrues a graduated strike; the daemon escalates to a hard revoke at 3 strikes.

```json
{ "title_id": "<uuid>", "detail": "acted outside bound decision" }
```

Status: `200` with `{ revoked: false, strikes, threshold }` while below threshold; `200` with `{ revoked: true, revocation }` when the gradient tips and the title is pulled; `404` unknown title; `409` already revoked/released; `400` malformed UUID.

## Logs and events

### Process logs

Foreground daemon logs go to stderr/stdout through `tracing_subscriber`. Use `RUST_LOG` to adjust verbosity:

```bash
(cd "$HOME" && RUST_LOG=ocean_daemon=debug "$OCEAN_DAEMON_BIN")
```

If running under a user service, inspect the relevant journal unit, for example:

```bash
systemctl --user status <ocean-service-name>
journalctl --user -u <ocean-service-name> -f
```

Use the actual unit name from the local install; this repo does not currently define a canonical unit file.

### SSE event stream

Follow daemon events (modern session-scoped stream):

```bash
curl -N http://127.0.0.1:4780/v1/agent/events
# Scope to one session:
curl -N "http://127.0.0.1:4780/v1/agent/events?session_id=<id>"
```

The legacy global stream at `GET /v1/events` is still served for debug use but is not the recommended surface for production clients.

Events are Server-Sent Events carrying an `EventEnvelope` with IDs and optional request/session/permission correlation. Event types include:

- `session_created`
- `user_message`
- `assistant_delta`
- `tool_started`
- `tool_output`
- `tool_ended`
- `permission_request`
- `permission_decision`
- `turn_finished`
- `cancelled`
- `error`

Current caveat: streaming is improving, but some assistant output may still arrive after completion rather than as true token deltas. Treat events as the operational audit surface, not yet a complete durable event store.

## Troubleshooting

### Daemon will not start

- Check for an existing process on `127.0.0.1:4780`.
- Try a different bind with `OCEAN_BIND=127.0.0.1:4781`.
- Confirm the repo builds: `cargo check --all-targets`.

### Health says ok but prompt fails

Health currently means the daemon process and runtime facade initialized. It may not prove provider credentials or model alias correctness.

Run:

```bash
cargo run -p ocean-cli -- health
cargo run -p ocean-cli -- prompt "Reply exactly: OCEAN_OK"
```

If the prompt reports a missing OpenAI key while you expected DeepSeek, check `OCEAN_MODEL`, confirm the deployed binary includes the task-1 model-alias hotfix, and verify the service environment is using the expected model/provider settings.

### CLI reports `ok=false`

Inspect stderr/stdout and the footer. As of OCEAN-189 the CLI exits non-zero on an `ok=false` daemon response (after printing stdout), so scripts can rely on the exit code; the footer also surfaces token usage for cost visibility.

### Permission/tool action stalls

Check:

```bash
curl -sS http://127.0.0.1:4780/v1/requests
curl -N http://127.0.0.1:4780/v1/agent/events
```

Look for a request in `waiting_for_permission` and a matching `permission_request` event. Decide only with explicit operator approval.

### Prompt/session history looks wrong

Same-session execution is serialized. If history still looks wrong, capture the request ID, session ID, command, and logs before handing off; check for persistence errors or incorrect workspace/session selection rather than assuming a concurrent-write race.

### TUI is stale or blocked

- Verify the daemon URL with `OCEAN_DAEMON_URL` or `--url`.
- Confirm `/health` and the session-scoped `/v1/agent/events?session_id=<id>` stream work via curl.
- The retired mesh mode is not a supported recovery path.

### Security concern

Treat the daemon as local-only. Do not bind to `0.0.0.0`, expose through a tunnel, or run `--yolo`/mutating tools without explicit operator approval and review.

## Safe handoff and review flow

When handing off an Ocean runtime issue, include:

- repo path and branch
- daemon startup method and environment overrides
- exact `OCEAN_BIND`, `OCEAN_DAEMON_URL`, `OCEAN_MODEL`, and relevant key source, redacting secrets
- commands run and outputs
- health JSON
- prompt smoke result, including `ok`, backend, stderr, and exit status if relevant
- request ID, session ID, permission ID, and event excerpts when available
- dirty working tree summary from `git status --short`
- whether any mutating/yolo action was approved by the operator

Recommended routing:

- Runtime/provider/config bugs: BRICK.
- Review, safety framing, merge/release gates: KNOX/Rev.
- TUI/operator UX: PIXEL.
- Research/architecture background: Charlotte.
- Writing/operator docs: Henry.
- Ownership conflicts or production-risk actions: Orchestrator/OWL.

Do not change systemd units, environment files, credentials, daemon binds, or restart production-ish services without explicit operator approval.

## Docs-only validation note

This guide was checked against:

- `README.md`
- `docs/ARCHITECTURE.md`
- `crates/ocean-cli/src/main.rs`
- `crates/ocean-daemon/src/main.rs`
- `crates/ocean-agent/src/lib.rs`
- `crates/ocean-core/src/lib.rs`
- `crates/ocean-tui/src/main.rs`

Commands run for validation:

```bash
git status --short
cargo run -q -p ocean-cli -- --help
cargo run -q -p ocean-tui -- --help
```

No code changes are required by this document. Known gaps called out above should be fixed in code before operators rely on automated health/exit-status checks.
