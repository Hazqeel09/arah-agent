//! Zero-build responsive Web & Mobile remote console served directly by `ArahDaemon`.
//! Designed in product register: tinted neutral surfaces, restrained accent, semantic state dots,
//! live `Ctrl/Cmd+K` RPC command palette, light/dark toggle, and URL-token history scrubbing.

pub const WEB_CONSOLE_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>arah-agent Remote Console</title>
<style>
  :root {
    --bg: #0f1217;
    --surface: #161b22;
    --surface-2: #1c222c;
    --border: #283140;
    --border-strong: #374357;
    --fg: #e7ecf3;
    --muted: #8f9cad;
    --dim: #667385;
    --accent: #5cb6f9;
    --ok: #4cc990;
    --warn: #e5ad4d;
    --err: #e4697a;
    --sel: #222b38;
    --code-bg: #11161d;
    --radius: 8px;
    --font-sans: -apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif;
    --font-mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  }
  [data-theme="light"] {
    --bg: #f4f6f9;
    --surface: #ffffff;
    --surface-2: #eef2f6;
    --border: #d5dce6;
    --border-strong: #b9c4d4;
    --fg: #181e28;
    --muted: #556275;
    --dim: #7b889b;
    --accent: #0b63ce;
    --ok: #14854f;
    --warn: #b36b00;
    --err: #c4262e;
    --sel: #e4ecf7;
    --code-bg: #f0f3f7;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0;
    font-family: var(--font-sans);
    font-size: 14px;
    line-height: 1.5;
    background: var(--bg);
    color: var(--fg);
  }
  .topbar {
    position: sticky;
    top: 0;
    z-index: 10;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 10px 20px;
    background: var(--surface);
    border-bottom: 1px solid var(--border);
  }
  .brand-group { display: flex; align-items: center; gap: 10px; }
  .brand { font-weight: 650; font-size: 15px; letter-spacing: 0.01em; }
  .dot {
    width: 8px; height: 8px; border-radius: 50%; display: inline-block;
    background: var(--dim);
  }
  .dot.ok { background: var(--ok); }
  .dot.warn { background: var(--warn); }
  .dot.err { background: var(--err); }
  .badge {
    font-size: 12px;
    font-family: var(--font-mono);
    padding: 2px 8px;
    border-radius: 999px;
    border: 1px solid var(--border);
    color: var(--muted);
    background: var(--surface-2);
  }
  .badge.ok { color: var(--ok); border-color: var(--border-strong); }
  .actions { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }
  button {
    font-family: inherit;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg);
    background: var(--surface-2);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 5px 10px;
    cursor: pointer;
    transition: border-color 150ms ease-out, background-color 150ms ease-out;
  }
  button:hover { border-color: var(--border-strong); background: var(--sel); }
  button:focus-visible { outline: 2px solid var(--accent); outline-offset: 1px; }
  button.primary { border-color: var(--accent); color: var(--accent); }
  @media (prefers-reduced-motion: reduce) {
    * { transition: none !important; animation: none !important; }
  }
  kbd {
    font-family: var(--font-mono);
    font-size: 11px;
    padding: 1px 5px;
    border: 1px solid var(--border-strong);
    border-radius: 4px;
    color: var(--muted);
    margin-left: 6px;
  }
  .shell {
    max-width: 1180px;
    margin: 20px auto;
    padding: 0 20px 40px;
    display: grid;
    grid-template-columns: minmax(290px, 360px) 1fr;
    gap: 20px;
    align-items: start;
  }
  @media (max-width: 860px) {
    .shell { grid-template-columns: 1fr; padding: 0 14px 28px; }
  }
  .panel {
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    overflow: hidden;
  }
  .panel-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 10px 14px;
    border-bottom: 1px solid var(--border);
    background: var(--surface-2);
  }
  .panel-title {
    margin: 0;
    font-size: 12px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.05em;
    color: var(--muted);
  }
  .panel-body { padding: 14px; }
  .kv {
    display: grid;
    grid-template-columns: 132px 1fr;
    gap: 7px 10px;
    font-size: 13px;
  }
  .kv .k { color: var(--muted); }
  .kv .v { font-family: var(--font-mono); color: var(--fg); word-break: break-all; }
  .section-stack { display: flex; flex-direction: column; gap: 16px; }
  .field-row { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; margin-bottom: 10px; }
  select, input[type="text"] {
    font-family: var(--font-mono);
    font-size: 12px;
    background: var(--code-bg);
    color: var(--fg);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 6px 9px;
  }
  select:focus, input[type="text"]:focus { outline: 2px solid var(--accent); outline-offset: 1px; }
  .cmd-wrap {
    position: relative;
    background: var(--code-bg);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 10px 70px 10px 12px;
    font-family: var(--font-mono);
    font-size: 12px;
    overflow-x: auto;
    color: var(--fg);
    white-space: pre-wrap;
    word-break: break-all;
  }
  .copy-btn {
    position: absolute;
    top: 7px;
    right: 7px;
    font-size: 11px;
    padding: 3px 8px;
  }
  details summary {
    cursor: pointer;
    font-size: 12px;
    color: var(--muted);
    margin-top: 12px;
    user-select: none;
  }
  pre {
    background: var(--code-bg);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 10px 12px;
    font-family: var(--font-mono);
    font-size: 12px;
    color: var(--muted);
    overflow-x: auto;
    margin: 8px 0 0;
  }
  .rpc-list {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin-top: 10px;
  }
  .rpc-chip {
    font-family: var(--font-mono);
    font-size: 11px;
    padding: 3px 8px;
    border-radius: 5px;
    background: var(--surface-2);
    border: 1px solid var(--border);
    color: var(--muted);
    cursor: pointer;
  }
  .rpc-chip:hover, .rpc-chip.active {
    border-color: var(--accent);
    color: var(--accent);
    background: var(--sel);
  }
  .meta { font-size: 12px; color: var(--muted); margin: 0 0 10px; }
  .palette-backdrop {
    position: fixed;
    inset: 0;
    background: rgba(8, 10, 14, 0.55);
    display: none;
    align-items: flex-start;
    justify-content: center;
    padding-top: 11vh;
    z-index: 40;
  }
  .palette-backdrop.open { display: flex; }
  .palette {
    width: min(560px, 92vw);
    background: var(--surface);
    border: 1px solid var(--border-strong);
    border-radius: 10px;
    overflow: hidden;
  }
  .palette input {
    width: 100%;
    border: none;
    border-bottom: 1px solid var(--border);
    border-radius: 0;
    padding: 12px 14px;
    font-size: 13px;
    background: var(--surface);
  }
  .palette input:focus { outline: none; }
  .palette-items { max-height: 310px; overflow-y: auto; padding: 6px; }
  .palette-row {
    display: flex;
    justify-content: space-between;
    gap: 12px;
    padding: 7px 10px;
    border-radius: 6px;
    cursor: pointer;
    font-size: 13px;
  }
  .palette-row[aria-selected="true"] { background: var(--sel); }
  .palette-row .name { font-family: var(--font-mono); color: var(--accent); }
  .palette-row .desc { color: var(--muted); font-size: 12px; text-align: right; }
</style>
</head>
<body>
  <header class="topbar">
    <div class="brand-group">
      <span class="dot" id="status-dot" aria-hidden="true"></span>
      <span class="brand">arah-agent</span>
      <span class="badge ok" id="proto-pill">arah-e2ee-v2</span>
      <span class="badge" id="profile-pill">loading</span>
    </div>
    <div class="actions">
      <span class="meta" id="health" style="margin:0">Checking daemon...</span>
      <button id="palette-btn" type="button">Commands<kbd>Ctrl+K</kbd></button>
      <button id="theme-btn" type="button">Theme</button>
      <button id="refresh-btn" type="button">Refresh</button>
    </div>
  </header>

  <main class="shell">
    <section class="panel" aria-label="Daemon telemetry">
      <div class="panel-head">
        <h2 class="panel-title">Daemon Telemetry</h2>
        <span class="meta" id="last-sync" style="margin:0">--:--:--</span>
      </div>
      <div class="panel-body">
        <div class="kv">
          <div class="k">State</div><div class="v" id="kv-state">checking</div>
          <div class="k">Profile</div><div class="v" id="kv-profile">-</div>
          <div class="k">Protocol</div><div class="v" id="kv-proto">arah-e2ee-v2</div>
          <div class="k">E2EE Enforced</div><div class="v" id="kv-e2ee">true</div>
          <div class="k">Connected Peers</div><div class="v" id="kv-peers">0</div>
          <div class="k">Event Gen</div><div class="v" id="kv-gen">-</div>
          <div class="k">Idle Hibernate</div><div class="v" id="kv-hib">-</div>
        </div>
        <details>
          <summary>Raw /health JSON</summary>
          <pre id="status-json">Loading /health ...</pre>
        </details>
      </div>
    </section>

    <div class="section-stack">
      <section class="panel" aria-label="Encrypted RPC builder">
        <div class="panel-head">
          <h2 class="panel-title">Authenticated E2EE v2 RPC Builder</h2>
          <span class="badge">X25519 + HKDF-SHA256 + AES-256-GCM</span>
        </div>
        <div class="panel-body">
          <p class="meta">All control RPCs require authenticated E2EE v2 handshake over loopback, LAN, or Tailscale. Select an RPC method or press Ctrl+K:</p>
          <div class="field-row">
            <select id="rpc-method" aria-label="RPC method"></select>
            <input id="rpc-params" type="text" value="{}" aria-label="RPC JSON params" style="flex:1;min-width:180px" />
          </div>
          <div class="cmd-wrap">
            <span id="cli-cmd"></span>
            <button class="copy-btn" data-copy="cli-cmd" type="button">Copy</button>
          </div>
          <div class="rpc-list" id="rpc-chips"></div>
        </div>
      </section>

      <section class="panel" aria-label="Decision gates and remote approvals">
        <div class="panel-head">
          <h2 class="panel-title">First-Write-Wins Decision Gates &amp; Provenance</h2>
          <span class="badge">Atomic SQLite WAL · arah-pce-v1</span>
        </div>
        <div class="panel-body">
          <p class="meta" id="mixed-warn" style="display:none;color:var(--warn)">Warning: page is served over HTTPS; ensure wss:// is used for E2EE WebSocket connections.</p>
          <p class="meta">Approve or reject pending high-impact agent actions atomically from any paired workstation or phone, or audit proof-carrying bundles offline:</p>
          <div class="field-row">
            <input id="gate-id" type="text" value="gate_deploy" aria-label="Gate ID" style="width:160px" />
            <select id="gate-decision" aria-label="Decision">
              <option value="approve">approve</option>
              <option value="reject">reject</option>
            </select>
            <input id="gate-decider" type="text" value="mobile" aria-label="Decider name" style="width:120px" />
          </div>
          <div class="cmd-wrap">
            <span id="gate-cmd"></span>
            <button class="copy-btn" data-copy="gate-cmd" type="button">Copy</button>
          </div>
          <div class="cmd-wrap" style="margin-top:8px">
            <span id="proof-cmd">arah-agent tape verify-bundle .arah-agent/proof_bundles/&lt;bundle&gt;.json</span>
            <button class="copy-btn" data-copy="proof-cmd" type="button">Copy</button>
          </div>
        </div>
      </section>
    </div>
  </main>

  <div class="palette-backdrop" id="palette-backdrop" role="dialog" aria-modal="true" aria-label="Command palette">
    <div class="palette">
      <input id="palette-input" type="text" placeholder="Filter E2EE v2 RPC commands..." autocomplete="off" />
      <div class="palette-items" id="palette-items" role="listbox"></div>
    </div>
  </div>

  <script>
    // Orca-grade security hygiene: scrub any accidental token query/hash from browser history immediately
    if (location.search || location.hash) {
      try { history.replaceState(null, '', location.pathname); } catch (_) {}
    }

    const RPCS = [
      ['doctor', '{}', 'Full environment, Lean 4 & venv health check'],
      ['status', '{}', 'Daemon status, profile & uptime'],
      ['inspect', '{}', 'Loaded plugins, chains, tools & guards'],
      ['list_guards', '{}', 'Locked monotonic security & scientific guards'],
      ['list_gates', '{}', 'List active & decided SQLite decision gates'],
      ['list_tools', '{}', 'List all registered tools'],
      ['call_tool', '{"name":"watchdog_status","arguments":{}}', 'Invoke any tool directly'],
      ['vfs_read', '{"uri":"tape://list"}', 'Read internal VFS URI'],
      ['list_sessions', '{}', 'List workspace JSONL sessions'],
      ['list_subagents', '{}', 'Inspect child subagents & inbox'],
      ['list_tasks', '{}', 'List SQLite WAL fleet DAG tasks'],
      ['create_task', '{"run_id":"r1","title":"verify"}', 'Enqueue fleet DAG task'],
      ['open_gate', '{"run_id":"r1","gate_id":"g1","prompt":"Proceed?","ttl_ms":60000}', 'Open TTL decision gate'],
      ['decide_gate', '{"gate_id":"g1","decision":"approve","decider":"remote"}', 'Atomic first-write-wins gate decision'],
      ['expire_gates', '{}', 'Expire timed-out decision gates'],
      ['poll_events', '{"cursor":{"generation":0,"seq":0},"limit":100}', 'Cursor-replay bounded event stream'],
      ['list_peers', '{}', 'Show connected E2EE peers'],
      ['issue_peer_ticket', '{"ttl_s":120}', 'Mint single-use pairing ticket'],
      ['tape_verify', '{"graph":{}}', 'Verify TapeGraphIR structurally'],
      ['run_prompt', '{"prompt":"Summarize workspace status"}', 'Run prompt turn on daemon']
    ];

    function shQuote(s) {
      return "'" + String(s).replace(/'/g, "'\\''") + "'";
    }

    const wsUrl = (location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/ws';
    if (location.protocol === 'https:' && wsUrl.startsWith('ws://')) {
      const mw = document.getElementById('mixed-warn');
      if (mw) mw.style.display = 'block';
    }
    const methodSel = document.getElementById('rpc-method');
    const paramsInput = document.getElementById('rpc-params');
    const chipsEl = document.getElementById('rpc-chips');

    function updateCliCmd() {
      const m = methodSel.value;
      const p = paramsInput.value.trim() || '{}';
      const base = 'arah-agent connect --url ' + wsUrl + ' --token <PAIRING_TOKEN> --method ' + m;
      document.getElementById('cli-cmd').textContent = p === '{}' ? base : base + ' --params ' + shQuote(p);
      for (const chip of chipsEl.querySelectorAll('.rpc-chip')) {
        chip.classList.toggle('active', chip.dataset.method === m);
      }
    }

    function updateGateCmd() {
      const gid = document.getElementById('gate-id').value.trim() || 'gate_1';
      const dec = document.getElementById('gate-decision').value;
      const who = document.getElementById('gate-decider').value.trim() || 'mobile';
      const payload = JSON.stringify({ gate_id: gid, decision: dec, decider: who });
      document.getElementById('gate-cmd').textContent =
        'arah-agent connect --url ' + wsUrl + ' --token <PAIRING_TOKEN> --method decide_gate --params ' + shQuote(payload);
    }

    RPCS.forEach(([name, defParams]) => {
      const opt = document.createElement('option');
      opt.value = name;
      opt.textContent = name;
      methodSel.appendChild(opt);

      const chip = document.createElement('button');
      chip.type = 'button';
      chip.className = 'rpc-chip';
      chip.dataset.method = name;
      chip.textContent = name;
      chip.addEventListener('click', () => {
        methodSel.value = name;
        paramsInput.value = defParams;
        updateCliCmd();
      });
      chipsEl.appendChild(chip);
    });

    methodSel.addEventListener('change', () => {
      const found = RPCS.find(r => r[0] === methodSel.value);
      if (found) paramsInput.value = found[1];
      updateCliCmd();
    });
    paramsInput.addEventListener('input', updateCliCmd);
    ['gate-id', 'gate-decision', 'gate-decider'].forEach(id =>
      document.getElementById(id).addEventListener('input', updateGateCmd)
    );
    updateCliCmd();
    updateGateCmd();

    document.querySelectorAll('.copy-btn').forEach(btn => {
      btn.addEventListener('click', async () => {
        const target = document.getElementById(btn.dataset.copy);
        if (!target) return;
        try {
          await navigator.clipboard.writeText(target.textContent);
          btn.textContent = 'Copied';
          setTimeout(() => { btn.textContent = 'Copy'; }, 1200);
        } catch (_) {
          btn.textContent = 'Select';
          setTimeout(() => { btn.textContent = 'Copy'; }, 1200);
        }
      });
    });

    // Theme toggle honoring OS preference + clear state label
    const themeBtn = document.getElementById('theme-btn');
    function syncThemeLabel() {
      const isLight = document.documentElement.getAttribute('data-theme') === 'light';
      themeBtn.textContent = isLight ? 'Theme: Light' : 'Theme: Dark';
    }
    const storedTheme = localStorage.getItem('arah_console_theme');
    const prefersLight = window.matchMedia && window.matchMedia('(prefers-color-scheme: light)').matches;
    if (storedTheme === 'light' || (!storedTheme && prefersLight)) {
      document.documentElement.setAttribute('data-theme', 'light');
    }
    syncThemeLabel();
    themeBtn.addEventListener('click', () => {
      const cur = document.documentElement.getAttribute('data-theme') === 'light' ? 'dark' : 'light';
      if (cur === 'light') document.documentElement.setAttribute('data-theme', 'light');
      else document.documentElement.removeAttribute('data-theme');
      syncThemeLabel();
      try { localStorage.setItem('arah_console_theme', cur); } catch (_) {}
    });

    // Live Ctrl/Cmd+K Command Palette
    const backdrop = document.getElementById('palette-backdrop');
    const palInput = document.getElementById('palette-input');
    const palItems = document.getElementById('palette-items');
    let palMatches = RPCS.slice();
    let palIdx = 0;

    function renderPalette() {
      const q = palInput.value.trim().toLowerCase();
      palMatches = RPCS.filter(([m, _, d]) => !q || m.includes(q) || d.toLowerCase().includes(q));
      if (palIdx >= palMatches.length) palIdx = 0;
      palItems.innerHTML = '';
      palMatches.forEach(([m, defP, d], i) => {
        const row = document.createElement('div');
        row.className = 'palette-row';
        row.setAttribute('role', 'option');
        row.setAttribute('aria-selected', String(i === palIdx));
        const nameEl = document.createElement('span');
        nameEl.className = 'name';
        nameEl.textContent = m;
        const descEl = document.createElement('span');
        descEl.className = 'desc';
        descEl.textContent = d;
        row.appendChild(nameEl);
        row.appendChild(descEl);
        row.addEventListener('mousemove', () => { palIdx = i; updatePaletteSelection(); });
        row.addEventListener('mousedown', (e) => {
          e.preventDefault();
          methodSel.value = m;
          paramsInput.value = defP;
          updateCliCmd();
          closePalette();
        });
        palItems.appendChild(row);
      });
    }
    function updatePaletteSelection() {
      Array.from(palItems.children).forEach((el, i) => {
        const active = i === palIdx;
        el.setAttribute('aria-selected', String(active));
        if (active) el.scrollIntoView({ block: 'nearest' });
      });
    }
    function openPalette() {
      backdrop.classList.add('open');
      palInput.value = '';
      palIdx = 0;
      renderPalette();
      palInput.focus();
    }
    function closePalette() { backdrop.classList.remove('open'); }
    document.getElementById('palette-btn').addEventListener('click', openPalette);
    backdrop.addEventListener('click', (e) => { if (e.target === backdrop) closePalette(); });
    palInput.addEventListener('input', () => { palIdx = 0; renderPalette(); });
    palInput.addEventListener('keydown', (e) => {
      if (e.key === 'Escape') { closePalette(); return; }
      if (e.key === 'ArrowDown' && palMatches.length) { e.preventDefault(); palIdx = (palIdx + 1) % palMatches.length; updatePaletteSelection(); }
      if (e.key === 'ArrowUp' && palMatches.length) { e.preventDefault(); palIdx = (palIdx - 1 + palMatches.length) % palMatches.length; updatePaletteSelection(); }
      if (e.key === 'Enter' && palMatches[palIdx]) {
        e.preventDefault();
        methodSel.value = palMatches[palIdx][0];
        paramsInput.value = palMatches[palIdx][1];
        updateCliCmd();
        closePalette();
      }
    });
    window.addEventListener('keydown', (e) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault();
        if (backdrop.classList.contains('open')) closePalette(); else openPalette();
      }
    });

    let inFlight = false;
    async function refreshHealth() {
      if (inFlight) return;
      inFlight = true;
      const dot = document.getElementById('status-dot');
      try {
        const res = await fetch('/health', { cache: 'no-store' });
        const data = await res.json();
        document.getElementById('status-json').textContent = JSON.stringify(data, null, 2);
        const prof = data.profile || 'core';
        document.getElementById('profile-pill').textContent = prof;
        document.getElementById('kv-profile').textContent = prof;
        document.getElementById('kv-proto').textContent = data.protocol || 'arah-e2ee-v2';
        document.getElementById('kv-e2ee').textContent = String(Boolean(data.require_e2ee));
        document.getElementById('kv-peers').textContent = String(data.connected_peers ?? 0);
        document.getElementById('kv-gen').textContent = String(data.event_generation ?? '-');
        document.getElementById('kv-hib').textContent = (data.idle_hibernation_minutes ?? 0) + ' min';
        const shutting = Boolean(data.shutting_down);
        document.getElementById('kv-state').textContent = shutting ? 'Shutting down (503)' : 'Online';
        document.getElementById('health').textContent = shutting ? 'Shutting down (503)' : 'Online';
        dot.className = 'dot ' + (shutting ? 'warn' : 'ok');
        document.getElementById('last-sync').textContent = new Date().toLocaleTimeString();
      } catch (e) {
        document.getElementById('health').textContent = 'Offline';
        document.getElementById('kv-state').textContent = 'Offline';
        dot.className = 'dot err';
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
