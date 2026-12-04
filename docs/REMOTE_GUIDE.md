# Remote Access (E2EE v2) & Compute Fleet Guide

`arah-agent` is designed for safe remote scientific compute across laptops, workstations, Tailscale mesh nodes, and GPU pods (RunPod / SSH / custom recipes).

## 1. Private-by-Default Daemon & Directional E2EE v2 (`arah-e2ee-v2`)

Start the daemon on your workstation or GPU box:

```sh
arah-agent daemon --host 127.0.0.1 --port 7420
# Or on your Tailscale interface:
arah-agent daemon --host 100.x.y.z --port 7420
```

Security invariants enforced by `arah-remote`:

- **Private-by-Default IP Admission**: Only loopback (`127.0.0.1`, `::1`), RFC1918 private LANs, link-local, IPv6 ULA (`fc00::/7`), and Tailscale CGNAT (`100.64.0.0/10`) are accepted unless `remote.allow_public = true` is explicitly configured.
- **Transcript-Bound Directional X25519 + HKDF-SHA256 + AES-256-GCM**:
  - Ephemeral X25519 key exchange (`ClientHello` / `ServerHello`).
  - HKDF-SHA256 salt bound to `SHA256("arah-e2ee-v2|" || client_pub || server_pub || session_id)`.
  - Separate directional keys and IV bases (`c2s` vs `s2c`) defeat reflection attacks.
  - Strictly monotonic 64-bit sequence numbers + AAD binding (`arah-e2ee-v2|<session_id>|<dir>|<seq>`) defeat replay, truncation, protocol downgrade, and ciphertext tampering.
  - Plaintext RPC frames sent without completing the E2EE v2 handshake are rejected immediately.
- **Revocable Pairing Tokens & Single-Use Peer Tickets**: Long-lived pairing tokens can be revoked instantly; single-use peer tickets are consumed atomically on first handshake.
- **Fenced Graceful Shutdown**: Entering shutdown immediately returns `503 Service Unavailable` to new requests while existing sessions drain cleanly.
- **Zero-Build Web/Mobile Console**: Visit `http://<host>:<port>/` from any desktop or phone browser on your private network / Tailscale mesh.

Connect over authenticated E2EE v2 from a remote client:

```sh
arah-agent connect --url ws://100.x.y.z:7420/ws --token <PAIRING_TOKEN> --method status
arah-agent connect --url ws://100.x.y.z:7420/ws --token <PAIRING_TOKEN> --method call_tool --params '{"name":"watchdog_status","arguments":{}}'
```

## 2. RunPod / SSH Compute Driver Safety

`RunPodComputeDriver` (`crates/arah-runtime/src/compute.rs`) enforces empirical lessons from remote GPU campaigns:

- **MooseFS-safe `rsync`**: Always adds `--no-o --no-g --no-p` when `compute.moosefs_safe_rsync = true`.
- **Sibling package syncing**: Syncs declared `compute.sync_sibling_packages` (e.g., `["arah", "demotic"]`) alongside the workspace.
- **Stale artifact cleanup**: Prunes remote `*.incomplete` files before syncing.
- **Hard USD Budget Cap**: Refuses launch if `spent + projected > compute.runpod_max_usd_budget`.
- **Active `tmux` Teardown Guard**: Refuses pod teardown while active `tmux` training/folding sessions exist unless explicitly forced.

## 3. Compute Watchdog & 8-Invariant Hibernation

- `ComputeWatchdog` samples real Linux `/proc/meminfo`, `/proc/loadavg`, and `nvidia-smi` telemetry, flags CPU/RAM/VRAM politeness breaches, tracks `0%` GPU stalls (resetting cleanly on recovery), and catches silent CPU fallbacks (`gpu_util < 1%` with high CPU load).
- `HibernationController` checkpoints SQLite WAL, verifies zero running dispatches, zero open `DecisionGate`s, zero active `tmux`/GPU jobs, saved `TapeStore` metadata, and preserved pairing state before hibernating idle compute.
