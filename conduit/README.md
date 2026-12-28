# C-Two Compact Conduit (c4)

`c4` runs the C-Two HTTP relay and the private iroh bridge. Use [c3](../cli/README.md) to inspect the relay registry, manage local endpoints, or generate contract bindings.

## Installation

Prebuilt c4 binaries ship as independent GitHub Releases, such as `c4-v0.9.0-rc.8` (aligned with `c-two 0.13.0rc8` and `c3 0.9.0-rc.8`). Each release supports x64 and ARM64 on Linux, macOS, and Windows. The installers select the native target and verify the binary's SHA-256 before installing it.

On Linux and macOS:

```sh
curl -fsSL https://github.com/world-in-progress/c-two/releases/download/c4-v0.9.0-rc.8/c4-installer.sh | sh -s -- --version 0.9.0-rc.8
```

On Windows with PowerShell 5.1 or later:

```powershell
Invoke-WebRequest -UseBasicParsing -Uri 'https://github.com/world-in-progress/c-two/releases/download/c4-v0.9.0-rc.8/c4-installer.ps1' -OutFile .\c4-installer.ps1
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\c4-installer.ps1 -Version 0.9.0-rc.8
```

The Unix installer uses `$HOME/.local/bin` for regular users and `/usr/local/bin` for root. The Windows installer uses `%LOCALAPPDATA%\Programs\c4`. Set a different destination with `--bin-dir` or `-BinDir`. Add the install directory to `PATH` to run `c4 --version` from any directory.

Pass `--version` or `-Version` to select a pre-release. With no version specified, the installer chooses the highest published stable `c4-vX.Y.Z` from the GitHub releases list. The repository's Latest marker belongs to c3.

## Build from source

Use Rust 1.95 or newer and run these commands from the repository root. The conduit build requires no FastDB installation.

```bash
cargo build --locked --manifest-path conduit/Cargo.toml --release
python tools/dev/c4_tool.py --release --link
c4 --version
```

The release executable is `conduit/target/release/c4` (`c4.exe` on Windows). Set `CARGO_TARGET_DIR` to share a build directory. To build and link in one step, run `python tools/dev/c4_tool.py --build --release --link`.

## Configuration

Relay and bridge startup and `--dry-run` use the same Rust configuration resolver and capture the environment catalog once per invocation. Set `C2_ENV_FILE` to load a different file from the default `.env` in the current directory, or set it to an empty string to disable file loading.

```bash
C2_ENV_FILE=relay.env c4 relay --dry-run
```

Resolution order is explicit CLI flags, process environment, the environment file, then defaults. [Configuration](../docs/reference/configuration.md)

## Relay

Start a relay:

```bash
c4 relay --bind 127.0.0.1:8080
```

The loopback listener serves Host registration, administration, local Mesh 12 peers, discovery and RPC. Add `--edge-bind` for external clients or a reverse proxy. On the public edge, clients can resolve and probe a known contract and use RPC. The edge serves only `{"status":"ok"}` from `/health`. Use the loopback listener for `/_routes` and for the route names in `/health`.

The `--edge-bind` listener supports transport TLS, contract checks, capacity limits and flow control. It has no built-in caller authentication. Put an authenticating reverse proxy in front of any internet-facing deployment, restrict direct access to the edge listener, and use a Host `admission_hook` when the resource needs its own access policy. When the proxy passes trusted identity metadata to the Host admission hook in `x-c2-meta-*` headers, it must strip or overwrite any caller-supplied `x-c2-meta-*` headers first. The loopback control listener (`--bind`) trusts the whole local network namespace. On a shared multi-user machine, isolate it in an OS network namespace or container, or use a dedicated host. [ADR 0007](../docs/decisions/0007-call-metadata-and-admission-hooks.md)

Generate `cluster_secret` with a cryptographic random generator and use at least 32 printable ASCII characters without whitespace. To evict a compromised node, rotate the secret and restart the participating relays with the replacement, excluding the compromised node.

To retire an unreachable relay, run `c3 registry force-leave <relay_id> --relay <local_control_url>` against a live relay’s loopback control listener, or send `POST /_admin/force-leave` there with the JSON body `{"relay_id":"<relay_id>"}`. The receiving relay must see the old member as Suspect or Dead. It forgets the member, its routes and tombstones, closes its peer connections and forwards the request to live peers. Repeat the operation on any relay that still lists the old member once it also sees the failure. A node that still holds the current cluster secret can authenticate and rejoin. [Registration, mesh resolution, and peer state](../docs/reference/contracts-and-routing.md#registration-mesh-resolution-and-peer-state)

Useful options:

| Option | Environment | Default | Purpose |
|---|---|---:|---|
| `--bind`, `-b` | `C2_RELAY_BIND` | `127.0.0.1:8080` | Loopback HTTP control address. Port `0` selects a free port. |
| `--edge-bind` | `C2_RELAY_EDGE_BIND` | unset | Optional business and discovery listen address. A non-loopback address defaults to TLS. |
| `--edge-max-connections` | `C2_RELAY_EDGE_MAX_CONNECTIONS` | 512 | Global TCP connection limit on the public edge. |
| `--edge-max-concurrent-streams` | `C2_RELAY_EDGE_MAX_CONCURRENT_STREAMS` | 128 | Concurrent HTTP/2 streams per edge connection. |
| `--edge-idle-timeout-secs` | `C2_RELAY_EDGE_IDLE_TIMEOUT_SECS` | 60 | HTTP/1.1 header read and HTTP/2 connection idle timeout in seconds. |
| `--request-body-idle-timeout-secs` | `C2_RELAY_REQUEST_BODY_IDLE_TIMEOUT_SECS` | 30 | Time in seconds allowed between nonempty request body chunks. |
| `--control-timeout-secs` | `C2_RELAY_CONTROL_TIMEOUT_SECS` | 30 | Wait in seconds for forwarded probes, call outcome queries and topic confirmations. |
| `--tls-cert`, `--tls-key` | `C2_RELAY_TLS_CERT`, `C2_RELAY_TLS_KEY` | unset | Edge PEM certificate chain and private key. Supply both. |
| `--tls-auto` | `C2_RELAY_TLS_AUTO` | false | Select a persistent self-signed certificate, including on loopback. |
| `--tls-san` | `C2_RELAY_TLS_SAN` | empty | Comma-separated additional DNS names and IP addresses for automatic TLS. |
| `--state-dir` | `C2_RELAY_STATE_DIR` | `~/.c4-relay` | Private directory for generated edge TLS credentials and the mesh endpoint key. Create its parent before startup; on Windows pass a non-existent leaf subdirectory inside a trusted parent. |
| `--insecure-plaintext` | `C2_RELAY_INSECURE_PLAINTEXT` | false | Explicitly allow a non-loopback plaintext edge. |
| `--seeds`, `-s` | `C2_RELAY_SEEDS` | empty | Comma-separated loopback HTTP URLs or `iroh://<endpoint-id>[@<ip:port>]` seed addresses. |
| `--bridge` | `C2_RELAY_BRIDGE` | unset | Private HTTPS bridge URL with optional certificate pin and QUIC address discovery port. |
| `--disable-portmapper` | `C2_RELAY_DISABLE_PORTMAPPER` | false | Disable UPnP, PCP and NAT-PMP gateway probes. Port mapping requires a bridge. |
| `--bridge-token` | `C2_RELAY_BRIDGE_TOKEN` | unset | Required with a bridge. Printable ASCII without whitespace. |
| `--cluster-secret` | `C2_RELAY_CLUSTER_SECRET` | unset | Shared secret for iroh peer authentication. Required with a bridge or iroh seed. Use at least 32 printable ASCII characters without whitespace and a value distinct from the bridge token. |
| `--relay-id` | `C2_RELAY_ID` | generated | Stable relay identifier. With iroh enabled, the default derives from the persistent endpoint key. |
| `--advertise-url` | `C2_RELAY_ADVERTISE_URL` | derived from the bound address | Public URL clients use for this relay, including a reverse proxy URL. |
| `--ipc-root` | `C2_IPC_ROOT` | `/tmp/c2-v3-<uidhex>` (Unix) | Final owner-controlled endpoint directory; custom directories are application-provisioned, and `0755` is accepted when other identities cannot modify them. Not applicable on Windows, where upstream IPC uses TokenUser-scoped Named Pipes. |
| `--memory-budget-bytes` | `C2_MEMORY_BUDGET_BYTES` | 16 GiB | Memory for the relay's business forwarding and upstream IPC storage. Zero closes new forwarding admission. |
| `--file-spill-budget-bytes` | `C2_FILE_SPILL_BUDGET_BYTES` | 16 GiB | Temporary file-backed reassembly capacity. Zero disables file spill. |
| `--call-max-outstanding` | `C2_CALL_MAX_OUTSTANDING` | 0 if `M == 0`, else `max(64, floor(M / 65536))` | Concurrent forwarding transactions. Zero refuses all new forwarding. |
| `--upstream`, `-u` | none | empty | Supervise a local upstream as `NAME=SERVER_ID@ADDRESS` with continuous background retry. Repeatable; route names must be unique. |

The reverse proxy or firewall handles per-source-IP limits. The public edge has a fixed HTTP/2 request header list limit of 64 KiB.

Examples:

```bash
c4 relay --bind 127.0.0.1:8080
c4 relay --bind 127.0.0.1:8080 --upstream grid=server@ipc://server
c4 relay --edge-bind 0.0.0.0:8443 --advertise-url https://relay.example.org:8443
c4 relay --bind 127.0.0.1:8081 --relay-id relay-b --seeds http://127.0.0.1:8080
```

Loopback edge listeners default to plaintext for a same-host reverse proxy. Cleartext listeners support HTTP/1.1 and HTTP/2 prior knowledge. TLS listeners negotiate `h2` or `http/1.1` with ALPN. Select an explicit certificate and key, an automatically generated identity, or plaintext. The relay prints the bound addresses and the dialable edge URL. Give it `--advertise-url` for a public hostname or IP when binding a wildcard. Without that setting, a wildcard produces a same-family loopback URL.

Automatic TLS generates `edge-cert.pem` and `edge-key.pem` in the state directory. The directory and generated files use Unix modes `0700` and `0600` or a protected Windows DACL for the current TokenUser. On Windows, a pre-existing directory fails verification if it carries inherited ACEs (such as `SYSTEM` or `Administrators`); pre-create a trusted parent directory and pass a non-existent dedicated leaf subdirectory as `--state-dir` so `c4` creates it with the required protected TokenUser-only DACL and reuses it across restarts. Each relay needing a distinct identity uses a separate state directory. The leaf certificate includes the advertised host, configured SANs, the non-wildcard edge IP and loopback names and addresses. Subsequent starts reuse the files and print the same leaf DER fingerprint. Configure clients with `C2_RELAY_CERT_SHA256=sha256:<hex>` for a pinned identity or `C2_RELAY_CA_CERT` for a custom PEM trust root. Configure Host registration with the loopback URL.

Use `--dry-run` to validate and print the resolved listener and TLS options, budgets, slot limit, request body idle timeout, control timeout, effective `portmapper=enabled` or `portmapper=disabled` setting, and statically validated `--upstream` targets. Both timeouts are printed with or without `--edge-bind`. Dry-run keeps configured ports, including `0`, and exits before opening listeners, loading or generating certificates, or contacting upstreams.

Each `--upstream` target is statically validated (route name, `server_id`, `ipc://` address, and unique route name) before opening any listener; invalid specifications fail startup immediately. Once listeners are open, the relay runs one immediate adoption pass bounded to 1 second per target before printing `C-Two relay listening at ...`, so already-ready Hosts are registered before startup reports ready. If a target is not yet running, reachable, or open, a background supervisor keeps retrying transient failures (using `--control-timeout-secs` per attempt) with jittered exponential backoff from 1 to 30 seconds and no retry limit, stopping cleanly on relay shutdown. Protocol version mismatches, mismatched `server_id` at the address, invalid exported contracts, or a contract change after a previously adopted upstream restarts log an error and terminate that intent instead of retrying blindly. Anchor registration (`prepare/commit/open`) takes precedence: `--upstream` only adopts already-opened routes, never preempts another live owner, and `POST /_admin/unregister` for a registered route (or matching recent tombstone) pauses the matching `(name, server_id)` intent (`POST /_admin/unregister` returns HTTP 404 when neither a live route nor a matching tombstone exists).

`--control-timeout-secs` accepts positive finite seconds, including fractions that round to at least one nanosecond. Each relay applies its own control timeout independently of the client's deadline. A client with a longer deadline can receive HTTP `502` when a relay's control wait expires. [Relay configuration](../docs/reference/configuration.md#relay-and-bridge)

```bash
c4 relay --bind 127.0.0.1:9999 --memory-budget-bytes 134217728 --dry-run
```

The relay freezes one role domain at startup, shared by all business forwards and upstream IPC connections, including reconnects. Its memory budget `M` covers request bodies, forwarding windows and upstream IPC storage. The first reservation may wait for capacity. Pre-admission error replies have a bounded control response if memory is unavailable. A response reuses its reserved download window across slices. Capacity refusal returns HTTP 503 for exhausted call slots and leaves the route registered. A positive call limit with zero memory is invalid. [Relay memory policy](../docs/reference/memory-policy.md#standalone-relay)

Each forwarding transaction owns its input and upstream operation after its HTTP waiter disconnects. Disconnecting cancels nothing for a unary call; for a server stream the relay submits cancellation upstream when the caller drops the response. Ctrl+C closes admission, ends the server streams the relay forwards between their steps with `CallCancelled` naming relay shutdown, and waits for actual forwarding completion and native-client cleanup; unary calls already forwarded still finish. A resource method that never returns, or a stream client that has stopped reading, can keep shutdown pending.

```bash
c4 relay --bind 127.0.0.1:8080 --memory-budget-bytes 134217728 --file-spill-budget-bytes 268435456 --call-max-outstanding 128
```

The relay evicts unreferenced upstream IPC connections after 60 seconds without stopping the Host. Reconnect preserves full contract and server/instance identity validation; it does not replay ambiguous data-plane failures. Before a call hands its input to a transport, Core acquires the client's route again at most once, under that call's deadline, when its target is known to be gone; this bound is fixed and is not configurable through SDK settings. See the [memory policy](../docs/reference/memory-policy.md) for lazy allocation, fallback and retained-owner accounting.

When running normally, `c4 relay` installs a Ctrl+C handler and stops the relay cleanly on interrupt.

`c4 relay` also serves resource-owned topic subscriptions ([ADR 0005](../docs/decisions/0005-publish-subscribe.md)). Each local route's declared topics become available at `POST /_c2/topics/subscribe?route=<pct>&topic=<pct>` with `application/vnd.c-two.topic-stream;version=2`. The relay opens one shared upstream IPC subscription per registration and topic and fans out a single budgeted copy to all downstream HTTP subscribers, including across two-tier cross-relay hops. Ctrl+C ends forwarded subscriptions with `CallCancelled` naming relay shutdown after the frame each subscriber already selected. See [relay topic forwarding](../docs/reference/contracts-and-routing.md#relay-topic-forwarding).

## Bridge

Run `c4 bridge` on a reachable machine to give relay endpoints a common place to discover addresses and forward encrypted packets when a direct link is unavailable. It accepts authenticated bridge clients over HTTPS and offers QUIC address discovery over UDP. It retains the token's SHA-256 digest and its TLS identity.

| Option | Environment | Default |
|---|---|---|
| `--bind` | `C2_BRIDGE_BIND` | `0.0.0.0:8443` |
| `--quic-bind` | `C2_BRIDGE_QUIC_BIND` | `0.0.0.0:7842`, set `off` to disable |
| `--tls-cert`, `--tls-key` | `C2_BRIDGE_TLS_CERT`, `C2_BRIDGE_TLS_KEY` | Generated self-signed identity. Supply both for an explicit PEM chain and key. |
| `--state-dir` | `C2_BRIDGE_STATE_DIR` | `~/.c4-bridge` |
| `--token` | `C2_BRIDGE_TOKEN` | Generated and persisted; an explicit token must be printable ASCII without whitespace |

Startup prints the `--bridge` URL, certificate fingerprint and the path to the owner-only `bridge-token` file. Explicit token configuration prints `Bridge token: using configured value`. Stdout never includes the token value. Replace `<HOST>` in the URL with a reachable address when present. A generated identity uses `bridge-cert.pem` and `bridge-key.pem`, and the token file contains 64 lowercase hex digits. The private directory and files persist across restarts; on Windows, pre-create a trusted parent directory and pass a non-existent dedicated leaf subdirectory as `--state-dir` so `c4` creates it with the required protected TokenUser-only DACL (pre-existing directories carrying inherited ACEs fail verification). Supply `--dry-run` to resolve settings without opening sockets or generating files. Dry-run prints `token=explicit` or `token=auto`. Ctrl+C stops the server.

The bridge samples packet drops every five seconds. When drops increase, it logs the increment and running total for each of the two counters, packet drops during delivery and drops at the recipient queue.

Treat `bridge_token` as a private operational credential and share it securely with authorized relay operators. To rotate an automatic token, stop the bridge, remove only `bridge-token` and restart it to generate a replacement. For an explicit token, update `--token` or `C2_BRIDGE_TOKEN` and restart the bridge. Update `--bridge-token` or `C2_RELAY_BRIDGE_TOKEN` and restart every relay using the bridge.

On a public host, restrict inbound TCP 8443 and UDP 7842 to the required sources where possible. Use `--quic-bind off` when QUIC address discovery is unnecessary. Run the bridge under a dedicated non-root account and set a `LimitNOFILE` appropriate for the expected connection count when using systemd. Startup enables tracing (default `info`), emitting `c2_mesh::bridge` audit events for allowed connections (`endpoint_id`, `connection_id`), 5-second rate-limited denials (`endpoint_id`, `connection_id`, `reason`, `suppressed`), and disconnects (`endpoint_id`, `connection_id`, `duration_ms`) without logging tokens, full URIs, or HTTP headers, while suppressing noisy upstream HTTP/stream targets. Set `RUST_LOG=c2_mesh::bridge=warn` to focus on the bridge's rate-limited connection denial warnings.

A relay uses `--bridge 'https://host:8443?pin=<64-lower-hex>&quic=off'` with the bridge token. Omit `pin` for a publicly trusted certificate. The default address discovery port is 7842. Set `quic=<port>` for another port or `quic=off` to disable it. Keep the cluster secret on the relays so they can authenticate each other end to end. Relay dry-run reports both credentials as set or unset.

Relay startup stores `mesh-key.ed25519` in its private state directory and prints an `iroh://<endpoint-id>` seed for other relays. With a shared bridge, the endpoint ID is sufficient to reach a relay behind NAT. For a direct seed without a bridge, append a reachable `@<ip:port>` hint. The default relay ID derives from the persistent endpoint key. Keep `--state-dir` and its key across restarts so the relay can rejoin with the same identity. On rejoin, peers exchange route state in both directions. An authenticated join with a new in-memory instance ID closes connections left by the previous process, including active data streams. A control reconnect with the same instance ID lets active data streams drain.

If you replace the key or start with an empty `--state-dir` while reusing an explicit `--relay-id`, peers that remember the old endpoint will reject the join. Stop the old relay, wait until it is Suspect or Dead, then retire the old membership with `c3 registry force-leave <relay_id> --relay <local_control_url>` or the local `POST /_admin/force-leave` before joining with the new key. [Registration, mesh resolution, and peer state](../docs/reference/contracts-and-routing.md#registration-mesh-resolution-and-peer-state)

Mesh 12 bootstraps and exchanges routes over authenticated iroh connections across machines. Upgrade relays in the same mesh together. Relays use their shared cluster secret to authenticate each other and keep peer control and RPC data on separate QUIC connections. iroh prefers a direct UDP path and forwards encrypted traffic through the bridge over HTTPS/WebSocket when direct connectivity fails. Iroh data streams use bounded zstd compression when codec memory is available; unary bodies below 4 KiB and loopback HTTP remain uncompressed. HTTP seeds and `/_peer/*` are available on the loopback control listener for local meshes. [ADR 0008](../docs/decisions/0008-relay-tls-http2-and-iroh-mesh.md)

SDK clients need only the HTTP(S) URL of a relay anchor. If a route is reachable only over iroh, or the edge directs the client through the anchor, discovery sets `proxy_via_anchor: true`. The client uses its configured anchor URL, including any reverse proxy path prefix and TLS trust. The anchor forwards to the route owner, which connects to the Host over IPC. [Relay discovery and forwarding](../docs/reference/contracts-and-routing.md#relay-discovery-and-forwarding)

## Development

```bash
cargo test --locked --manifest-path conduit/Cargo.toml
```
