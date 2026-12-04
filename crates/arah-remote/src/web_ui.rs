//! Zero-build, strict-CSP, live `arah-e2ee-v2` Web & Mobile Workspace Console (`WEB_CONSOLE_HTML`,
//! `WEB_CONSOLE_CSS`, `WEB_CONSOLE_JS`) + Antigravity MCP App (`MCP_APP_HTML`, `ui://arah-agent/console.html`).
//!
//! Architecture & craft:
//! - Modeled on `t3code` (3-pane thread/canvas/inspector layout, attached priority banner stack,
//!   quiet structural vs live streaming leaf split, OKLCH tinted neutrals, inset focus rings,
//!   stepped GPU-safe motion) & `impeccable` product register (zero slop, zero em-dashes).
//! - Unidirectional external store (`createStore` + pure `deriveViewModel` + explicit event dispatch):
//!   zero cascading effects, zero `innerHTML` XSS sinks, strict CSP (`script-src 'self'`).
//! - Byte-for-byte browser `arah-e2ee-v2` crypto (RFC 7748 X25519 + WebCrypto SHA-256 + HKDF-SHA256
//!   + directional AES-256-GCM with monotonic seq & AAD).

pub const WEB_CONSOLE_HTML: &str = r###"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>arah-agent Workspace</title>
  <link rel="stylesheet" href="/app.css" />
</head>
<body>
  <a class="skip-link" href="#composer-input">Skip to composer</a>

  <header class="topbar" role="banner">
    <div class="brand-group">
      <span class="dot" id="status-dot" aria-hidden="true"></span>
      <span class="brand">arah-agent</span>
      <span class="pill" id="profile-pill">loading</span>
      <span class="pill mono" id="e2ee-pill">disconnected</span>
    </div>
    <div class="topbar-actions">
      <span class="meta-text" id="provider-pill"></span>
      <button id="palette-btn" class="btn" type="button">Commands<kbd id="palette-kbd">Ctrl+K</kbd></button>
      <button id="theme-btn" class="btn" type="button">Theme: Dark</button>
      <button id="inspector-toggle-btn" class="btn" type="button" aria-pressed="true">Inspector</button>
    </div>
  </header>

  <section class="pair-bar" id="pair-bar" aria-label="E2EE v2 pairing">
    <div class="pair-inner">
      <label class="pair-label" for="pair-token">E2EE v2 Pairing Token</label>
      <input id="pair-token" class="input mono" type="password" placeholder="Paste pair_... or ticket_... from `arah-agent daemon`" autocomplete="off" />
      <button id="pair-connect-btn" class="btn primary" type="button">Connect E2EE</button>
      <span class="pair-hint" id="pair-status">All traffic uses X25519 + HKDF-SHA256 + AES-256-GCM.</span>
    </div>
  </section>

  <div class="workspace" id="workspace">
    <aside class="rail" id="rail-pane" aria-label="Sessions">
      <div class="pane-head">
        <h2 class="pane-title">Sessions</h2>
        <button id="new-session-btn" class="btn sm" type="button">+ New</button>
      </div>
      <div class="rail-search">
        <input id="session-filter" class="input sm" type="text" placeholder="Filter sessions..." aria-label="Filter sessions" autocomplete="off" />
      </div>
      <div class="session-list" id="session-list" role="list"></div>
      <div class="rail-foot">
        <div class="rail-stat"><span>Peers</span><span class="mono" id="stat-peers">0</span></div>
        <div class="rail-stat"><span>Pending Gates</span><span class="mono" id="stat-gates">0</span></div>
        <div class="rail-stat"><span>Guards</span><span class="mono" id="stat-guards">0</span></div>
      </div>
    </aside>

    <main class="canvas" id="canvas-pane" aria-label="Conversation">
      <div class="canvas-head">
        <div class="thread-meta">
          <span class="thread-title" id="active-thread-title">Connect to start or inspect a session</span>
          <span class="thread-sub mono" id="active-thread-id"></span>
        </div>
        <div class="canvas-controls">
          <button id="refresh-all-btn" class="btn sm" type="button">Sync</button>
        </div>
      </div>

      <div class="timeline" id="timeline" role="log" aria-live="polite">
        <div class="empty-state" id="empty-state">
          <h3>Verification-first workspace ready</h3>
          <p>Paste the pairing token from <code>arah-agent daemon</code> (or open the <code>#pair=</code> link) to stream live turns, review diffs, audit <code>arah-pce-v1</code> proofs, and approve Decision Gates atomically.</p>
        </div>
        <div id="timeline-entries"></div>
        <div id="stream-leaf" class="msg assistant streaming" hidden></div>
      </div>

      <div class="composer-dock">
        <div class="banner-stack" id="banner-stack" aria-live="polite"></div>
        <div class="slash-popover" id="slash-popover" role="listbox" hidden></div>
        <div class="composer-box">
          <textarea id="composer-input" rows="2" placeholder="Message arah-agent... (/ for commands, @ for files, Enter to send, Shift+Enter newline)" aria-label="Prompt composer"></textarea>
          <div class="composer-bar">
            <div class="composer-left">
              <label class="sr-only" for="effort-select">Reasoning effort</label>
              <select id="effort-select" class="select sm" title="Reasoning effort">
                <option value="off">Effort: off</option>
                <option value="low">Effort: low</option>
                <option value="medium">Effort: medium</option>
                <option value="high">Effort: high</option>
                <option value="max">Effort: max</option>
              </select>
              <span class="meta-text mono" id="composer-status"></span>
            </div>
            <div class="composer-right">
              <button id="stop-btn" class="btn danger sm" type="button" hidden>Stop</button>
              <button id="send-btn" class="btn primary sm" type="button">Send</button>
            </div>
          </div>
        </div>
      </div>
    </main>

    <aside class="inspector" id="inspector-pane" aria-label="Inspector">
      <div class="tab-bar" role="tablist" aria-label="Inspector views">
        <button class="tab active" role="tab" aria-selected="true" data-tab="gates" type="button">Gates <span class="tab-badge" id="gates-badge" hidden>0</span></button>
        <button class="tab" role="tab" aria-selected="false" data-tab="diffs" type="button">Diffs</button>
        <button class="tab" role="tab" aria-selected="false" data-tab="proofs" type="button">Proofs</button>
        <button class="tab" role="tab" aria-selected="false" data-tab="byos" type="button">BYOS</button>
        <button class="tab" role="tab" aria-selected="false" data-tab="rpc" type="button">RPC</button>
      </div>
      <div class="inspector-body" id="inspector-body"></div>
    </aside>
  </div>

  <nav class="mobile-nav" aria-label="Mobile view switch">
    <button class="mnav-btn" data-mobile="rail" type="button">Sessions</button>
    <button class="mnav-btn active" data-mobile="canvas" type="button">Chat</button>
    <button class="mnav-btn" data-mobile="inspector" type="button">Inspector</button>
  </nav>

  <div class="palette-backdrop" id="palette-backdrop" role="dialog" aria-modal="true" aria-label="Command palette" hidden>
    <div class="palette">
      <input id="palette-input" class="palette-input" type="text" placeholder="Type a command, session, or RPC..." autocomplete="off" aria-autocomplete="list" aria-controls="palette-items" />
      <div class="palette-items" id="palette-items" role="listbox"></div>
    </div>
  </div>

  <script src="/app.js"></script>
</body>
</html>
"###;

pub const WEB_CONSOLE_CSS: &str = r###":root {
  --bg: oklch(0.08 0.006 250);
  --rail-bg: oklch(0.10 0.007 250);
  --surface: oklch(0.14 0.008 250);
  --surface-2: oklch(0.18 0.010 250);
  --border: oklch(1 0 0 / 0.09);
  --border-strong: oklch(1 0 0 / 0.17);
  --fg: oklch(0.94 0.007 250);
  --muted: oklch(0.74 0.014 250);
  --dim: oklch(0.66 0.015 250);
  --accent: oklch(0.75 0.14 235);
  --ok: oklch(0.76 0.14 155);
  --warn: oklch(0.80 0.13 78);
  --err: oklch(0.70 0.17 18);
  --sel: oklch(0.22 0.022 242);
  --code-bg: oklch(0.11 0.008 250);
  --ins-bg: oklch(0.20 0.05 155);
  --del-bg: oklch(0.21 0.06 18);
  --radius: 8px;
  --font-sans: -apple-system, BlinkMacSystemFont, "Segoe UI", "Inter", system-ui, sans-serif;
  --font-mono: "SF Mono", "SFMono-Regular", Menlo, Monaco, Consolas, "Liberation Mono", monospace;
}

[data-theme="light"] {
  --bg: oklch(0.985 0.004 245);
  --rail-bg: oklch(0.960 0.006 245);
  --surface: oklch(0.992 0.003 245);
  --surface-2: oklch(0.940 0.008 245);
  --border: oklch(0.18 0.015 250 / 0.12);
  --border-strong: oklch(0.18 0.015 250 / 0.24);
  --fg: oklch(0.18 0.015 250);
  --muted: oklch(0.42 0.018 250);
  --dim: oklch(0.47 0.018 250);
  --accent: oklch(0.50 0.17 245);
  --ok: oklch(0.48 0.14 155);
  --warn: oklch(0.56 0.14 68);
  --err: oklch(0.50 0.18 22);
  --sel: oklch(0.90 0.030 242);
  --code-bg: oklch(0.952 0.006 245);
  --ins-bg: oklch(0.93 0.04 155);
  --del-bg: oklch(0.93 0.04 20);
}

*, *::before, *::after { box-sizing: border-box; }

html, body {
  margin: 0;
  height: 100%;
  background: var(--bg);
  color: var(--fg);
  font-family: var(--font-sans);
  font-size: 13.5px;
  line-height: 1.5;
  -webkit-font-smoothing: antialiased;
}

body {
  display: flex;
  flex-direction: column;
  overflow: hidden;
}

.sr-only {
  position: absolute;
  width: 1px;
  height: 1px;
  overflow: hidden;
  clip: rect(0 0 0 0);
  white-space: nowrap;
}

.skip-link {
  position: absolute;
  left: -9999px;
  top: 6px;
  z-index: 60;
  background: var(--accent);
  color: var(--bg);
  padding: 6px 10px;
  border-radius: 6px;
  text-decoration: none;
  font-weight: 600;
}
.skip-link:focus { left: 10px; }

.mono { font-family: var(--font-mono); font-variant-numeric: tabular-nums; }

.topbar {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  padding: 8px 14px;
  background: var(--rail-bg);
  border-bottom: 1px solid var(--border);
}

.brand-group, .topbar-actions {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}

.brand { font-weight: 650; font-size: 14px; letter-spacing: 0.01em; }

.dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  background: var(--dim);
  display: inline-block;
}
.dot.ok { background: var(--ok); }
.dot.warn { background: var(--warn); }
.dot.err { background: var(--err); }

.pill {
  font-size: 11px;
  padding: 2px 7px;
  border-radius: 999px;
  border: 1px solid var(--border);
  background: var(--surface);
  color: var(--muted);
}
.pill.ok { color: var(--ok); border-color: var(--border-strong); }
.pill.warn { color: var(--warn); }
.pill.err { color: var(--err); }

.meta-text { font-size: 12px; color: var(--muted); }

.btn {
  font-family: inherit;
  font-size: 12px;
  font-weight: 500;
  color: var(--fg);
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 6px;
  padding: 5px 10px;
  cursor: pointer;
  transition: background-color 140ms ease-out, border-color 140ms ease-out;
}
.btn.sm { font-size: 11.5px; padding: 4px 8px; }
.btn:hover:not(:disabled) { background: var(--sel); border-color: var(--border-strong); }
.btn:active:not(:disabled) { opacity: 0.88; }
.btn:disabled { opacity: 0.45; cursor: not-allowed; }
.btn:focus-visible, .tab:focus-visible, .input:focus-visible, .select:focus-visible, textarea:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: -2px;
}
.btn.primary { border-color: var(--accent); color: var(--accent); }
.btn.ok { border-color: var(--ok); color: var(--ok); }
.btn.danger { border-color: var(--err); color: var(--err); }

kbd {
  font-family: var(--font-mono);
  font-size: 10.5px;
  padding: 1px 4px;
  border: 1px solid var(--border-strong);
  border-radius: 4px;
  color: var(--muted);
  margin-left: 5px;
}

.pair-bar {
  flex: 0 0 auto;
  background: var(--surface);
  border-bottom: 1px solid var(--border);
  padding: 8px 14px;
}
.pair-bar[hidden] { display: none; }
.pair-inner {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}
.pair-label { font-size: 12px; font-weight: 600; color: var(--fg); }
.pair-hint { font-size: 12px; color: var(--muted); }
.pair-hint.err { color: var(--err); }

.input, .select {
  font-family: inherit;
  font-size: 12.5px;
  color: var(--fg);
  background: var(--code-bg);
  border: 1px solid var(--border);
  border-radius: 6px;
  padding: 5px 9px;
}
.input.sm, .select.sm { font-size: 11.5px; padding: 4px 7px; }
#pair-token { min-width: 240px; flex: 0 1 340px; }

.workspace {
  flex: 1 1 auto;
  min-height: 0;
  display: grid;
  grid-template-columns: 248px minmax(0, 1fr) 360px;
}
.workspace.inspector-hidden {
  grid-template-columns: 248px minmax(0, 1fr) 0px;
}
.workspace.inspector-hidden .inspector { display: none; }

.rail {
  display: flex;
  flex-direction: column;
  min-height: 0;
  background: var(--rail-bg);
  border-right: 1px solid var(--border);
}

.pane-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 9px 12px;
  border-bottom: 1px solid var(--border);
}
.pane-title {
  margin: 0;
  font-size: 11px;
  font-weight: 650;
  text-transform: uppercase;
  letter-spacing: 0.06em;
  color: var(--muted);
}

.rail-search { padding: 8px 10px 6px; }
.rail-search .input { width: 100%; }

.session-list {
  flex: 1 1 auto;
  min-height: 0;
  overflow-y: auto;
  scrollbar-gutter: stable;
  padding: 4px 8px 10px;
}

.session-row {
  width: 100%;
  text-align: left;
  display: flex;
  flex-direction: column;
  gap: 2px;
  padding: 7px 9px;
  margin-bottom: 3px;
  background: transparent;
  border: 1px solid transparent;
  border-radius: 6px;
  color: var(--fg);
  cursor: pointer;
}
.session-row:hover { background: var(--surface); }
.session-row.active {
  background: var(--sel);
  border-color: var(--border-strong);
}
.session-row .s-title {
  font-size: 12.5px;
  font-weight: 500;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.session-row .s-meta {
  font-size: 11px;
  color: var(--dim);
  font-family: var(--font-mono);
}

.rail-foot {
  flex: 0 0 auto;
  border-top: 1px solid var(--border);
  padding: 8px 12px;
  display: flex;
  flex-direction: column;
  gap: 4px;
}
.rail-stat {
  display: flex;
  justify-content: space-between;
  font-size: 11.5px;
  color: var(--muted);
}

.canvas {
  display: flex;
  flex-direction: column;
  min-height: 0;
  min-width: 0;
  background: var(--bg);
}

.canvas-head {
  flex: 0 0 auto;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  padding: 8px 16px;
  border-bottom: 1px solid var(--border);
}
.thread-meta { display: flex; flex-direction: column; min-width: 0; }
.thread-title {
  font-weight: 600;
  font-size: 13.5px;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.thread-sub { font-size: 11px; color: var(--dim); }

.timeline {
  flex: 1 1 auto;
  min-height: 0;
  overflow-y: auto;
  scrollbar-gutter: stable;
  padding: 16px 20px;
}

.empty-state {
  max-width: 58ch;
  margin: 40px auto;
  padding: 18px 20px;
  border: 1px solid var(--border);
  border-radius: var(--radius);
  background: var(--surface);
}
.empty-state h3 { margin: 0 0 8px; font-size: 15px; }
.empty-state p { margin: 0; color: var(--muted); font-size: 13px; }
.empty-state code {
  font-family: var(--font-mono);
  font-size: 12px;
  background: var(--code-bg);
  padding: 1px 5px;
  border-radius: 4px;
  color: var(--fg);
}

.msg {
  max-width: 74ch;
  margin: 0 auto 14px;
  padding: 10px 13px;
  border-radius: var(--radius);
  border: 1px solid var(--border);
  background: var(--surface);
}
.msg.user {
  background: var(--surface-2);
  border-color: var(--border-strong);
}
.msg.tool {
  background: var(--code-bg);
  padding: 7px 11px;
  font-size: 12px;
}
.msg-head {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 8px;
  margin-bottom: 5px;
  font-size: 11px;
  color: var(--dim);
  text-transform: uppercase;
  letter-spacing: 0.05em;
}
.msg-body {
  white-space: pre-wrap;
  word-break: break-word;
  font-size: 13.5px;
}
.msg-body code {
  font-family: var(--font-mono);
  font-size: 12px;
  background: var(--code-bg);
  padding: 1px 4px;
  border-radius: 4px;
}
.msg.streaming .msg-body::after {
  content: "▍";
  color: var(--accent);
  animation: blink-step 1s steps(2, end) infinite;
}

@keyframes blink-step {
  0% { opacity: 1; }
  50% { opacity: 0.2; }
}

.composer-dock {
  flex: 0 0 auto;
  position: relative;
  padding: 0 16px 12px;
  max-width: calc(74ch + 32px);
  width: 100%;
  margin: 0 auto;
}

.banner-stack {
  display: flex;
  flex-direction: column;
  gap: 6px;
  margin-bottom: 6px;
}

.banner-card {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  flex-wrap: wrap;
  padding: 8px 11px;
  border-radius: 7px;
  border: 1px solid var(--border-strong);
  background: var(--surface-2);
  font-size: 12.5px;
}
.banner-card.warn { border-color: var(--warn); }
.banner-card.err { border-color: var(--err); }
.banner-actions { display: flex; gap: 6px; }

.slash-popover {
  margin-bottom: 4px;
  background: var(--surface);
  border: 1px solid var(--border-strong);
  border-radius: var(--radius);
  max-height: 210px;
  overflow-y: auto;
  padding: 4px;
}
.slash-item {
  display: flex;
  justify-content: space-between;
  gap: 10px;
  padding: 6px 8px;
  border-radius: 5px;
  cursor: pointer;
  font-size: 12.5px;
}
.slash-item[aria-selected="true"], .slash-item:hover { background: var(--sel); }
.slash-item .s-cmd { font-family: var(--font-mono); color: var(--accent); }
.slash-item .s-desc { color: var(--muted); font-size: 11.5px; text-align: right; }

.composer-box {
  background: var(--surface);
  border: 1px solid var(--border-strong);
  border-radius: 10px;
  overflow: hidden;
}
.composer-box textarea {
  width: 100%;
  resize: none;
  border: none;
  background: transparent;
  color: var(--fg);
  font-family: inherit;
  font-size: max(13.5px, 16px);
  padding: 10px 12px 6px;
  min-height: 52px;
  max-height: 180px;
}
@media (pointer: fine) {
  .composer-box textarea { font-size: 13.5px; }
}
.composer-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 6px 10px;
  border-top: 1px solid var(--border);
  background: var(--rail-bg);
}
.composer-left, .composer-right {
  display: flex;
  align-items: center;
  gap: 8px;
}

.inspector {
  display: flex;
  flex-direction: column;
  min-height: 0;
  background: var(--rail-bg);
  border-left: 1px solid var(--border);
}
.tab-bar {
  flex: 0 0 auto;
  display: flex;
  border-bottom: 1px solid var(--border);
  padding: 0 6px;
  gap: 2px;
}
.tab {
  background: transparent;
  border: none;
  border-bottom: 2px solid transparent;
  color: var(--muted);
  font-family: inherit;
  font-size: 12px;
  font-weight: 550;
  padding: 9px 9px 7px;
  cursor: pointer;
}
.tab:hover { color: var(--fg); }
.tab.active {
  color: var(--accent);
  border-bottom-color: var(--accent);
}
.tab-badge {
  font-family: var(--font-mono);
  font-size: 10px;
  padding: 0 5px;
  border-radius: 999px;
  background: var(--warn);
  color: var(--bg);
  margin-left: 4px;
}

.inspector-body {
  flex: 1 1 auto;
  min-height: 0;
  overflow-y: auto;
  scrollbar-gutter: stable;
  padding: 12px;
}

.card {
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: var(--radius);
  padding: 10px 11px;
  margin-bottom: 10px;
}
.card-title {
  margin: 0 0 6px;
  font-size: 12px;
  font-weight: 600;
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 6px;
}
.code-pre {
  margin: 6px 0 0;
  padding: 8px 10px;
  border-radius: 6px;
  background: var(--code-bg);
  border: 1px solid var(--border);
  font-family: var(--font-mono);
  font-size: 11.5px;
  overflow-x: auto;
  white-space: pre;
  color: var(--muted);
}
.diff-line { display: block; padding: 0 4px; }
.diff-line.add { background: var(--ins-bg); color: var(--ok); }
.diff-line.del { background: var(--del-bg); color: var(--err); }
.diff-line.hunk { color: var(--accent); }

.palette-backdrop {
  position: fixed;
  inset: 0;
  background: oklch(0 0 0 / 0.58);
  display: flex;
  align-items: flex-start;
  justify-content: center;
  padding-top: 11vh;
  z-index: 50;
}
.palette-backdrop[hidden] { display: none; }
.palette {
  width: min(560px, 92vw);
  background: var(--surface);
  border: 1px solid var(--border-strong);
  border-radius: 10px;
  overflow: hidden;
}
.palette-input {
  width: 100%;
  border: none;
  border-bottom: 1px solid var(--border);
  background: var(--surface);
  color: var(--fg);
  font-family: var(--font-mono);
  font-size: 13px;
  padding: 12px 14px;
}
.palette-input:focus { outline: none; }
.palette-items { max-height: 320px; overflow-y: auto; padding: 6px; }
.palette-row {
  display: flex;
  justify-content: space-between;
  gap: 12px;
  padding: 7px 10px;
  border-radius: 6px;
  cursor: pointer;
  font-size: 12.5px;
}
.palette-row[aria-selected="true"] { background: var(--sel); }
.palette-row .name { font-family: var(--font-mono); color: var(--accent); }
.palette-row .desc { color: var(--muted); font-size: 11.5px; text-align: right; }
.palette-empty { padding: 18px 12px; text-align: center; color: var(--dim); font-size: 12.5px; }

.mobile-nav { display: none; }

@media (max-width: 920px) {
  .workspace, .workspace.inspector-hidden {
    grid-template-columns: 1fr;
  }
  .rail, .canvas, .inspector { display: none; }
  .workspace[data-mobile-view="rail"] .rail { display: flex; }
  .workspace[data-mobile-view="canvas"] .canvas { display: flex; }
  .workspace[data-mobile-view="inspector"] .inspector { display: flex; }
  .mobile-nav {
    flex: 0 0 auto;
    display: grid;
    grid-template-columns: repeat(3, 1fr);
    border-top: 1px solid var(--border);
    background: var(--rail-bg);
  }
  .mnav-btn {
    border: none;
    background: transparent;
    color: var(--muted);
    padding: 10px 6px;
    font-size: 12.5px;
    font-weight: 550;
    cursor: pointer;
  }
  .mnav-btn.active { color: var(--accent); background: var(--sel); }
}

@media (prefers-reduced-motion: reduce) {
  *, *::before, *::after { transition: none !important; animation: none !important; }
}
"###;

pub const WEB_CONSOLE_JS: &str = r###"(function () {
  'use strict';

  // =========================================================================
  // 1. Audited RFC 7748 X25519 + WebCrypto arah-e2ee-v2 Transport
  //    Matches crates/arah-remote/src/e2ee.rs byte-for-byte.
  // =========================================================================
  const P25519 = (1n << 255n) - 19n;
  const A24 = 121665n;

  function modP(a) {
    const r = a % P25519;
    return r >= 0n ? r : r + P25519;
  }
  function powMod(base, exp) {
    let r = 1n, b = modP(base), e = exp;
    while (e > 0n) {
      if (e & 1n) r = modP(r * b);
      b = modP(b * b);
      e >>= 1n;
    }
    return r;
  }
  function bytesToBigIntLE(bytes) {
    let r = 0n;
    for (let i = bytes.length - 1; i >= 0; i--) r = (r << 8n) | BigInt(bytes[i]);
    return r;
  }
  function bigIntToBytesLE(n) {
    const out = new Uint8Array(32);
    let v = modP(n);
    for (let i = 0; i < 32; i++) {
      out[i] = Number(v & 0xffn);
      v >>= 8n;
    }
    return out;
  }
  function x25519(scalarBytes, uBytes) {
    const k = new Uint8Array(scalarBytes);
    k[0] &= 248;
    k[31] &= 127;
    k[31] |= 64;
    const u = new Uint8Array(uBytes);
    u[31] &= 127;
    const kInt = bytesToBigIntLE(k);
    const x1 = modP(bytesToBigIntLE(u));
    let x2 = 1n, z2 = 0n, x3 = x1, z3 = 1n, swap = 0n;
    for (let t = 254; t >= 0; t--) {
      const kt = (kInt >> BigInt(t)) & 1n;
      swap ^= kt;
      if (swap) { [x2, x3] = [x3, x2]; [z2, z3] = [z3, z2]; }
      swap = kt;
      const A = modP(x2 + z2);
      const AA = modP(A * A);
      const B = modP(x2 - z2);
      const BB = modP(B * B);
      const E = modP(AA - BB);
      const C = modP(x3 + z3);
      const D = modP(x3 - z3);
      const DA = modP(D * A);
      const CB = modP(C * B);
      x3 = modP((DA + CB) * (DA + CB));
      z3 = modP(x1 * modP((DA - CB) * (DA - CB)));
      x2 = modP(AA * BB);
      z2 = modP(E * modP(AA + modP(A24 * E)));
    }
    if (swap) { [x2, x3] = [x3, x2]; [z2, z3] = [z3, z2]; }
    return bigIntToBytesLE(modP(x2 * powMod(z2, P25519 - 2n)));
  }

  function b64Encode(u8) {
    let bin = '';
    for (let i = 0; i < u8.length; i++) bin += String.fromCharCode(u8[i]);
    return btoa(bin);
  }
  function b64Decode(str) {
    const bin = atob(str.trim());
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  }
  function concatBytes(...parts) {
    const total = parts.reduce((n, p) => n + p.length, 0);
    const out = new Uint8Array(total);
    let off = 0;
    for (const p of parts) { out.set(p, off); off += p.length; }
    return out;
  }
  function deriveNonce(base12, seq) {
    const out = new Uint8Array(base12);
    let v = BigInt(seq);
    for (let i = 7; i >= 0; i--) {
      out[4 + i] ^= Number(v & 0xffn);
      v >>= 8n;
    }
    return out;
  }

  const TE = new TextEncoder();
  const TD = new TextDecoder();
  const PROTO = 'arah-e2ee-v2';

  class ArahE2eeClient {
    constructor(wsUrl, token, handlers) {
      this.wsUrl = wsUrl;
      this.token = token;
      this.handlers = handlers;
      this.ws = null;
      this.sessionId = '';
      this.sendKey = null;
      this.sendIv = null;
      this.recvKey = null;
      this.recvIv = null;
      this.sendSeq = 0;
      this.lastRecvSeq = 0;
      this.nextReqId = 1;
      this.pending = new Map();
      this.closedByUser = false;
    }

    async connect() {
      const secret = new Uint8Array(32);
      crypto.getRandomValues(secret);
      const base9 = new Uint8Array(32);
      base9[0] = 9;
      const clientPub = x25519(secret, base9);

      return new Promise((resolve, reject) => {
        const ws = new WebSocket(this.wsUrl);
        this.ws = ws;
        let handshook = false;

        ws.addEventListener('open', () => {
          ws.send(JSON.stringify({
            protocol: PROTO,
            client_pub_b64: b64Encode(clientPub),
            auth_token: this.token,
          }));
        });

        ws.addEventListener('message', async (ev) => {
          try {
            const raw = JSON.parse(String(ev.data));
            if (!handshook) {
              if (raw.ok === false || !raw.server_pub_b64) {
                const msg = raw.error || 'E2EE handshake rejected';
                ws.close();
                reject(new Error(msg));
                return;
              }
              const serverPub = b64Decode(raw.server_pub_b64);
              const shared = x25519(secret, serverPub);
              if (shared.every((b) => b === 0)) {
                ws.close();
                reject(new Error('Low-order X25519 shared secret'));
                return;
              }
              this.sessionId = String(raw.session_id || '');
              const transcript = concatBytes(
                TE.encode(PROTO + '|'),
                clientPub,
                serverPub,
                TE.encode(this.sessionId),
              );
              const saltBuf = await crypto.subtle.digest('SHA-256', transcript);
              const hkdfKey = await crypto.subtle.importKey('raw', shared, 'HKDF', false, ['deriveBits']);
              const c2sBits = new Uint8Array(await crypto.subtle.deriveBits(
                { name: 'HKDF', hash: 'SHA-256', salt: new Uint8Array(saltBuf), info: TE.encode('arah-e2ee-v2/c2s') },
                hkdfKey,
                44 * 8,
              ));
              const s2cBits = new Uint8Array(await crypto.subtle.deriveBits(
                { name: 'HKDF', hash: 'SHA-256', salt: new Uint8Array(saltBuf), info: TE.encode('arah-e2ee-v2/s2c') },
                hkdfKey,
                44 * 8,
              ));
              this.sendKey = await crypto.subtle.importKey('raw', c2sBits.slice(0, 32), 'AES-GCM', false, ['encrypt']);
              this.sendIv = c2sBits.slice(32, 44);
              this.recvKey = await crypto.subtle.importKey('raw', s2cBits.slice(0, 32), 'AES-GCM', false, ['decrypt']);
              this.recvIv = s2cBits.slice(32, 44);
              handshook = true;
              resolve(this.sessionId);
              return;
            }

            if (raw.protocol !== PROTO || raw.dir !== 's2c' || raw.seq <= this.lastRecvSeq) {
              ws.close();
              return;
            }
            const nonce = deriveNonce(this.recvIv, raw.seq);
            const aad = TE.encode(`${PROTO}|${this.sessionId}|s2c|${raw.seq}`);
            const ct = b64Decode(raw.ciphertext_b64);
            const ptBuf = await crypto.subtle.decrypt({ name: 'AES-GCM', iv: nonce, additionalData: aad }, this.recvKey, ct);
            this.lastRecvSeq = raw.seq;
            const msg = JSON.parse(TD.decode(new Uint8Array(ptBuf)));
            if (msg.event) {
              this.handlers.onEvent(msg);
            } else if (msg.id !== undefined && this.pending.has(String(msg.id))) {
              const entry = this.pending.get(String(msg.id));
              this.pending.delete(String(msg.id));
              if (msg.ok) entry.resolve(msg.result);
              else entry.reject(new Error(msg.error || 'RPC failed'));
            }
          } catch (err) {
            if (!handshook) reject(err);
          }
        });

        ws.addEventListener('close', () => {
          for (const [, p] of this.pending) p.reject(new Error('Connection closed'));
          this.pending.clear();
          if (!handshook) reject(new Error('WebSocket closed during handshake'));
          else this.handlers.onClose(this.closedByUser);
        });

        ws.addEventListener('error', () => {
          if (!handshook) reject(new Error('WebSocket transport error'));
        });
      });
    }

    async call(method, params = {}) {
      if (!this.ws || this.ws.readyState !== WebSocket.OPEN) {
        throw new Error('Not connected');
      }
      const id = 'r_' + (this.nextReqId++);
      const payload = TE.encode(JSON.stringify({ id, method, params }));
      this.sendSeq += 1;
      const seq = this.sendSeq;
      const nonce = deriveNonce(this.sendIv, seq);
      const aad = TE.encode(`${PROTO}|${this.sessionId}|c2s|${seq}`);
      const ctBuf = await crypto.subtle.encrypt({ name: 'AES-GCM', iv: nonce, additionalData: aad }, this.sendKey, payload);
      const env = {
        protocol: PROTO,
        seq,
        dir: 'c2s',
        ciphertext_b64: b64Encode(new Uint8Array(ctBuf)),
      };
      return new Promise((resolve, reject) => {
        this.pending.set(id, { resolve, reject });
        this.ws.send(JSON.stringify(env));
      });
    }

    close() {
      this.closedByUser = true;
      if (this.ws) this.ws.close();
    }
  }

  // =========================================================================
  // 2. Unidirectional External Store (Zero-Effect State Architecture)
  //    Pure render-time view derivations; streaming leaf updates isolated
  //    from structural workspace state.
  // =========================================================================
  function createStore(initial) {
    let state = initial;
    const listeners = new Set();
    return {
      getSnapshot: () => state,
      subscribe: (fn) => { listeners.add(fn); return () => listeners.delete(fn); },
      update: (patchOrFn) => {
        const next = typeof patchOrFn === 'function' ? patchOrFn(state) : { ...state, ...patchOrFn };
        if (next === state) return;
        state = next;
        for (const fn of listeners) fn(state);
      },
    };
  }

  // Extract #pair=<token> into memory BEFORE scrubbing browser history!
  function consumeInitialPairToken() {
    let found = '';
    const hash = location.hash || '';
    const mHash = hash.match(/(?:^|[#&])(?:pair|token)=([^&]+)/);
    if (mHash) found = decodeURIComponent(mHash[1]);
    if (!found && location.search) {
      const sp = new URLSearchParams(location.search);
      found = sp.get('pair') || sp.get('token') || '';
    }
    if (location.search || location.hash) {
      try { history.replaceState(null, '', location.pathname); } catch (_) {}
    }
    return found.trim();
  }

  const SLASH_COMMANDS = [
    ['/verify', 'Inspect proofs, guards, and Lean 4 status'],
    ['/diff', 'Refresh workspace git diff in right inspector'],
    ['/gates', 'Focus pending SQLite WAL Decision Gates'],
    ['/new', 'Create and switch to a fresh JSONL session'],
    ['/byos', 'Inspect Antigravity, Codex, Kimi, Claude CLIs'],
    ['/doctor', 'Run full environment health check'],
  ];

  const RPCS = [
    ['doctor', '{}', 'Full environment, Lean 4 & venv health check'],
    ['status', '{}', 'Daemon status, profile & pending gates'],
    ['list_sessions', '{}', 'List workspace JSONL sessions'],
    ['list_gates', '{}', 'List active & decided SQLite Decision Gates'],
    ['list_guards', '{}', 'Locked monotonic security & scientific guards'],
    ['workspace_diff', '{}', 'Unified workspace git diff'],
    ['list_proof_bundles', '{}', 'List sealed arah-pce-v1 proof bundles'],
    ['byos_status', '{}', 'Passive probe of Antigravity/Codex/Kimi/Claude CLIs'],
    ['list_tools', '{}', 'List all registered tools'],
    ['vfs_read', '{"uri":"tape://list"}', 'Read internal VFS URI'],
  ];

  const isMac = /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent || '');
  const store = createStore({
    health: null,
    transport: 'disconnected', // disconnected | connecting | connected | error
    transportError: '',
    sessionId: '',
    activeTab: 'gates',
    mobileView: 'canvas',
    inspectorOpen: true,
    sessionFilter: '',
    sessions: [],
    activeSessionId: '',
    entries: [],
    gates: [],
    guards: [],
    diffText: '',
    proofBundles: [],
    proofVerifyResult: null,
    byosClis: [],
    provider: null,
    turnRunning: false,
    effort: 'off',
    rpcMethod: 'doctor',
    rpcParams: '{}',
    rpcOutput: '',
    paletteOpen: false,
    paletteQuery: '',
    paletteIdx: 0,
    slashOpen: false,
    slashIdx: 0,
    slashItems: [],
  });

  // Ephemeral streaming leaf state kept outside structural store to prevent whole-timeline re-renders
  let activeStreamText = '';
  let activeClient = null;
  let lastFocusedBeforePalette = null;

  // DOM refs
  const el = (id) => document.getElementById(id);
  const wsUrl = (location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/ws';

  // Pure derived view helpers
  function derivePendingGates(s) {
    return (s.gates || []).filter((g) => !g.winner);
  }
  function deriveFilteredSessions(s) {
    const q = s.sessionFilter.trim().toLowerCase();
    if (!q) return s.sessions;
    return s.sessions.filter((it) =>
      String(it.title || '').toLowerCase().includes(q) ||
      String(it.session_id || '').toLowerCase().includes(q)
    );
  }
  function derivePaletteItems(s) {
    const base = [
      { id: 'act:new', name: 'New Session', desc: 'Create fresh JSONL thread', run: () => createNewSession() },
      { id: 'act:sync', name: 'Sync Workspace', desc: 'Refresh sessions, gates, diffs & proofs', run: () => syncAllData() },
      { id: 'act:gates', name: 'Open Gates Tab', desc: 'Approve or reject pending Decision Gates', run: () => selectTab('gates') },
      { id: 'act:diffs', name: 'Open Diffs Tab', desc: 'Inspect live workspace unified diff', run: () => selectTab('diffs') },
      { id: 'act:proofs', name: 'Open Proofs Tab', desc: 'Audit arah-pce-v1 bundles & monotonic guards', run: () => selectTab('proofs') },
      { id: 'act:byos', name: 'Open BYOS Subscriptions', desc: 'Antigravity, Codex, Kimi, Claude CLI status', run: () => selectTab('byos') },
      { id: 'act:theme', name: 'Toggle Theme', desc: 'Switch between OKLCH Dark and Light', run: () => toggleTheme() },
      ...RPCS.map(([m, p, d]) => ({
        id: 'rpc:' + m,
        name: 'rpc ' + m,
        desc: d,
        run: () => {
          store.update({ activeTab: 'rpc', inspectorOpen: true, rpcMethod: m, rpcParams: p });
          if (activeClient) runInspectorRpc(m, p);
        },
      })),
    ];
    const q = s.paletteQuery.trim().toLowerCase();
    if (!q) return base;
    return base.filter((it) => it.name.toLowerCase().includes(q) || it.desc.toLowerCase().includes(q));
  }

  // Safe DOM builders (zero innerHTML XSS)
  function clearNode(node) {
    while (node.firstChild) node.removeChild(node.firstChild);
  }
  function mk(tag, cls, text) {
    const n = document.createElement(tag);
    if (cls) n.className = cls;
    if (text !== undefined) n.textContent = text;
    return n;
  }

  // =========================================================================
  // 3. Structural Render Projection (Subscribes Once to Store)
  // =========================================================================
  function render(s) {
    // Topbar
    el('palette-kbd').textContent = isMac ? '⌘K' : 'Ctrl+K';
    const dot = el('status-dot');
    const e2eePill = el('e2ee-pill');
    if (s.transport === 'connected') {
      dot.className = 'dot ok';
      e2eePill.textContent = 'e2ee-v2 live';
      e2eePill.className = 'pill mono ok';
    } else if (s.transport === 'connecting') {
      dot.className = 'dot warn';
      e2eePill.textContent = 'handshaking';
      e2eePill.className = 'pill mono warn';
    } else if (s.transport === 'error') {
      dot.className = 'dot err';
      e2eePill.textContent = 'auth error';
      e2eePill.className = 'pill mono err';
    } else {
      dot.className = 'dot';
      e2eePill.textContent = s.health ? 'daemon online' : 'offline';
      e2eePill.className = 'pill mono';
    }
    el('profile-pill').textContent = (s.health && s.health.profile) || 'core';
    if (s.provider && s.provider.name) {
      el('provider-pill').textContent = `${s.provider.name} / ${s.provider.model || 'default'}`;
    } else {
      el('provider-pill').textContent = '';
    }

    // Pairing bar collapses once connected
    el('pair-bar').hidden = s.transport === 'connected';
    const pStatus = el('pair-status');
    pStatus.textContent = s.transportError || 'All traffic uses X25519 + HKDF-SHA256 + AES-256-GCM.';
    pStatus.className = 'pair-hint' + (s.transportError ? ' err' : '');

    // Workspace layout flags
    const wsEl = el('workspace');
    wsEl.classList.toggle('inspector-hidden', !s.inspectorOpen);
    wsEl.setAttribute('data-mobile-view', s.mobileView);
    el('inspector-toggle-btn').setAttribute('aria-pressed', String(s.inspectorOpen));
    document.querySelectorAll('.mnav-btn').forEach((b) => {
      b.classList.toggle('active', b.dataset.mobile === s.mobileView);
    });

    // Left rail: sessions + stats
    const pendingGates = derivePendingGates(s);
    el('stat-peers').textContent = String((s.health && s.health.connected_peers) ?? 0);
    el('stat-gates').textContent = String(pendingGates.length);
    el('stat-guards').textContent = String(s.guards.length);

    const sList = el('session-list');
    clearNode(sList);
    const filtered = deriveFilteredSessions(s);
    if (!filtered.length) {
      sList.appendChild(mk('div', 'meta-text', s.transport === 'connected' ? 'No sessions yet.' : 'Connect to load sessions.'));
    } else {
      for (const sess of filtered) {
        const btn = mk('button', 'session-row' + (sess.session_id === s.activeSessionId ? ' active' : ''));
        btn.type = 'button';
        btn.appendChild(mk('span', 's-title', sess.title || sess.session_id));
        btn.appendChild(mk('span', 's-meta', `${sess.session_id.slice(0, 14)} · ${sess.entry_count ?? 0} entries`));
        btn.addEventListener('click', () => switchToSession(sess.session_id));
        sList.appendChild(btn);
      }
    }

    // Center canvas header & entries
    const activeSess = s.sessions.find((x) => x.session_id === s.activeSessionId);
    el('active-thread-title').textContent = activeSess
      ? (activeSess.title || activeSess.session_id)
      : (s.transport === 'connected' ? 'Active Workspace Thread' : 'Connect to start or inspect a session');
    el('active-thread-id').textContent = s.activeSessionId || '';

    const entriesEl = el('timeline-entries');
    clearNode(entriesEl);
    el('empty-state').hidden = s.entries.length > 0 || Boolean(activeStreamText);
    for (const entry of s.entries) {
      const role = entry.role || 'assistant';
      const card = mk('article', 'msg ' + role);
      const head = mk('div', 'msg-head');
      head.appendChild(mk('span', '', role === 'tool' ? ('tool: ' + ((entry.meta && entry.meta.tool_name) || 'exec')) : role));
      if (entry.id) head.appendChild(mk('span', 'mono', String(entry.id).slice(0, 10)));
      card.appendChild(head);
      card.appendChild(mk('div', 'msg-body', String(entry.content || '')));
      entriesEl.appendChild(card);
    }

    // Attached Priority Banner Stack (Pending Decision Gates right above composer!)
    const bStack = el('banner-stack');
    clearNode(bStack);
    for (const g of pendingGates.slice(0, 3)) {
      const card = mk('div', 'banner-card warn');
      const left = mk('div', '');
      left.appendChild(mk('strong', 'mono', g.gate_id + ': '));
      left.appendChild(document.createTextNode(g.prompt || 'Approval requested'));
      const acts = mk('div', 'banner-actions');
      const okBtn = mk('button', 'btn ok sm', 'Approve');
      okBtn.type = 'button';
      okBtn.addEventListener('click', () => decideGate(g.gate_id, 'approve'));
      const noBtn = mk('button', 'btn danger sm', 'Reject');
      noBtn.type = 'button';
      noBtn.addEventListener('click', () => decideGate(g.gate_id, 'reject'));
      acts.appendChild(okBtn);
      acts.appendChild(noBtn);
      card.appendChild(left);
      card.appendChild(acts);
      bStack.appendChild(card);
    }

    // Composer controls
    el('effort-select').value = s.effort || 'off';
    el('send-btn').disabled = s.transport !== 'connected' || s.turnRunning;
    el('stop-btn').hidden = !s.turnRunning;
    el('composer-status').textContent = s.turnRunning ? 'Streaming turn...' : (s.transport === 'connected' ? 'Encrypted' : 'Connect first');

    // Slash popover
    const pop = el('slash-popover');
    pop.hidden = !s.slashOpen || !s.slashItems.length;
    clearNode(pop);
    if (!pop.hidden) {
      s.slashItems.forEach(([cmd, desc], i) => {
        const row = mk('div', 'slash-item');
        row.setAttribute('role', 'option');
        row.setAttribute('aria-selected', String(i === s.slashIdx));
        row.appendChild(mk('span', 's-cmd', cmd));
        row.appendChild(mk('span', 's-desc', desc));
        row.addEventListener('mousedown', (e) => {
          e.preventDefault();
          applySlashSelection(cmd);
        });
        pop.appendChild(row);
      });
    }

    // Inspector tabs & badge
    const gBadge = el('gates-badge');
    gBadge.hidden = pendingGates.length === 0;
    gBadge.textContent = String(pendingGates.length);
    document.querySelectorAll('.tab').forEach((t) => {
      const act = t.dataset.tab === s.activeTab;
      t.classList.toggle('active', act);
      t.setAttribute('aria-selected', String(act));
    });
    renderInspectorTab(s);

    // Command palette
    const palBack = el('palette-backdrop');
    palBack.hidden = !s.paletteOpen;
    if (s.paletteOpen) {
      const palItems = el('palette-items');
      clearNode(palItems);
      const matches = derivePaletteItems(s);
      if (!matches.length) {
        palItems.appendChild(mk('div', 'palette-empty', 'No matching commands'));
      } else {
        const clampedIdx = Math.min(s.paletteIdx, matches.length - 1);
        matches.forEach((it, i) => {
          const row = mk('div', 'palette-row');
          row.id = 'pal-opt-' + i;
          row.setAttribute('role', 'option');
          row.setAttribute('aria-selected', String(i === clampedIdx));
          row.appendChild(mk('span', 'name', it.name));
          row.appendChild(mk('span', 'desc', it.desc));
          row.addEventListener('mousedown', (e) => {
            e.preventDefault();
            closePalette();
            it.run();
          });
          palItems.appendChild(row);
        });
        el('palette-input').setAttribute('aria-activedescendant', 'pal-opt-' + clampedIdx);
      }
    }
  }

  function renderInspectorTab(s) {
    const body = el('inspector-body');
    clearNode(body);

    if (s.activeTab === 'gates') {
      const hdr = mk('div', 'card');
      const t = mk('div', 'card-title');
      t.appendChild(mk('span', '', 'SQLite WAL Decision Gates'));
      const refBtn = mk('button', 'btn sm', 'Refresh');
      refBtn.type = 'button';
      refBtn.addEventListener('click', () => syncGates());
      t.appendChild(refBtn);
      hdr.appendChild(t);
      hdr.appendChild(mk('div', 'meta-text', 'First-write-wins atomic approval across desktop, phone, and TUI.'));
      body.appendChild(hdr);

      if (!s.gates.length) {
        body.appendChild(mk('div', 'meta-text', s.transport === 'connected' ? 'No decision gates recorded yet.' : 'Connect E2EE to view live gates.'));
      }
      for (const g of s.gates) {
        const c = mk('div', 'card');
        const ct = mk('div', 'card-title');
        ct.appendChild(mk('span', 'mono', g.gate_id));
        const st = g.winner ? `${g.winner} (${g.decided_by || 'peer'})` : 'pending';
        ct.appendChild(mk('span', 'pill ' + (g.winner === 'approve' ? 'ok' : (g.winner ? 'err' : 'warn')), st));
        c.appendChild(ct);
        c.appendChild(mk('div', 'meta-text', g.prompt || ''));
        if (!g.winner) {
          const row = mk('div', 'banner-actions');
          row.style.marginTop = '8px';
          const okB = mk('button', 'btn ok sm', 'Approve');
          okB.type = 'button';
          okB.addEventListener('click', () => decideGate(g.gate_id, 'approve'));
          const noB = mk('button', 'btn danger sm', 'Reject');
          noB.type = 'button';
          noB.addEventListener('click', () => decideGate(g.gate_id, 'reject'));
          row.appendChild(okB);
          row.appendChild(noB);
          c.appendChild(row);
        }
        body.appendChild(c);
      }
      return;
    }

    if (s.activeTab === 'diffs') {
      const c = mk('div', 'card');
      const ct = mk('div', 'card-title');
      ct.appendChild(mk('span', '', 'Workspace Git Diff'));
      const b = mk('button', 'btn sm', 'Refresh');
      b.type = 'button';
      b.addEventListener('click', () => syncDiff());
      ct.appendChild(b);
      c.appendChild(ct);
      if (!s.diffText.trim()) {
        c.appendChild(mk('div', 'meta-text', s.transport === 'connected' ? 'Working tree clean.' : 'Connect E2EE to inspect diffs.'));
      } else {
        const pre = mk('pre', 'code-pre');
        for (const line of s.diffText.split('\n').slice(0, 400)) {
          const cls = line.startsWith('+') && !line.startsWith('+++') ? 'diff-line add'
            : line.startsWith('-') && !line.startsWith('---') ? 'diff-line del'
            : line.startsWith('@@') ? 'diff-line hunk' : 'diff-line';
          pre.appendChild(mk('span', cls, line));
        }
        c.appendChild(pre);
      }
      body.appendChild(c);
      return;
    }

    if (s.activeTab === 'proofs') {
      const gc = mk('div', 'card');
      gc.appendChild(mk('div', 'card-title', 'Locked Monotonic Guards (' + s.guards.length + ')'));
      if (!s.guards.length) {
        gc.appendChild(mk('div', 'meta-text', 'No profile guards loaded.'));
      } else {
        for (const g of s.guards) gc.appendChild(mk('div', 'mono meta-text', '✓ ' + g));
      }
      body.appendChild(gc);

      const pc = mk('div', 'card');
      const pt = mk('div', 'card-title');
      pt.appendChild(mk('span', '', 'Proof Bundles (arah-pce-v1)'));
      const pb = mk('button', 'btn sm', 'Scan');
      pb.type = 'button';
      pb.addEventListener('click', () => syncProofs());
      pt.appendChild(pb);
      pc.appendChild(pt);
      if (!s.proofBundles.length) {
        pc.appendChild(mk('div', 'meta-text', 'No sealed proof bundles in .arah-agent/proof_bundles/ yet.'));
      } else {
        for (const bp of s.proofBundles) {
          const row = mk('div', 'card-title');
          row.appendChild(mk('span', 'mono meta-text', bp));
          const vb = mk('button', 'btn sm primary', 'Verify');
          vb.type = 'button';
          vb.addEventListener('click', () => verifyProof(bp));
          row.appendChild(vb);
          pc.appendChild(row);
        }
      }
      if (s.proofVerifyResult) {
        pc.appendChild(mk('pre', 'code-pre', JSON.stringify(s.proofVerifyResult, null, 2)));
      }
      body.appendChild(pc);
      return;
    }

    if (s.activeTab === 'byos') {
      const bc = mk('div', 'card');
      const bt = mk('div', 'card-title');
      bt.appendChild(mk('span', '', 'BYOS Subscription Bridges'));
      const bb = mk('button', 'btn sm', 'Probe');
      bb.type = 'button';
      bb.addEventListener('click', () => syncByos());
      bt.appendChild(bb);
      bc.appendChild(bt);
      bc.appendChild(mk('div', 'meta-text', 'Official ACP & CLI app-server adapters (zero OAuth token spoofing).'));
      body.appendChild(bc);

      for (const cli of s.byosClis) {
        const c = mk('div', 'card');
        const ct = mk('div', 'card-title');
        ct.appendChild(mk('span', '', cli.display_name));
        const badge = cli.installed && cli.credentials_detected ? ['ready', 'ok']
          : cli.installed ? ['login needed', 'warn'] : ['not installed', ''];
        ct.appendChild(mk('span', 'pill ' + badge[1], badge[0]));
        c.appendChild(ct);
        c.appendChild(mk('div', 'mono meta-text', cli.protocol + ' · ' + cli.login_command));
        c.appendChild(mk('div', 'meta-text', cli.compliance_note));
        body.appendChild(c);
      }
      return;
    }

    // Live RPC runner tab
    const rc = mk('div', 'card');
    rc.appendChild(mk('div', 'card-title', 'Live E2EE v2 RPC Runner'));
    const sel = mk('select', 'select sm');
    sel.style.width = '100%';
    sel.style.marginBottom = '6px';
    for (const [m] of RPCS) {
      const opt = document.createElement('option');
      opt.value = m;
      opt.textContent = m;
      if (m === s.rpcMethod) opt.selected = true;
      sel.appendChild(opt);
    }
    const pInp = mk('input', 'input sm mono');
    pInp.style.width = '100%';
    pInp.style.marginBottom = '8px';
    pInp.value = s.rpcParams;
    sel.addEventListener('change', () => {
      const found = RPCS.find((r) => r[0] === sel.value);
      store.update({ rpcMethod: sel.value, rpcParams: found ? found[1] : '{}' });
    });
    pInp.addEventListener('input', () => store.update({ rpcParams: pInp.value }));
    const runBtn = mk('button', 'btn primary sm', 'Execute over E2EE');
    runBtn.type = 'button';
    runBtn.disabled = s.transport !== 'connected';
    runBtn.addEventListener('click', () => runInspectorRpc(sel.value, pInp.value));
    rc.appendChild(sel);
    rc.appendChild(pInp);
    rc.appendChild(runBtn);
    if (s.rpcOutput) {
      rc.appendChild(mk('pre', 'code-pre', s.rpcOutput));
    }
    body.appendChild(rc);
  }

  function updateStreamLeaf(deltaText, reset) {
    if (reset) activeStreamText = '';
    else activeStreamText += deltaText;
    const leaf = el('stream-leaf');
    if (!activeStreamText) {
      leaf.hidden = true;
      clearNode(leaf);
      return;
    }
    leaf.hidden = false;
    el('empty-state').hidden = true;
    clearNode(leaf);
    leaf.appendChild(mk('div', 'msg-head', 'assistant (streaming)'));
    leaf.appendChild(mk('div', 'msg-body', activeStreamText));
    const tl = el('timeline');
    tl.scrollTop = tl.scrollHeight;
  }

  store.subscribe(render);

  // =========================================================================
  // 4. Event-Driven Actions (Explicit User / Network Events; Zero Effects)
  // =========================================================================
  async function connectWithToken(token) {
    const clean = token.trim();
    if (!clean) {
      store.update({ transportError: 'Enter a valid pairing token from `arah-agent daemon`.' });
      return;
    }
    if (activeClient) { activeClient.close(); activeClient = null; }
    store.update({ transport: 'connecting', transportError: '' });
    const client = new ArahE2eeClient(wsUrl, clean, {
      onEvent: handleLiveEvent,
      onClose: (intentional) => {
        if (activeClient === client) activeClient = null;
        store.update({
          transport: intentional ? 'disconnected' : 'error',
          transportError: intentional ? '' : 'E2EE connection closed. Re-enter token to reconnect.',
          turnRunning: false,
        });
      },
    });
    try {
      const sid = await client.connect();
      activeClient = client;
      store.update({ transport: 'connected', transportError: '', sessionId: sid });
      await client.call('subscribe_events', {});
      await syncAllData();
    } catch (err) {
      store.update({ transport: 'error', transportError: String(err.message || err) });
    }
  }

  function handleLiveEvent(ev) {
    const topic = ev.event;
    const p = ev.payload || {};
    if (topic === 'turn.delta' && p.text) {
      updateStreamLeaf(String(p.text), false);
    } else if (topic === 'gate.opened' || topic === 'gate.decided') {
      syncGates();
    } else if (topic === 'session.updated' || topic === 'turn.completed') {
      updateStreamLeaf('', true);
      syncAllData();
    }
  }

  async function syncAllData() {
    if (!activeClient) return;
    try {
      const [doc, sessions, gates, guards, diffRes, bundles, byos] = await Promise.all([
        activeClient.call('doctor', {}),
        activeClient.call('list_sessions', {}),
        activeClient.call('list_gates', {}),
        activeClient.call('list_guards', {}),
        activeClient.call('workspace_diff', {}),
        activeClient.call('list_proof_bundles', {}),
        activeClient.call('byos_status', {}),
      ]);
      const activeId = (doc && doc.sessions && doc.sessions.active_session_id) || store.getSnapshot().activeSessionId;
      const entriesRes = activeId ? await activeClient.call('get_session_entries', { session_id: activeId, limit: 80 }) : { entries: [] };
      store.update({
        provider: (doc && doc.provider) || null,
        effort: (doc && doc.provider && doc.provider.reasoning_effort) || 'off',
        sessions: Array.isArray(sessions) ? sessions : [],
        activeSessionId: activeId || '',
        entries: (entriesRes && Array.isArray(entriesRes.entries)) ? entriesRes.entries : [],
        gates: Array.isArray(gates) ? gates : [],
        guards: (guards && Array.isArray(guards.guards)) ? guards.guards : [],
        diffText: (diffRes && diffRes.diff) || '',
        proofBundles: (bundles && Array.isArray(bundles.bundles)) ? bundles.bundles : [],
        byosClis: Array.isArray(byos) ? byos : [],
      });
    } catch (_) {}
  }

  async function syncGates() {
    if (!activeClient) return;
    try {
      const gates = await activeClient.call('list_gates', {});
      store.update({ gates: Array.isArray(gates) ? gates : [] });
    } catch (_) {}
  }

  async function syncDiff() {
    if (!activeClient) return;
    try {
      const res = await activeClient.call('workspace_diff', {});
      store.update({ diffText: (res && res.diff) || '' });
    } catch (_) {}
  }

  async function syncProofs() {
    if (!activeClient) return;
    try {
      const res = await activeClient.call('list_proof_bundles', {});
      store.update({ proofBundles: (res && Array.isArray(res.bundles)) ? res.bundles : [] });
    } catch (_) {}
  }

  async function syncByos() {
    if (!activeClient) return;
    try {
      const byos = await activeClient.call('byos_status', {});
      store.update({ byosClis: Array.isArray(byos) ? byos : [] });
    } catch (_) {}
  }

  async function verifyProof(path) {
    if (!activeClient) return;
    try {
      const res = await activeClient.call('verify_proof_bundle', { path });
      store.update({ proofVerifyResult: res });
    } catch (err) {
      store.update({ proofVerifyResult: { ok: false, error: String(err.message || err) } });
    }
  }

  async function decideGate(gateId, decision) {
    if (!activeClient) return;
    try {
      await activeClient.call('decide_gate', { gate_id: gateId, decision, decider: 'web_console' });
      await syncGates();
    } catch (_) {}
  }

  async function switchToSession(sessionId) {
    if (!activeClient) return;
    try {
      await activeClient.call('switch_session', { session_id: sessionId });
      const res = await activeClient.call('get_session_entries', { session_id: sessionId, limit: 80 });
      store.update({
        activeSessionId: sessionId,
        entries: (res && Array.isArray(res.entries)) ? res.entries : [],
        mobileView: 'canvas',
      });
    } catch (_) {}
  }

  async function createNewSession() {
    if (!activeClient) return;
    try {
      const created = await activeClient.call('create_session', {});
      const sid = created && created.session_id ? created.session_id : '';
      store.update({ activeSessionId: sid, entries: [], mobileView: 'canvas' });
      await syncAllData();
    } catch (_) {}
  }

  async function runInspectorRpc(method, rawParams) {
    if (!activeClient) return;
    try {
      const parsed = rawParams.trim() ? JSON.parse(rawParams) : {};
      const out = await activeClient.call(method, parsed);
      store.update({ rpcOutput: JSON.stringify(out, null, 2) });
    } catch (err) {
      store.update({ rpcOutput: 'Error: ' + String(err.message || err) });
    }
  }

  async function sendPrompt() {
    const inp = el('composer-input');
    const text = inp.value.trim();
    if (!text) return;
    inp.value = '';
    store.update({ slashOpen: false });

    if (text === '/diff') { selectTab('diffs'); await syncDiff(); return; }
    if (text === '/gates') { selectTab('gates'); await syncGates(); return; }
    if (text === '/verify') { selectTab('proofs'); await syncProofs(); return; }
    if (text === '/byos') { selectTab('byos'); await syncByos(); return; }
    if (text === '/new') { await createNewSession(); return; }
    if (text === '/doctor') { store.update({ activeTab: 'rpc', inspectorOpen: true, rpcMethod: 'doctor', rpcParams: '{}' }); await runInspectorRpc('doctor', '{}'); return; }

    if (!activeClient) {
      store.update({ transportError: 'Connect your pairing token before sending prompts.' });
      return;
    }
    store.update({ turnRunning: true });
    updateStreamLeaf('', true);
    try {
      await activeClient.call('run_prompt', { prompt: text });
    } catch (err) {
      store.update({ transportError: String(err.message || err) });
    } finally {
      updateStreamLeaf('', true);
      store.update({ turnRunning: false });
      await syncAllData();
    }
  }

  async function cancelActiveTurn() {
    if (!activeClient) return;
    try { await activeClient.call('cancel_turn', {}); } catch (_) {}
  }

  function selectTab(tab) {
    store.update({ activeTab: tab, inspectorOpen: true, mobileView: 'inspector' });
  }

  function applySlashSelection(cmd) {
    const inp = el('composer-input');
    inp.value = cmd;
    store.update({ slashOpen: false });
    inp.focus();
  }

  function toggleTheme() {
    const cur = document.documentElement.getAttribute('data-theme') === 'light' ? 'dark' : 'light';
    if (cur === 'light') document.documentElement.setAttribute('data-theme', 'light');
    else document.documentElement.removeAttribute('data-theme');
    el('theme-btn').textContent = cur === 'light' ? 'Theme: Light' : 'Theme: Dark';
    try { localStorage.setItem('arah_console_theme', cur); } catch (_) {}
  }

  function openPalette() {
    lastFocusedBeforePalette = document.activeElement;
    store.update({ paletteOpen: true, paletteQuery: '', paletteIdx: 0 });
    el('palette-input').value = '';
    el('palette-input').focus();
  }

  function closePalette() {
    store.update({ paletteOpen: false });
    if (lastFocusedBeforePalette && typeof lastFocusedBeforePalette.focus === 'function') {
      lastFocusedBeforePalette.focus();
    }
  }

  async function pollHealthOnce() {
    try {
      const res = await fetch('/health', { cache: 'no-store' });
      const data = await res.json();
      store.update({ health: data });
    } catch (_) {
      store.update({ health: null });
    }
  }

  // Wire DOM event handlers once (explicit events, zero effect loops)
  const storedTheme = (() => { try { return localStorage.getItem('arah_console_theme'); } catch (_) { return null; } })();
  const prefersLight = window.matchMedia && window.matchMedia('(prefers-color-scheme: light)').matches;
  if (storedTheme === 'light' || (!storedTheme && prefersLight)) {
    document.documentElement.setAttribute('data-theme', 'light');
    el('theme-btn').textContent = 'Theme: Light';
  }

  el('pair-connect-btn').addEventListener('click', () => connectWithToken(el('pair-token').value));
  el('pair-token').addEventListener('keydown', (e) => {
    if (e.key === 'Enter') { e.preventDefault(); connectWithToken(el('pair-token').value); }
  });
  el('theme-btn').addEventListener('click', toggleTheme);
  el('palette-btn').addEventListener('click', openPalette);
  el('inspector-toggle-btn').addEventListener('click', () => {
    store.update((s) => ({ ...s, inspectorOpen: !s.inspectorOpen }));
  });
  el('new-session-btn').addEventListener('click', createNewSession);
  el('refresh-all-btn').addEventListener('click', syncAllData);
  el('send-btn').addEventListener('click', sendPrompt);
  el('stop-btn').addEventListener('click', cancelActiveTurn);
  el('session-filter').addEventListener('input', (e) => store.update({ sessionFilter: e.target.value }));
  el('effort-select').addEventListener('change', async (e) => {
    const eff = e.target.value;
    store.update({ effort: eff });
    if (activeClient) {
      try { await activeClient.call('set_effort', { effort: eff }); } catch (_) {}
    }
  });

  document.querySelectorAll('.tab').forEach((t) => {
    t.addEventListener('click', () => selectTab(t.dataset.tab));
  });
  document.querySelectorAll('.mnav-btn').forEach((b) => {
    b.addEventListener('click', () => store.update({ mobileView: b.dataset.mobile }));
  });

  // Composer slash trigger (with t3code isPathWord guard!)
  const composerEl = el('composer-input');
  composerEl.addEventListener('input', () => {
    const v = composerEl.value;
    if (v.startsWith('/') && !v.includes('\n') && !v.includes(' ') && !v.slice(1).includes('/')) {
      const q = v.slice(1).toLowerCase();
      const items = SLASH_COMMANDS.filter(([c, d]) => c.slice(1).includes(q) || d.toLowerCase().includes(q));
      store.update({ slashOpen: items.length > 0, slashItems: items, slashIdx: 0 });
    } else if (store.getSnapshot().slashOpen) {
      store.update({ slashOpen: false });
    }
  });
  composerEl.addEventListener('keydown', (e) => {
    const s = store.getSnapshot();
    if (s.slashOpen && s.slashItems.length) {
      if (e.key === 'ArrowDown') { e.preventDefault(); store.update({ slashIdx: (s.slashIdx + 1) % s.slashItems.length }); return; }
      if (e.key === 'ArrowUp') { e.preventDefault(); store.update({ slashIdx: (s.slashIdx - 1 + s.slashItems.length) % s.slashItems.length }); return; }
      if (e.key === 'Tab') { e.preventDefault(); applySlashSelection(s.slashItems[s.slashIdx][0]); return; }
      if (e.key === 'Escape') { e.preventDefault(); store.update({ slashOpen: false }); return; }
      if (e.key === 'Enter' && !e.shiftKey) {
        e.preventDefault();
        applySlashSelection(s.slashItems[s.slashIdx][0]);
        sendPrompt();
        return;
      }
    }
    if (e.key === 'Enter' && !e.shiftKey) {
      e.preventDefault();
      sendPrompt();
    }
  });

  // Command palette keyboard + backdrop handling
  el('palette-backdrop').addEventListener('click', (e) => { if (e.target === el('palette-backdrop')) closePalette(); });
  el('palette-input').addEventListener('input', (e) => store.update({ paletteQuery: e.target.value, paletteIdx: 0 }));
  el('palette-input').addEventListener('keydown', (e) => {
    const s = store.getSnapshot();
    const matches = derivePaletteItems(s);
    if (e.key === 'Escape') { e.preventDefault(); closePalette(); return; }
    if (e.key === 'Tab') { e.preventDefault(); return; } // focus trap inside palette
    if (e.key === 'ArrowDown' && matches.length) { e.preventDefault(); store.update({ paletteIdx: (s.paletteIdx + 1) % matches.length }); return; }
    if (e.key === 'ArrowUp' && matches.length) { e.preventDefault(); store.update({ paletteIdx: (s.paletteIdx - 1 + matches.length) % matches.length }); return; }
    if (e.key === 'Enter' && matches.length) {
      e.preventDefault();
      const chosen = matches[Math.min(s.paletteIdx, matches.length - 1)];
      closePalette();
      chosen.run();
    }
  });

  window.addEventListener('keydown', (e) => {
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
      e.preventDefault();
      if (store.getSnapshot().paletteOpen) closePalette(); else openPalette();
    }
  });

  // Initial synchronous render + one-shot health check + auto-connect if #pair= was supplied
  render(store.getSnapshot());
  pollHealthOnce();
  const initialToken = consumeInitialPairToken();
  if (initialToken) {
    el('pair-token').value = initialToken;
    connectWithToken(initialToken);
  }
})();
"###;

/// Self-contained interactive Antigravity MCP App (`ui://arah-agent/console.html`, MIME
/// `text/html;profile=mcp-app`) implementing the `io.modelcontextprotocol/ui` postMessage bridge:
/// inherits host theme tokens, calls `arah-agent` MCP tools directly, and pushes verified context
/// back to Antigravity via `ui/update-model-context`.
pub const MCP_APP_HTML: &str = r###"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>arah-agent Control Surface</title>
<style>
  :root {
    --bg: var(--color-background-primary, oklch(0.11 0.007 250));
    --surface: var(--color-background-secondary, oklch(0.16 0.009 250));
    --border: var(--color-border-primary, oklch(1 0 0 / 0.12));
    --fg: var(--color-text-primary, oklch(0.94 0.008 250));
    --muted: var(--color-text-secondary, oklch(0.72 0.015 250));
    --accent: var(--color-accent-primary, oklch(0.75 0.14 235));
    --ok: oklch(0.76 0.14 155);
    --warn: oklch(0.80 0.13 78);
    --font-sans: var(--font-sans, -apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif);
    --font-mono: var(--font-mono, "SF Mono", Menlo, Consolas, monospace);
  }
  * { box-sizing: border-box; }
  body { margin: 0; padding: 12px; background: var(--bg); color: var(--fg); font-family: var(--font-sans); font-size: 13px; }
  .head { display: flex; justify-content: space-between; align-items: center; gap: 8px; margin-bottom: 10px; }
  .title { font-weight: 650; font-size: 14px; }
  .bar { display: flex; gap: 6px; flex-wrap: wrap; }
  button { font-family: inherit; font-size: 12px; color: var(--fg); background: var(--surface); border: 1px solid var(--border); border-radius: 6px; padding: 5px 9px; cursor: pointer; }
  button:hover { border-color: var(--accent); color: var(--accent); }
  .card { background: var(--surface); border: 1px solid var(--border); border-radius: 8px; padding: 10px 12px; margin-bottom: 8px; }
  pre { margin: 6px 0 0; font-family: var(--font-mono); font-size: 11.5px; color: var(--muted); white-space: pre-wrap; word-break: break-word; max-height: 360px; overflow: auto; }
  .status { font-size: 11.5px; color: var(--ok); font-family: var(--font-mono); }
</style>
</head>
<body>
  <div class="head">
    <span class="title">arah-agent Verification &amp; Harness Surface</span>
    <span class="status" id="mcp-status">ready</span>
  </div>
  <div class="bar">
    <button type="button" data-tool="watchdog_status">Compute Watchdog</button>
    <button type="button" data-tool="vfs_read" data-args='{"uri":"tape://list"}'>Tape Drops</button>
    <button type="button" id="attach-btn">Attach Status to Model Context</button>
  </div>
  <div class="card">
    <pre id="out">Select an action to query the live arah-agent MCP server.</pre>
  </div>
  <script>
    (function () {
      let rpcId = 1;
      const pending = new Map();
      let lastResult = '';
      function postRpc(method, params) {
        const id = rpcId++;
        return new Promise((resolve, reject) => {
          pending.set(id, { resolve, reject });
          window.parent.postMessage({ jsonrpc: '2.0', id, method, params: params || {} }, '*');
        });
      }
      window.addEventListener('message', (ev) => {
        const msg = ev.data;
        if (!msg || typeof msg !== 'object') return;
        if (msg.id && pending.has(msg.id)) {
          const h = pending.get(msg.id);
          pending.delete(msg.id);
          if (msg.error) h.reject(new Error(msg.error.message || 'MCP App RPC error'));
          else h.resolve(msg.result);
        }
        if (msg.method === 'ui/notifications/tool-result' && msg.params) {
          lastResult = JSON.stringify(msg.params, null, 2);
          document.getElementById('out').textContent = lastResult;
        }
      });
      postRpc('ui/initialize', {
        appInfo: { name: 'arah-agent-console', version: '0.4.0' },
        appCapabilities: {},
        protocolVersion: '2026-01-26'
      }).then(() => {
        window.parent.postMessage({ jsonrpc: '2.0', method: 'ui/notifications/initialized', params: {} }, '*');
        document.getElementById('mcp-status').textContent = 'connected';
      }).catch(() => {});

      document.querySelectorAll('button[data-tool]').forEach((btn) => {
        btn.addEventListener('click', async () => {
          const name = btn.dataset.tool;
          const args = btn.dataset.args ? JSON.parse(btn.dataset.args) : {};
          document.getElementById('mcp-status').textContent = 'running ' + name;
          try {
            const res = await postRpc('tools/call', { name, arguments: args });
            lastResult = JSON.stringify(res, null, 2);
            document.getElementById('out').textContent = lastResult;
            document.getElementById('mcp-status').textContent = 'ok';
          } catch (e) {
            document.getElementById('out').textContent = 'Error: ' + String(e.message || e);
            document.getElementById('mcp-status').textContent = 'error';
          }
        });
      });
      document.getElementById('attach-btn').addEventListener('click', async () => {
        if (!lastResult) return;
        try {
          await postRpc('ui/update-model-context', {
            content: [{ type: 'text', text: 'arah-agent live telemetry:\n' + lastResult.slice(0, 3000) }]
          });
          document.getElementById('mcp-status').textContent = 'attached to context';
        } catch (_) {}
      });
    })();
  </script>
</body>
</html>
"###;
