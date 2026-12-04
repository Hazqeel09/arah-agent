//! Zero-build responsive Web & Mobile remote console served directly by `ArahDaemon`.

pub const WEB_CONSOLE_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>arah-agent — Remote Control Console</title>
<style>
  :root {
    --bg: #0b0e14; --panel: #131822; --panel-alt: #0f141d; --border: #232c3d;
    --text: #e6edf5; --muted: #8b9bb4; --accent: #59c2ff; --ok: #3ad996; --warn: #ffb454; --err: #ff6b6b;
  }
  * { box-sizing: border-box; }
  body { margin: 0; font-family: ui-sans-serif, system-ui, -apple-system, sans-serif; background: var(--bg); color: var(--text); }
  header { display: flex; flex-wrap: wrap; gap: 10px; align-items: center; justify-content: space-between; padding: 14px 20px; border-bottom: 1px solid var(--border); background: var(--panel); }
  .brand { font-weight: 700; letter-spacing: 0.03em; display: flex; align-items: center; gap: 10px; }
  .pill { font-size: 12px; padding: 3px 9px; border-radius: 999px; border: 1px solid var(--border); color: var(--ok); }
  .pill.warn { color: var(--warn); }
  main { max-width: 1120px; margin: 20px auto; padding: 0 16px; display: grid; gap: 16px; grid-template-columns: repeat(auto-fit, minmax(320px, 1fr)); }
  .card { background: var(--panel); border: 1px solid var(--border); border-radius: 12px; padding: 16px; }
  .card.wide { grid-column: 1 / -1; }
  h2 { margin: 0 0 10px 0; font-size: 14px; color: var(--accent); text-transform: uppercase; letter-spacing: 0.06em; display: flex; justify-content: space-between; align-items: center; }
  pre { background: #090c11; padding: 12px; border-radius: 8px; overflow-x: auto; font-size: 12px; color: var(--muted); margin: 8px 0; border: 1px solid #1a2230; }
  code { color: var(--accent); }
  .meta { font-size: 13px; color: var(--muted); line-height: 1.5; }
  .row { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; margin-top: 8px; }
  button { background: var(--panel-alt); color: var(--text); border: 1px solid var(--border); border-radius: 8px; padding: 6px 12px; font-size: 12px; cursor: pointer; }
  button:hover { border-color: var(--accent); color: var(--accent); }
  .kv { display: grid; grid-template-columns: 140px 1fr; gap: 6px 10px; font-size: 13px; margin-top: 8px; }
  .kv .k { color: var(--muted); }
  .kv .v { color: var(--text); font-family: ui-monospace, SFMono-Regular, monospace; word-break: break-all; }
</style>
</head>
<body>
  <header>
    <div class="brand">arah-agent <span class="pill" id="proto-pill">E2EE v2 · Private-by-Default</span></div>
    <div class="row" style="margin-top:0">
      <span class="meta" id="health">Checking daemon...</span>
      <button id="refresh-btn" type="button">Refresh</button>
    </div>
  </header>
  <main>
    <section class="card">
      <h2>Daemon Health <span class="meta" id="last-sync">—</span></h2>
      <div class="kv">
        <div class="k">Profile</div><div class="v" id="kv-profile">—</div>
        <div class="k">Protocol</div><div class="v" id="kv-proto">—</div>
        <div class="k">E2EE Required</div><div class="v" id="kv-e2ee">—</div>
        <div class="k">Connected Peers</div><div class="v" id="kv-peers">0</div>
        <div class="k">Event Generation</div><div class="v" id="kv-gen">—</div>
        <div class="k">Idle Hibernate</div><div class="v" id="kv-hib">—</div>
        <div class="k">State</div><div class="v" id="kv-state">—</div>
      </div>
      <pre id="status-json">Loading /health ...</pre>
    </section>
    <section class="card">
      <h2>Encrypted CLI &amp; Mobile Connect</h2>
      <p class="meta">All control RPCs require authenticated <code>arah-e2ee-v2</code> (X25519 + HKDF-SHA256 + AES-256-GCM directional replay-proof frames):</p>
      <pre id="cli-cmd">arah-agent connect --url ws://&lt;host&gt;:&lt;port&gt;/ws --token &lt;PAIRING_TOKEN&gt; --method doctor</pre>
      <p class="meta">Supported authenticated RPC methods: <code>status</code>, <code>doctor</code>, <code>inspect</code>, <code>list_tools</code>, <code>call_tool</code>, <code>vfs_read</code>, <code>list_sessions</code>, <code>list_subagents</code>, <code>list_tasks</code>, <code>create_task</code>, <code>open_gate</code>, <code>decide_gate</code>, <code>expire_gates</code>, <code>poll_events</code>, <code>list_peers</code>, <code>issue_peer_ticket</code>, <code>tape_verify</code>, <code>run_prompt</code>.</p>
    </section>
    <section class="card wide">
      <h2>Remote First-Write-Wins Decision Gates &amp; Fleet</h2>
      <p class="meta">Approve or reject high-impact remote actions atomically from any paired workstation or phone over Tailscale/LAN:</p>
      <pre id="gate-cmd">arah-agent connect --url ws://&lt;host&gt;:&lt;port&gt;/ws --token &lt;TOKEN&gt; --method decide_gate --params '{"gate_id":"&lt;GATE_ID&gt;","decision":"approve","decider":"mobile"}'</pre>
    </section>
  </main>
  <script>
    const wsUrl = (location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/ws';
    document.getElementById('cli-cmd').textContent = 'arah-agent connect --url ' + wsUrl + ' --token <PAIRING_TOKEN> --method doctor';
    document.getElementById('gate-cmd').textContent = 'arah-agent connect --url ' + wsUrl + ' --token <PAIRING_TOKEN> --method decide_gate --params \'{"gate_id":"<GATE_ID>","decision":"approve","decider":"mobile"}\'';

    let inFlight = false;
    async function refreshHealth() {
      if (inFlight) return;
      inFlight = true;
      try {
        const res = await fetch('/health', { cache: 'no-store' });
        const data = await res.json();
        document.getElementById('status-json').textContent = JSON.stringify(data, null, 2);
        document.getElementById('kv-profile').textContent = data.profile || 'core';
        document.getElementById('kv-proto').textContent = data.protocol || 'arah-e2ee-v2';
        document.getElementById('kv-e2ee').textContent = String(Boolean(data.require_e2ee));
        document.getElementById('kv-peers').textContent = String(data.connected_peers ?? 0);
        document.getElementById('kv-gen').textContent = String(data.event_generation ?? '—');
        document.getElementById('kv-hib').textContent = (data.idle_hibernation_minutes ?? 0) + ' min';
        document.getElementById('kv-state').textContent = data.shutting_down ? 'Shutting down (503)' : 'Online';
        document.getElementById('health').textContent = data.shutting_down ? 'Shutting down (503)' : 'Online · ' + (data.profile || 'core');
        document.getElementById('last-sync').textContent = new Date().toLocaleTimeString();
      } catch (e) {
        document.getElementById('health').textContent = 'Unavailable: ' + e;
        document.getElementById('kv-state').textContent = 'Offline';
      } finally {
        inFlight = false;
      }
    }
    document.getElementById('refresh-btn').addEventListener('click', refreshHealth);
    refreshHealth();
    setInterval(() => { if (!document.hidden) refreshHealth(); }, 5000);
  </script>
</body>
</html>
"#;
