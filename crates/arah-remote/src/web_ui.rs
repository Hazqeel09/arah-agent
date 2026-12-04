//! Zero-build, strict-CSP, live `arah-e2ee-v2` Web & Mobile Workspace Console (`WEB_CONSOLE_HTML`,
//! `WEB_CONSOLE_CSS`, `WEB_CONSOLE_JS`) + Antigravity MCP App (`MCP_APP_HTML`, `ui://arah-agent/console.html`).
//!
//! Architecture & craft:
//! - Modeled on `t3code` (3-pane thread/canvas/inspector layout, attached priority banner stack,
//!   quiet structural vs live streaming leaf split, OKLCH tinted neutrals, inset focus rings,
//!   stepped GPU-safe motion) & `impeccable` product register (zero slop, zero em-dashes).
//! - Unidirectional external store (`createStore` with `(state, prevState)` slice-guarded rendering):
//!   zero cascading effects, zero focus-clobbering re-renders, zero `innerHTML` XSS sinks, strict CSP.
//! - Serialized `sendChain` + `recvChain` browser `arah-e2ee-v2` crypto (RFC 7748 X25519 + WebCrypto
//!   SHA-256 + HKDF-SHA256 + directional AES-256-GCM with strict monotonic seq & AAD).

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
    <aside class="rail" id="rail-pane" tabindex="-1" aria-label="Sessions">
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
        <div class="rail-stat"><span>Agents</span><span class="mono" id="stat-agents">0</span></div>
        <div class="rail-stat"><span>Pending Gates</span><span class="mono" id="stat-gates">0</span></div>
        <div class="rail-stat"><span>Guards</span><span class="mono" id="stat-guards">0</span></div>
      </div>
    </aside>

    <main class="canvas" id="canvas-pane" tabindex="-1" aria-label="Conversation">
      <div class="canvas-head">
        <div class="thread-meta">
          <span class="thread-title" id="active-thread-title">Connect to start or inspect a session</span>
          <span class="thread-sub mono" id="active-thread-id"></span>
        </div>
        <div class="canvas-controls">
          <button id="toggle-outputs-btn" class="btn sm" type="button" aria-pressed="false" title="Toggle all tool and verifier outputs (Ctrl+O)">Expand outputs (Ctrl+O)</button>
          <button id="refresh-all-btn" class="btn sm" type="button">Sync</button>
        </div>
      </div>

      <div class="timeline-wrap">
        <div class="timeline" id="timeline" role="log" aria-live="polite">
          <div class="empty-state" id="empty-state">
            <h3>Verification-first workspace ready</h3>
            <p>Paste the pairing token from <code>arah-agent daemon</code> (or open the <code>#pair=</code> link) to stream live turns, review diffs, audit <code>arah-pce-v1</code> proofs, and approve Decision Gates atomically.</p>
          </div>
          <div id="timeline-entries"></div>
          <div id="stream-leaf" class="msg assistant streaming" hidden></div>
        </div>
        <button id="jump-latest-btn" class="btn sm jump-pill" type="button" hidden>Jump to latest</button>
      </div>

      <div class="composer-dock">
        <div class="banner-stack" id="banner-stack" aria-live="polite"></div>
        <div class="slash-popover" id="slash-popover" role="listbox" hidden></div>
        <div class="composer-box">
          <textarea id="composer-input" rows="2" placeholder="Message arah-agent... (/ commands, @ files, Enter send/steer, Shift+Enter newline)" aria-label="Prompt composer"></textarea>
          <div class="composer-bar">
            <div class="composer-left">
              <label class="sr-only" for="model-select">Active model</label>
              <select id="model-select" class="select sm" title="Active model">
                <option value="default">Model: default</option>
              </select>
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
              <button id="queue-btn" class="btn sm" type="button" hidden title="Queue as follow-up turn">Queue</button>
              <button id="steer-btn" class="btn primary sm" type="button" hidden title="Inject steering note into active turn">Steer</button>
              <button id="stop-btn" class="btn danger sm" type="button" hidden>Stop</button>
              <button id="send-btn" class="btn primary sm" type="button">Send</button>
            </div>
          </div>
        </div>
      </div>
    </main>

    <aside class="inspector" id="inspector-pane" tabindex="-1" aria-label="Inspector">
      <div class="tab-bar" role="tablist" aria-label="Inspector views">
        <button class="tab active" role="tab" aria-selected="true" tabindex="0" data-tab="gates" type="button">Gates <span class="tab-badge" id="gates-badge" hidden>0</span></button>
        <button class="tab" role="tab" aria-selected="false" tabindex="-1" data-tab="agents" type="button">Agents <span class="tab-badge" id="agents-badge" hidden>0</span></button>
        <button class="tab" role="tab" aria-selected="false" tabindex="-1" data-tab="diffs" type="button">Diffs</button>
        <button class="tab" role="tab" aria-selected="false" tabindex="-1" data-tab="proofs" type="button">Proofs</button>
        <button class="tab" role="tab" aria-selected="false" tabindex="-1" data-tab="byos" type="button">BYOS</button>
        <button class="tab" role="tab" aria-selected="false" tabindex="-1" data-tab="rpc" type="button">RPC</button>
      </div>
      <div class="inspector-body" id="inspector-body" role="tabpanel"></div>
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
  --border: oklch(0.92 0.012 250 / 0.10);
  --border-strong: oklch(0.92 0.012 250 / 0.19);
  --fg: oklch(0.94 0.007 250);
  --muted: oklch(0.75 0.014 250);
  --dim: oklch(0.68 0.015 250);
  --accent: oklch(0.76 0.14 235);
  --ok: oklch(0.76 0.14 155);
  --warn: oklch(0.81 0.13 78);
  --err: oklch(0.72 0.16 18);
  --sel: oklch(0.22 0.022 242);
  --code-bg: oklch(0.11 0.008 250);
  --ins-bg: oklch(0.20 0.05 155);
  --del-bg: oklch(0.21 0.06 18);
  --user-bg: oklch(0.19 0.018 242);
  --user-border: oklch(0.76 0.09 235 / 0.34);
  --user-badge-bg: oklch(0.25 0.032 240);
  --radius: 8px;
  --text-xs: 11px;
  --text-sm: 12px;
  --text-md: 13.5px;
  --text-lg: 15px;
  --font-sans: -apple-system, BlinkMacSystemFont, "Segoe UI", "Inter", system-ui, sans-serif;
  --font-mono: "SF Mono", "SFMono-Regular", Menlo, Monaco, Consolas, "Liberation Mono", monospace;
}

[data-theme="light"] {
  --bg: oklch(0.985 0.004 245);
  --rail-bg: oklch(0.962 0.006 245);
  --surface: oklch(0.992 0.003 245);
  --surface-2: oklch(0.944 0.008 245);
  --border: oklch(0.20 0.015 250 / 0.12);
  --border-strong: oklch(0.20 0.015 250 / 0.24);
  --fg: oklch(0.18 0.015 250);
  --muted: oklch(0.40 0.018 250);
  --dim: oklch(0.45 0.018 250);
  --accent: oklch(0.45 0.17 245);
  --ok: oklch(0.42 0.14 155);
  --warn: oklch(0.46 0.14 64);
  --err: oklch(0.46 0.18 22);
  --sel: oklch(0.92 0.022 242);
  --code-bg: oklch(0.954 0.006 245);
  --ins-bg: oklch(0.93 0.04 155);
  --del-bg: oklch(0.93 0.04 20);
  --user-bg: oklch(0.945 0.016 242);
  --user-border: oklch(0.45 0.11 245 / 0.32);
  --user-badge-bg: oklch(0.89 0.028 242);
}

*, *::before, *::after { box-sizing: border-box; }

html, body {
  margin: 0;
  height: 100%;
  background: var(--bg);
  color: var(--fg);
  font-family: var(--font-sans);
  font-size: var(--text-md);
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

.brand { font-weight: 650; font-size: var(--text-md); letter-spacing: 0.01em; }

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
  font-size: var(--text-xs);
  padding: 2px 7px;
  border-radius: 999px;
  border: 1px solid var(--border);
  background: var(--surface);
  color: var(--muted);
}
.pill.ok { color: var(--ok); border-color: var(--border-strong); }
.pill.warn { color: var(--warn); }
.pill.err { color: var(--err); }

.meta-text { font-size: var(--text-sm); color: var(--muted); }

.btn {
  font-family: inherit;
  font-size: var(--text-sm);
  font-weight: 500;
  color: var(--fg);
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 6px;
  padding: 5px 10px;
  cursor: pointer;
  transition: background-color 140ms ease-out, border-color 140ms ease-out;
}
.btn.sm { font-size: var(--text-xs); padding: 4px 8px; }
.btn:hover:not(:disabled) { background: var(--sel); border-color: var(--border-strong); }
.btn:active:not(:disabled) { opacity: 0.88; }
.btn:disabled { opacity: 0.45; cursor: not-allowed; }
.btn:focus-visible, .tab:focus-visible, .input:focus-visible, .select:focus-visible,
textarea:focus-visible, .session-row:focus-visible, summary:focus-visible,
.rail:focus-visible, .canvas:focus-visible, .inspector:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: -2px;
}
.btn.primary { border-color: var(--accent); color: var(--accent); }
.btn.ok { border-color: var(--ok); color: var(--ok); }
.btn.danger { border-color: var(--err); color: var(--err); }

kbd {
  font-family: var(--font-mono);
  font-size: var(--text-xs);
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
.pair-label { font-size: var(--text-sm); font-weight: 600; color: var(--fg); }
.pair-hint { font-size: var(--text-sm); color: var(--muted); }
.pair-hint.err { color: var(--err); }

.input, .select {
  font-family: inherit;
  font-size: var(--text-sm);
  color: var(--fg);
  background: var(--code-bg);
  border: 1px solid var(--border);
  border-radius: 6px;
  padding: 5px 9px;
}
.input.sm, .select.sm { font-size: var(--text-xs); padding: 4px 7px; }
#pair-token { min-width: 240px; flex: 0 1 340px; }
#model-select { max-width: 190px; }

.workspace {
  flex: 1 1 auto;
  min-height: 0;
  display: grid;
  grid-template-columns: 248px minmax(0, 1fr) 368px;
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
  font-size: var(--text-xs);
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
  font-size: var(--text-sm);
  font-weight: 550;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.session-row .s-meta {
  font-size: var(--text-xs);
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
  font-size: var(--text-xs);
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
  font-size: var(--text-md);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.thread-sub { font-size: var(--text-xs); color: var(--dim); }
.canvas-controls {
  display: flex;
  align-items: center;
  gap: 6px;
  flex-shrink: 0;
}

.timeline-wrap {
  flex: 1 1 auto;
  min-height: 0;
  position: relative;
  display: flex;
  flex-direction: column;
}

.timeline {
  flex: 1 1 auto;
  min-height: 0;
  overflow-y: auto;
  scrollbar-gutter: stable;
  padding: 16px 20px;
}

.jump-pill {
  position: absolute;
  bottom: 12px;
  left: 50%;
  transform: translateX(-50%);
  z-index: 10;
  background: var(--surface-2);
  border-color: var(--accent);
  color: var(--accent);
  border-radius: 999px;
  padding: 5px 12px;
}
.jump-pill[hidden] { display: none; }

.empty-state {
  max-width: 58ch;
  margin: 40px auto;
  padding: 18px 20px;
  border: 1px solid var(--border);
  border-radius: var(--radius);
  background: var(--surface);
}
.empty-state h3 { margin: 0 0 8px; font-size: var(--text-lg); }
.empty-state p { margin: 0; color: var(--muted); font-size: var(--text-md); }
.empty-state code {
  font-family: var(--font-mono);
  font-size: var(--text-sm);
  background: var(--code-bg);
  padding: 1px 5px;
  border-radius: 4px;
  color: var(--fg);
}

.msg {
  max-width: 74ch;
  margin: 0 auto 14px;
  padding: 10px 14px;
  border-radius: var(--radius);
  border: 1px solid var(--border);
  background: var(--surface);
}
.msg.user {
  background: var(--user-bg);
  border: 1px solid var(--user-border);
  padding: 11px 14px;
}
.msg.user .msg-body {
  white-space: pre-wrap;
  word-break: break-word;
}
.msg.tool {
  background: var(--code-bg);
  padding: 7px 11px;
  font-size: var(--text-sm);
}
.msg.compaction {
  background: transparent;
  border: 1px dashed var(--border-strong);
  padding: 6px 11px;
  font-size: var(--text-xs);
  color: var(--muted);
}
.msg.compaction details { margin: 0; }
.msg.compaction summary {
  cursor: pointer;
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 8px;
  font-family: var(--font-mono);
  font-size: var(--text-xs);
  color: var(--muted);
}
.msg-head {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 8px;
  margin-bottom: 6px;
  font-size: var(--text-xs);
  color: var(--dim);
  text-transform: uppercase;
  letter-spacing: 0.05em;
}
.msg-head-left, .msg-head-right {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
}
.msg-badge {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  padding: 1px 7px;
  border-radius: 999px;
  border: 1px solid var(--border-strong);
  background: var(--surface);
  color: var(--fg);
  font-family: var(--font-mono);
  font-size: var(--text-xs);
  font-weight: 600;
  text-transform: none;
  letter-spacing: 0.01em;
}
.msg.user .msg-badge.you {
  background: var(--user-badge-bg);
  border-color: var(--user-border);
  color: var(--accent);
}
.msg-badge.steered {
  color: var(--warn);
  border-color: var(--warn);
  background: transparent;
}
.msg-badge.queued {
  color: var(--accent);
  border-color: var(--accent);
  background: transparent;
}
.msg-badge.pending {
  color: var(--muted);
  border-color: var(--border-strong);
  background: transparent;
}
.msg-ts {
  font-family: var(--font-mono);
  font-size: var(--text-xs);
  color: var(--dim);
  text-transform: none;
  letter-spacing: 0;
}
.msg-body {
  word-break: break-word;
  font-size: var(--text-md);
}
.msg-body p { margin: 0 0 8px; }
.msg-body p:last-child { margin-bottom: 0; }
.msg-body h1, .msg-body h2, .msg-body h3 { margin: 10px 0 6px; font-size: var(--text-lg); font-weight: 650; }
.msg-body ul, .msg-body ol { margin: 4px 0 8px; padding-left: 20px; }
.msg-body li { margin-bottom: 2px; }
.msg-body a { color: var(--accent); text-decoration: underline; }
.msg-body code {
  font-family: var(--font-mono);
  font-size: var(--text-sm);
  background: var(--code-bg);
  padding: 1px 4px;
  border-radius: 4px;
}
.md-quote {
  margin: 6px 0;
  padding: 6px 10px;
  border: 1px solid var(--border);
  border-radius: 6px;
  background: var(--code-bg);
  color: var(--muted);
}
.md-code-wrap {
  margin: 8px 0;
  border: 1px solid var(--border);
  border-radius: 6px;
  overflow: hidden;
  background: var(--code-bg);
}
.md-code-head {
  display: flex;
  justify-content: space-between;
  align-items: center;
  padding: 4px 9px;
  border-bottom: 1px solid var(--border);
  background: var(--rail-bg);
  font-family: var(--font-mono);
  font-size: var(--text-xs);
  color: var(--muted);
}
.md-pre {
  margin: 0;
  padding: 8px 10px;
  font-family: var(--font-mono);
  font-size: var(--text-sm);
  overflow-x: auto;
  white-space: pre;
  color: var(--fg);
}
.md-table {
  border-collapse: collapse;
  width: 100%;
  margin: 8px 0;
  font-size: var(--text-sm);
}
.md-table th, .md-table td {
  border: 1px solid var(--border);
  padding: 4px 8px;
  text-align: left;
}
.md-table th { background: var(--rail-bg); font-weight: 600; }

.tool-details {
  margin: 6px 0;
  border: 1px solid var(--border);
  border-radius: 6px;
  background: var(--code-bg);
  padding: 5px 9px;
  font-size: var(--text-sm);
}
.tool-details.auto-refine-details {
  border-color: var(--user-border);
  background: var(--surface);
}
.tool-details summary {
  cursor: pointer;
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 8px;
  font-family: var(--font-mono);
  font-size: var(--text-xs);
  color: var(--muted);
}
.tool-details summary .t-label {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  min-width: 0;
}
.tool-details summary .t-meta {
  flex-shrink: 0;
  color: var(--dim);
}
.tool-details .t-ok { color: var(--ok); }
.tool-details .t-err { color: var(--err); }
.tool-details .t-run { color: var(--accent); }
.tool-details .t-refine { color: var(--accent); font-weight: 600; }

.msg.streaming .stream-body::after {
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
  font-size: var(--text-sm);
}
.banner-card.ok { border-color: var(--ok); }
.banner-card.warn { border-color: var(--warn); }
.banner-card.err { border-color: var(--err); }
.banner-actions { display: flex; gap: 6px; align-items: center; }

.slash-popover {
  margin-bottom: 4px;
  background: var(--surface);
  border: 1px solid var(--border-strong);
  border-radius: var(--radius);
  max-height: 220px;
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
  font-size: var(--text-sm);
}
.slash-item[aria-selected="true"], .slash-item:hover { background: var(--sel); }
.slash-item .s-cmd { font-family: var(--font-mono); color: var(--accent); }
.slash-item .s-desc { color: var(--muted); font-size: var(--text-xs); text-align: right; }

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
  overflow-y: auto;
}
@media (pointer: fine) {
  .composer-box textarea { font-size: var(--text-md); }
}
.composer-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  flex-wrap: wrap;
  padding: 6px 10px;
  border-top: 1px solid var(--border);
  background: var(--rail-bg);
}
.composer-left, .composer-right {
  display: flex;
  align-items: center;
  gap: 6px;
  flex-wrap: wrap;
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
  overflow-x: auto;
  white-space: nowrap;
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
  font-size: var(--text-sm);
  font-weight: 550;
  padding: 9px 7px 7px;
  cursor: pointer;
}
.tab:hover { color: var(--fg); }
.tab.active {
  color: var(--accent);
  border-bottom-color: var(--accent);
}
.tab-badge {
  font-family: var(--font-mono);
  font-size: var(--text-xs);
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
  padding: 12px 14px;
}

.insp-section {
  padding-bottom: 12px;
}
.insp-section + .insp-section {
  border-top: 1px solid var(--border);
  padding-top: 12px;
}
.section-head {
  margin: 0 0 6px;
  font-size: var(--text-sm);
  font-weight: 600;
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 6px;
}
.insp-row {
  padding: 8px 0;
  border-top: 1px solid var(--border);
}
.insp-row:first-of-type { border-top: none; }

.code-pre {
  margin: 6px 0 0;
  padding: 8px 10px;
  border-radius: 6px;
  background: var(--code-bg);
  border: 1px solid var(--border);
  font-family: var(--font-mono);
  font-size: var(--text-xs);
  overflow-x: auto;
  white-space: pre;
  color: var(--muted);
}
.diff-file-details {
  border-top: 1px solid var(--border);
  padding: 6px 0;
}
.diff-file-details summary {
  cursor: pointer;
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 8px;
  font-family: var(--font-mono);
  font-size: var(--text-xs);
  padding: 3px 0;
}
.diff-stats { display: flex; gap: 6px; font-family: var(--font-mono); font-size: var(--text-xs); }
.diff-stats .st-add { color: var(--ok); }
.diff-stats .st-del { color: var(--err); }
.diff-line { display: block; padding: 0 4px; }
.diff-line.add { background: var(--ins-bg); color: var(--ok); }
.diff-line.del { background: var(--del-bg); color: var(--err); }
.diff-line.hunk { color: var(--accent); }

.palette-backdrop {
  position: fixed;
  inset: 0;
  background: oklch(0.06 0.010 250 / 0.68);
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
  font-size: var(--text-md);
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
  font-size: var(--text-sm);
}
.palette-row[aria-selected="true"] { background: var(--sel); }
.palette-row .name { font-family: var(--font-mono); color: var(--accent); }
.palette-row .desc { color: var(--muted); font-size: var(--text-xs); text-align: right; }
.palette-empty { padding: 18px 12px; text-align: center; color: var(--dim); font-size: var(--text-sm); }

.mobile-nav { display: none; }

@media (max-width: 920px) {
  .workspace, .workspace.inspector-hidden {
    grid-template-columns: 1fr;
  }
  .rail, .canvas, .inspector { display: none; }
  .workspace[data-mobile-view="rail"] .rail { display: flex; }
  .workspace[data-mobile-view="canvas"] .canvas { display: flex; }
  .workspace[data-mobile-view="inspector"] .inspector { display: flex; }
  .btn, .tab, .mnav-btn, .session-row { min-height: 44px; }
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
    font-size: var(--text-sm);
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
  //    Matches crates/arah-remote/src/e2ee.rs byte-for-byte with strict
  //    serialized sendChain & recvChain so concurrent RPCs NEVER race seq!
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
    const bin = atob(String(str || '').trim());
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
      this.sendChain = Promise.resolve();
      this.recvChain = Promise.resolve();
    }

    async connect() {
      if (!globalThis.crypto || !globalThis.crypto.subtle) {
        throw new Error(
          'WebCrypto requires HTTPS or localhost. Open via http://127.0.0.1, Tailscale Serve HTTPS, or an SSH local port forward (ssh -L).'
        );
      }
      const secret = new Uint8Array(32);
      crypto.getRandomValues(secret);
      const base9 = new Uint8Array(32);
      base9[0] = 9;
      const clientPub = x25519(secret, base9);

      return new Promise((resolve, reject) => {
        const ws = new WebSocket(this.wsUrl);
        this.ws = ws;
        let handshook = false;
        let settled = false;
        const failHandshake = (err) => {
          if (!settled) {
            settled = true;
            reject(err);
          }
        };

        ws.addEventListener('open', () => {
          ws.send(JSON.stringify({
            protocol: PROTO,
            client_pub_b64: b64Encode(clientPub),
            auth_token: this.token,
          }));
        });

        ws.addEventListener('message', (ev) => {
          const dataStr = String(ev.data);
          this.recvChain = this.recvChain.then(async () => {
            try {
              const raw = JSON.parse(dataStr);
              if (!handshook) {
                if (raw.ok === false || raw.protocol !== PROTO || !raw.server_pub_b64) {
                  const msg = raw.error || 'E2EE handshake rejected';
                  ws.close();
                  failHandshake(new Error(msg));
                  return;
                }
                const serverPub = b64Decode(raw.server_pub_b64);
                if (serverPub.length !== 32) {
                  ws.close();
                  failHandshake(new Error('Invalid server X25519 key length'));
                  return;
                }
                const sid = String(raw.session_id || '').trim();
                if (!sid) {
                  ws.close();
                  failHandshake(new Error('Empty E2EE session_id in ServerHello'));
                  return;
                }
                const shared = x25519(secret, serverPub);
                if (shared.every((b) => b === 0)) {
                  ws.close();
                  failHandshake(new Error('Low-order X25519 shared secret'));
                  return;
                }
                this.sessionId = sid;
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
                settled = true;
                resolve(this.sessionId);
                return;
              }

              if (
                raw.protocol !== PROTO ||
                raw.dir !== 's2c' ||
                typeof raw.seq !== 'number' ||
                !Number.isSafeInteger(raw.seq) ||
                raw.seq <= this.lastRecvSeq
              ) {
                ws.close();
                return;
              }
              const nonce = deriveNonce(this.recvIv, raw.seq);
              const aad = TE.encode(`${PROTO}|${this.sessionId}|s2c|${raw.seq}`);
              const ct = b64Decode(raw.ciphertext_b64);
              const ptBuf = await crypto.subtle.decrypt(
                { name: 'AES-GCM', iv: nonce, additionalData: aad },
                this.recvKey,
                ct,
              );
              this.lastRecvSeq = raw.seq;
              const msg = JSON.parse(TD.decode(new Uint8Array(ptBuf)));
              if (msg.event || msg.type === 'auto_refine') {
                // Isolate UI event callbacks so a DOM bug NEVER tears down the E2EE transport!
                try { this.handlers.onEvent(msg); } catch (_) {}
              } else if (msg.id !== undefined && this.pending.has(String(msg.id))) {
                const entry = this.pending.get(String(msg.id));
                this.pending.delete(String(msg.id));
                if (msg.ok) entry.resolve(msg.result);
                else entry.reject(new Error(msg.error || 'RPC failed'));
              }
            } catch (err) {
              ws.close();
              if (!handshook) failHandshake(err);
            }
          });
        });

        ws.addEventListener('close', () => {
          // Wait for any already-received frames queued in recvChain before rejecting pending RPCs!
          this.recvChain.finally(() => {
            for (const [, p] of this.pending) p.reject(new Error('Connection closed'));
            this.pending.clear();
            if (!handshook) failHandshake(new Error('WebSocket closed during handshake'));
            else this.handlers.onClose(this.closedByUser);
          });
        });

        ws.addEventListener('error', () => {
          if (!handshook) failHandshake(new Error('WebSocket transport error'));
        });
      });
    }

    call(method, params = {}) {
      return new Promise((resolve, reject) => {
        this.sendChain = this.sendChain.then(async () => {
          if (!this.ws || this.ws.readyState !== WebSocket.OPEN) {
            reject(new Error('Not connected'));
            return;
          }
          const id = 'r_' + (this.nextReqId++);
          const payload = TE.encode(JSON.stringify({ id, method, params }));
          this.sendSeq += 1;
          const seq = this.sendSeq;
          const nonce = deriveNonce(this.sendIv, seq);
          const aad = TE.encode(`${PROTO}|${this.sessionId}|c2s|${seq}`);
          const ctBuf = await crypto.subtle.encrypt(
            { name: 'AES-GCM', iv: nonce, additionalData: aad },
            this.sendKey,
            payload,
          );
          if (!this.ws || this.ws.readyState !== WebSocket.OPEN) {
            reject(new Error('Connection closed before send'));
            return;
          }
          this.pending.set(id, { resolve, reject });
          this.ws.send(JSON.stringify({
            protocol: PROTO,
            seq,
            dir: 'c2s',
            ciphertext_b64: b64Encode(new Uint8Array(ctBuf)),
          }));
        }).catch((err) => {
          reject(err);
        });
      });
    }

    close() {
      this.closedByUser = true;
      if (this.ws) this.ws.close();
    }
  }

  // Export transport class in non-browser Node.js E2E harness when module/global hook is present
  if (typeof globalThis !== 'undefined' && globalThis.__ARAH_EXPORT_E2EE_CLIENT__) {
    globalThis.__ARAH_E2EE_CLIENT_CLASS__ = ArahE2eeClient;
    return;
  }

  // =========================================================================
  // 2. Unidirectional External Store (Zero-Effect, Slice-Guarded Rendering)
  // =========================================================================
  function createStore(initial) {
    let state = initial;
    const listeners = new Set();
    return {
      getSnapshot: () => state,
      subscribe: (fn) => { listeners.add(fn); return () => listeners.delete(fn); },
      update: (patchOrFn) => {
        const prev = state;
        const next = typeof patchOrFn === 'function' ? patchOrFn(prev) : { ...prev, ...patchOrFn };
        if (next === prev) return;
        state = next;
        for (const fn of listeners) fn(state, prev);
      },
    };
  }

  function consumeInitialPairToken() {
    let found = '';
    const hash = location.hash || '';
    const mHash = hash.match(/(?:^|[#&])(?:pair|token)=([^&]+)/);
    if (mHash) {
      try { found = decodeURIComponent(mHash[1]); } catch (_) { found = ''; }
    }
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
    ['/agents', 'Inspect live managed multi-harness agents'],
    ['/expand', 'Toggle all tool and verifier outputs (Ctrl+O)'],
    ['/auto-refine', 'Configure or check auto-refine [on|off|status]'],
    ['/doctor', 'Run full environment health check'],
    ['/byos', 'Inspect Antigravity, Codex, Kimi, Claude CLIs'],
    ['/help', 'Show available slash commands and shortcuts'],
    ['/clear', 'Clear timeline viewport (idle only)'],
    ['/new', 'Create and switch to a fresh JSONL session (idle only)'],
  ];

  const RPCS = [
    ['doctor', '{}', 'Full environment, Lean 4 & venv health check'],
    ['status', '{}', 'Daemon status, profile & pending gates'],
    ['agent.list', '{}', 'List managed multi-harness agent sessions'],
    ['refine.status', '{}', 'Inspect auto-refine config, passes & verifiers'],
    ['refine.list', '{"limit":20}', 'List continual auto-refine revisions and diffs'],
    ['refine.rollback', '{"revision_id":""}', 'Roll back an auto-refine revision by ID'],
    ['list_sessions', '{}', 'List workspace JSONL sessions'],
    ['list_gates', '{}', 'List active & decided SQLite Decision Gates'],
    ['list_guards', '{}', 'Locked monotonic security & scientific guards'],
    ['workspace_diff', '{}', 'Unified workspace git diff'],
    ['list_proof_bundles', '{}', 'List sealed arah-pce-v1 proof bundles'],
    ['byos_status', '{}', 'Passive probe of Antigravity/Codex/Kimi/Claude CLIs'],
    ['list_models', '{}', 'List available models for current provider'],
    ['list_files', '{"limit":40}', 'List workspace files for @file mentions'],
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
    optimisticUserMsg: null,
    optimisticSteers: [],
    autoRefineCards: [],
    outputsExpanded: false,
    gates: [],
    agents: [],
    agentInspect: null,
    guards: [],
    diffText: '',
    proofBundles: [],
    proofVerifyResult: null,
    byosClis: [],
    workspaceFiles: [],
    models: ['default'],
    provider: null,
    turnRunning: false,
    effort: 'off',
    noticeBanner: '',
    noticeTone: '',
    rpcMethod: 'doctor',
    rpcParams: '{}',
    rpcOutput: '',
    paletteOpen: false,
    paletteQuery: '',
    paletteIdx: 0,
    slashOpen: false,
    slashMode: 'slash', // 'slash' | 'file'
    slashIdx: 0,
    slashItems: [],
  });

  // Ephemeral streaming leaf state kept outside structural store (zero whole-timeline re-renders)
  let activeStreamText = '';
  let activeThinkingText = '';
  let activeTools = []; // { call_id, name, args_preview, ok, elapsed_ms, summary, diff, output_preview, output_full, output_lines, done }
  let activeRefines = []; // normalized auto_refine items emitted during active stream
  let activeClient = null;
  let connectingClient = null;
  let lastFocusedBeforePalette = null;
  let streamLeafNodes = null;
  let rpcTabNodes = null;
  let userScrolledAway = false;
  let lastServerEntryId = '';
  let syncInFlight = null;
  let syncInFlightTurnFinished = false;
  let syncPendingOpts = null;
  let lastTurnFinishedSyncAt = 0;
  const MAX_AUTO_REFINE_CARDS = 50;

  const el = (id) => document.getElementById(id);
  const wsUrl = (location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/ws';

  // Pure derived helpers
  function derivePendingGates(s) {
    return (s.gates || []).filter((g) => !g.winner);
  }
  function deriveAttentionAgents(s) {
    return (s.agents || []).filter((a) => !a.stopped && (a.state === 'blocked' || a.unseen_done));
  }
  function deriveBlockedAgents(s) {
    return (s.agents || []).filter((a) => !a.stopped && a.state === 'blocked');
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
      { id: 'act:sync', name: 'Sync Workspace', desc: 'Refresh sessions, gates, agents, diffs & proofs', run: () => syncAllData() },
      { id: 'act:gates', name: 'Open Gates Tab', desc: 'Approve or reject pending Decision Gates', run: () => selectTab('gates') },
      { id: 'act:agents', name: 'Open Agents Tab', desc: 'Inspect live multi-harness agent sessions', run: () => selectTab('agents') },
      { id: 'act:diffs', name: 'Open Diffs Tab', desc: 'Inspect live workspace unified diff', run: () => selectTab('diffs') },
      { id: 'act:proofs', name: 'Open Proofs Tab', desc: 'Audit arah-pce-v1 bundles & monotonic guards', run: () => selectTab('proofs') },
      { id: 'act:byos', name: 'Open BYOS Subscriptions', desc: 'Antigravity, Codex, Kimi, Claude CLI status', run: () => selectTab('byos') },
      { id: 'act:expand', name: s.outputsExpanded ? 'Collapse Tool Outputs' : 'Expand Tool Outputs', desc: 'Toggle all tool and verifier outputs (Ctrl+O)', run: () => toggleOutputsExpanded() },
      { id: 'act:theme', name: 'Toggle Theme', desc: 'Switch between OKLCH Dark and Light', run: () => toggleTheme() },
      ...(s.sessions || []).map((sess) => ({
        id: 'sess:' + sess.session_id,
        name: 'session ' + (sess.title || sess.session_id),
        desc: `Switch thread (${String(sess.session_id).slice(0, 12)})`,
        run: () => switchToSession(sess.session_id),
      })),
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

  function clearNode(node) {
    while (node.firstChild) node.removeChild(node.firstChild);
  }
  function mk(tag, cls, text) {
    const n = document.createElement(tag);
    if (cls) n.className = cls;
    if (text !== undefined) n.textContent = text;
    return n;
  }

  function countLines(text) {
    const raw = String(text || '');
    if (!raw) return 0;
    const trimmed = raw.endsWith('\n') ? raw.slice(0, -1) : raw;
    return trimmed ? trimmed.split('\n').length : 0;
  }

  function formatLineCount(n) {
    return n === 1 ? '1 line' : `${n} lines`;
  }

  function formatMsgTime(tsMs) {
    const n = Number(tsMs);
    if (!Number.isFinite(n) || n <= 0) return '';
    const d = new Date(n);
    if (Number.isNaN(d.getTime())) return '';
    const hh = String(d.getHours()).padStart(2, '0');
    const mm = String(d.getMinutes()).padStart(2, '0');
    const ss = String(d.getSeconds()).padStart(2, '0');
    return `${hh}:${mm}:${ss}`;
  }

  function levenshtein(a, b) {
    const m = a.length;
    const n = b.length;
    if (!m) return n;
    if (!n) return m;
    let prev = new Array(n + 1);
    let curr = new Array(n + 1);
    for (let j = 0; j <= n; j++) prev[j] = j;
    for (let i = 1; i <= m; i++) {
      curr[0] = i;
      const ca = a.charCodeAt(i - 1);
      for (let j = 1; j <= n; j++) {
        const cost = ca === b.charCodeAt(j - 1) ? 0 : 1;
        curr[j] = Math.min(prev[j] + 1, curr[j - 1] + 1, prev[j - 1] + cost);
      }
      const tmp = prev;
      prev = curr;
      curr = tmp;
    }
    return prev[n];
  }

  function suggestSlashCommand(token) {
    const q = String(token || '').toLowerCase();
    if (q.length >= 2) {
      const prefix = SLASH_COMMANDS.find(([cmd]) => cmd.startsWith(q));
      if (prefix) return prefix[0];
    }
    let bestCmd = '';
    let bestDist = Infinity;
    for (const [cmd] of SLASH_COMMANDS) {
      const d = levenshtein(q, cmd);
      if (d < bestDist) {
        bestDist = d;
        bestCmd = cmd;
      }
    }
    const maxAllowed = Math.max(2, Math.floor(bestCmd.length / 2));
    return bestDist <= maxAllowed ? bestCmd : '';
  }

  function normalizeUserContent(raw) {
    const s = String(raw || '').replace(/\r\n?/g, '\n').trim();
    return s.startsWith('[STEERING] ') ? s.slice('[STEERING] '.length).trim() : s;
  }

  function isCompactionEntry(entry) {
    if (!entry || typeof entry !== 'object') return false;
    const kind = String(entry.kind || '');
    if (kind === 'compaction_summary' || kind === 'compaction') return true;
    return String(entry.content || '').startsWith('[NON-DESTRUCTIVE COMPACTION SUMMARY');
  }

  function isOptimisticMatched(entries, opt, consumedIds) {
    if (!opt || !Array.isArray(entries) || !entries.length) return false;
    let start = 0;
    if (opt.afterEntryId) {
      const idx = entries.findIndex((e) => String(e.id || '') === String(opt.afterEntryId));
      start = idx >= 0 ? idx + 1 : Math.max(0, entries.length - 10);
    }
    const target = normalizeUserContent(opt.content);
    const hasMention = /[@$#]/.test(target);
    for (let i = start; i < entries.length; i++) {
      const e = entries[i];
      if ((e.role || 'assistant') !== 'user' || isCompactionEntry(e) || isInternalEntry(e)) continue;
      const eid = (e.id !== undefined && e.id !== null && String(e.id)) ? String(e.id) : ('idx_' + i);
      if (consumedIds && consumedIds.has(eid)) continue;
      const norm = normalizeUserContent(e.content);
      if (
        norm === target ||
        norm.startsWith(target + '\n') ||
        (hasMention && norm.startsWith(target))
      ) {
        if (consumedIds) consumedIds.add(eid);
        return true;
      }
    }
    return false;
  }

  function formatToolOutputForDisplay(toolName, raw, depth = 0) {
    const rawStr = String(raw || '');
    const trimmed = rawStr.trim();
    if (!trimmed) return { text: '', ok: null };
    if (!trimmed.startsWith('{')) return { text: rawStr, ok: null };
    let obj;
    try {
      obj = JSON.parse(trimmed);
    } catch (_) {
      return { text: rawStr, ok: null };
    }
    if (!obj || typeof obj !== 'object' || Array.isArray(obj)) {
      return { text: rawStr, ok: null };
    }

    const hasError = typeof obj.error === 'string'
      ? obj.error.trim().length > 0
      : (obj.error !== undefined && obj.error !== null && obj.error !== false);
    const hasBlocked = typeof obj.blocked_by === 'string' && obj.blocked_by.trim().length > 0;
    let parsedOk = null;
    if (obj.ok === false || hasError || hasBlocked) parsedOk = false;
    else if (obj.ok === true) parsedOk = true;

    if (parsedOk === false) {
      const lines = [];
      if (hasBlocked) lines.push(`[blocked by ${obj.blocked_by.trim()}]`);
      if (hasError) {
        lines.push(typeof obj.error === 'string' ? obj.error : JSON.stringify(obj.error, null, 2));
      }
      if (obj.output !== undefined && obj.output !== null) {
        if (typeof obj.output === 'string') {
          if (obj.output.trim()) lines.push(obj.output.replace(/\n$/, ''));
        } else if (depth < 2) {
          const nested = formatToolOutputForDisplay(toolName, JSON.stringify(obj.output), depth + 1).text;
          if (nested) lines.push(nested);
        } else {
          lines.push(JSON.stringify(obj.output, null, 2));
        }
      }
      if (typeof obj.stdout === 'string' && obj.stdout) lines.push(obj.stdout.replace(/\n$/, ''));
      if (typeof obj.stderr === 'string' && obj.stderr) lines.push('stderr:\n' + obj.stderr.replace(/\n$/, ''));
      if (typeof obj.traceback === 'string' && obj.traceback.trim()) {
        lines.push('traceback:\n' + obj.traceback.replace(/\n$/, ''));
      }
      if (obj.timed_out === true) lines.push('timed_out: true');
      if (typeof obj.exit_code === 'number') lines.push(`exit_code: ${obj.exit_code}`);
      if (lines.length) return { text: lines.join('\n'), ok: false };
      return { text: JSON.stringify(obj, null, 2), ok: false };
    }

    if ('stdout' in obj || 'stderr' in obj || 'exit_code' in obj || 'traceback' in obj || 'timed_out' in obj) {
      const parts = [];
      if (typeof obj.exit_code === 'number') parts.push(`exit_code: ${obj.exit_code}`);
      if (obj.timed_out === true) parts.push('timed_out: true');
      if (typeof obj.stdout === 'string' && obj.stdout) parts.push(obj.stdout.replace(/\n$/, ''));
      if (typeof obj.stderr === 'string' && obj.stderr) parts.push('stderr:\n' + obj.stderr.replace(/\n$/, ''));
      if (typeof obj.traceback === 'string' && obj.traceback.trim()) {
        parts.push('traceback:\n' + obj.traceback.replace(/\n$/, ''));
      }
      const resVal = obj.result !== undefined && obj.result !== null
        ? obj.result
        : (obj.value !== undefined && obj.value !== null ? obj.value : undefined);
      if (resVal !== undefined) {
        const resStr = typeof resVal === 'string' ? resVal : JSON.stringify(resVal, null, 2);
        if (resStr) parts.push(`result: ${resStr}`);
      }
      if (typeof obj.full_output_path === 'string' && obj.full_output_path) {
        parts.push(`full_output_path: ${obj.full_output_path}`);
      }
      if (parts.length) return { text: parts.join('\n'), ok: parsedOk };
    }

    if (typeof obj.tagged === 'string') {
      const hdr = (typeof obj.path === 'string' && obj.path) ? `# ${obj.path}\n` : '';
      return { text: hdr + obj.tagged, ok: parsedOk };
    }

    if (typeof obj.content === 'string') {
      const hdr = (typeof obj.uri === 'string' && obj.uri)
        ? `# ${obj.uri}\n`
        : ((typeof obj.path === 'string' && obj.path) ? `# ${obj.path}\n` : '');
      return { text: hdr + obj.content, ok: parsedOk };
    }

    if (Array.isArray(obj.matches)) {
      const hdrParts = [];
      if (typeof obj.pattern === 'string' && obj.pattern) hdrParts.push(`pattern: ${obj.pattern}`);
      hdrParts.push(`${obj.matches.length} match${obj.matches.length === 1 ? '' : 'es'}${obj.truncated ? ' (truncated)' : ''}`);
      const mLines = obj.matches.map((m) => {
        if (typeof m === 'string') return m;
        if (m && typeof m === 'object') {
          const loc = m.path
            ? `${m.path}${m.anchor ? ':' + m.anchor : (m.line !== undefined ? ':' + m.line : '')}`
            : '';
          const txt = m.text !== undefined ? String(m.text) : JSON.stringify(m);
          return loc ? `${loc} ${txt}` : txt;
        }
        return String(m);
      });
      return { text: [hdrParts.join(' · '), ...mLines].join('\n'), ok: parsedOk };
    }

    if (typeof obj.diff === 'string' && obj.diff.trim()) {
      const hdr = (typeof obj.path === 'string' && obj.path) ? `# ${obj.path}\n` : '';
      return { text: hdr + obj.diff.replace(/\n$/, ''), ok: parsedOk };
    }

    return { text: JSON.stringify(obj, null, 2), ok: parsedOk };
  }

  function isInternalEntry(entry) {
    return Boolean(entry && typeof entry === 'object' && entry.meta && entry.meta.internal === true);
  }

  function isAutoRefineEntry(entry) {
    if (!entry || typeof entry !== 'object') return false;
    if (isInternalEntry(entry)) return false;
    return entry.role === 'auto_refine' ||
      entry.kind === 'auto_refine' ||
      Boolean(entry.meta && entry.meta.auto_refine);
  }

  function normalizeAutoRefinePayload(p, fallbackId) {
    const src = (p && typeof p === 'object') ? p : {};
    const iteration = typeof src.iteration === 'number' ? src.iteration
      : (typeof src.pass === 'number' ? src.pass
      : (typeof src.round === 'number' ? src.round
      : (typeof src.attempt === 'number' ? src.attempt : null)));
    const maxIterations = typeof src.max_iterations === 'number' ? src.max_iterations
      : (typeof src.max_passes === 'number' ? src.max_passes
      : (typeof src.max_rounds === 'number' ? src.max_rounds : null));
    const verifier = String(src.verifier || src.command || src.name || '').trim();
    const rawStatus = String(src.status || src.phase || src.outcome || '').trim();
    const ok = typeof src.ok === 'boolean' ? src.ok
      : (typeof src.passed === 'boolean' ? src.passed : null);
    const status = rawStatus || (ok === true ? 'passed' : (ok === false ? 'failed' : 'running'));
    const summary = String(src.summary || src.message || src.reason || '').trim();
    const verifierOutput = String(
      src.output_full || src.verifier_output || src.output || src.output_preview || ''
    );
    const diff = String(src.diff || src.patch || '');
    const outputLines = typeof src.output_lines === 'number' ? src.output_lines : null;
    const elapsedMs = typeof src.elapsed_ms === 'number' ? src.elapsed_ms : null;
    const key = String(
      src.refine_id || src.call_id || src.id || (iteration !== null ? 'iter_' + iteration : fallbackId)
    );
    const ts = typeof src.timestamp_ms === 'number' ? src.timestamp_ms : Date.now();
    return {
      key,
      iteration,
      max_iterations: maxIterations,
      verifier,
      status,
      ok,
      summary,
      verifier_output: verifierOutput,
      diff,
      output_lines: outputLines,
      elapsed_ms: elapsedMs,
      ts,
    };
  }

  function formatAutoRefineSummary(r) {
    const iterLabel = r.iteration !== null
      ? '#' + r.iteration + (r.max_iterations ? '/' + r.max_iterations : '')
      : '';
    const detailCombined = [r.verifier_output, r.diff].filter(Boolean).join('\n');
    const lines = (typeof r.output_lines === 'number' && r.output_lines > 0)
      ? r.output_lines
      : countLines(detailCombined || r.summary);
    const parts = ['◆ Auto-refine' + (iterLabel ? ' ' + iterLabel : '')];
    if (r.verifier) parts.push(r.verifier);
    if (r.status) parts.push(r.status);
    if (lines > 0) parts.push(formatLineCount(lines));
    parts.push('Ctrl+O');
    const stLower = String(r.status || '').toLowerCase();
    const isActive = stLower === 'running' || stLower === 'verifying' || stLower === 'checking' || stLower === 'retrying';
    const isErr = !isActive && (r.ok === false || stLower === 'failed' || stLower === 'error' || stLower === 'rejected' || stLower === 'stopped');
    const isOk = !isActive && !isErr && (r.ok === true || stLower === 'passed' || stLower === 'fixed' || stLower === 'converged' || stLower === 'distilled' || stLower === 'ok');
    const cls = 't-label ' + (isErr ? 't-err' : (isOk ? 't-ok' : 't-refine'));
    const rightText = r.elapsed_ms !== null
      ? `${r.elapsed_ms}ms`
      : (isActive ? stLower : formatMsgTime(r.ts));
    return { leftText: parts.join(' · '), cls, rightText };
  }

  function renderDiffLinesIntoPre(pre, diffText) {
    clearNode(pre);
    const lines = String(diffText || '').split('\n');
    for (const line of lines) {
      const cls = line.startsWith('+') && !line.startsWith('+++') ? 'diff-line add'
        : line.startsWith('-') && !line.startsWith('---') ? 'diff-line del'
        : line.startsWith('@@') ? 'diff-line hunk' : 'diff-line';
      pre.appendChild(mk('span', cls, line));
    }
  }

  function populateAutoRefineDetails(nodes, r) {
    const info = formatAutoRefineSummary(r);
    nodes.left.className = info.cls;
    nodes.left.textContent = info.leftText;
    nodes.right.textContent = info.rightText;
    nodes.summaryEl.hidden = !r.summary;
    nodes.summaryEl.textContent = r.summary || '';
    nodes.outPre.hidden = !r.verifier_output;
    nodes.outPre.textContent = r.verifier_output || '';
    nodes.diffPre.hidden = !r.diff;
    if (r.diff) {
      renderDiffLinesIntoPre(nodes.diffPre, r.diff);
    } else {
      clearNode(nodes.diffPre);
    }
  }

  function createAutoRefineDetailsNodes(expanded) {
    const det = mk('details', 'tool-details auto-refine-details');
    det.open = Boolean(expanded);
    const sum = document.createElement('summary');
    const left = mk('span', 't-label t-refine', '');
    const right = mk('span', 'mono t-meta', '');
    sum.appendChild(left);
    sum.appendChild(right);
    const summaryEl = mk('div', 'meta-text', '');
    summaryEl.style.marginTop = '5px';
    summaryEl.hidden = true;
    const outPre = mk('pre', 'code-pre', '');
    outPre.hidden = true;
    const diffPre = mk('pre', 'code-pre', '');
    diffPre.hidden = true;
    det.appendChild(sum);
    det.appendChild(summaryEl);
    det.appendChild(outPre);
    det.appendChild(diffPre);
    return { det, left, right, summaryEl, outPre, diffPre };
  }

  function buildAutoRefineCardEl(r, expanded) {
    const nodes = createAutoRefineDetailsNodes(expanded);
    populateAutoRefineDetails(nodes, r);
    const wrap = mk('div', 'msg tool');
    wrap.appendChild(nodes.det);
    return wrap;
  }

  // =========================================================================
  // 2b. Zero-innerHTML Safe Markdown & Per-File Diff Renderers
  // =========================================================================
  function appendInlineMarkdown(parent, text) {
    const re = /(`[^`]+`|\*\*[^*]+\*\*|\*[^*]+\*|\[([^\]]+)\]\((https?:\/\/[^\s)]+)\))/g;
    let last = 0;
    let m;
    while ((m = re.exec(text)) !== null) {
      if (m.index > last) parent.appendChild(document.createTextNode(text.slice(last, m.index)));
      const tok = m[0];
      if (tok.startsWith('`')) {
        parent.appendChild(mk('code', '', tok.slice(1, -1)));
      } else if (tok.startsWith('**')) {
        parent.appendChild(mk('strong', '', tok.slice(2, -2)));
      } else if (tok.startsWith('*')) {
        parent.appendChild(mk('em', '', tok.slice(1, -1)));
      } else if (tok.startsWith('[')) {
        const a = mk('a', '', m[2]);
        a.href = m[3];
        a.target = '_blank';
        a.rel = 'noopener noreferrer';
        parent.appendChild(a);
      }
      last = re.lastIndex;
    }
    if (last < text.length) parent.appendChild(document.createTextNode(text.slice(last)));
  }

  function renderMarkdownDom(raw) {
    const frag = document.createDocumentFragment();
    const lines = String(raw || '').replace(/\r\n?/g, '\n').split('\n');
    let i = 0;
    while (i < lines.length) {
      const line = lines[i];
      const trimmed = line.trim();
      if (!trimmed) { i++; continue; }

      // Fenced code block with Copy button
      if (trimmed.startsWith('```')) {
        const lang = trimmed.slice(3).trim() || 'code';
        const codeLines = [];
        i++;
        while (i < lines.length && !lines[i].trim().startsWith('```')) {
          codeLines.push(lines[i]);
          i++;
        }
        if (i < lines.length) i++;
        const codeText = codeLines.join('\n');
        const wrap = mk('div', 'md-code-wrap');
        const head = mk('div', 'md-code-head');
        head.appendChild(mk('span', '', lang));
        const copyBtn = mk('button', 'btn sm', 'Copy');
        copyBtn.type = 'button';
        copyBtn.addEventListener('click', () => {
          if (navigator.clipboard && navigator.clipboard.writeText) {
            navigator.clipboard.writeText(codeText).then(() => {
              copyBtn.textContent = 'Copied';
              setTimeout(() => { copyBtn.textContent = 'Copy'; }, 1400);
            }).catch(() => {});
          }
        });
        head.appendChild(copyBtn);
        wrap.appendChild(head);
        wrap.appendChild(mk('pre', 'md-pre', codeText));
        frag.appendChild(wrap);
        continue;
      }

      // Headings
      const hm = trimmed.match(/^(#{1,3})\s+(.+)$/);
      if (hm) {
        const h = mk('h' + Math.min(hm[1].length, 3), '');
        appendInlineMarkdown(h, hm[2]);
        frag.appendChild(h);
        i++;
        continue;
      }

      // Blockquote
      if (trimmed.startsWith('> ')) {
        const q = mk('blockquote', 'md-quote');
        const qLines = [];
        while (i < lines.length && lines[i].trim().startsWith('> ')) {
          qLines.push(lines[i].trim().slice(2));
          i++;
        }
        appendInlineMarkdown(q, qLines.join(' '));
        frag.appendChild(q);
        continue;
      }

      // GFM Pipe table
      if (trimmed.includes('|') && i + 1 < lines.length && /^\s*\|?[\s:-]+\|[\s|:-]*$/.test(lines[i + 1])) {
        const parseCells = (r) => r.trim().replace(/^\|/, '').replace(/\|$/, '').split('|').map((c) => c.trim());
        const tbl = mk('table', 'md-table');
        const thead = document.createElement('thead');
        const htr = document.createElement('tr');
        for (const c of parseCells(lines[i])) {
          const th = document.createElement('th');
          appendInlineMarkdown(th, c);
          htr.appendChild(th);
        }
        thead.appendChild(htr);
        tbl.appendChild(thead);
        i += 2;
        const tbody = document.createElement('tbody');
        while (i < lines.length && lines[i].trim().includes('|')) {
          const tr = document.createElement('tr');
          for (const c of parseCells(lines[i])) {
            const td = document.createElement('td');
            appendInlineMarkdown(td, c);
            tr.appendChild(td);
          }
          tbody.appendChild(tr);
          i++;
        }
        tbl.appendChild(tbody);
        frag.appendChild(tbl);
        continue;
      }

      // Bullet / numbered lists
      if (/^[-*+]\s+/.test(trimmed)) {
        const ul = document.createElement('ul');
        while (i < lines.length && /^[-*+]\s+/.test(lines[i].trim())) {
          const li = document.createElement('li');
          appendInlineMarkdown(li, lines[i].trim().replace(/^[-*+]\s+/, ''));
          ul.appendChild(li);
          i++;
        }
        frag.appendChild(ul);
        continue;
      }
      if (/^\d+\.\s+/.test(trimmed)) {
        const ol = document.createElement('ol');
        while (i < lines.length && /^\d+\.\s+/.test(lines[i].trim())) {
          const li = document.createElement('li');
          appendInlineMarkdown(li, lines[i].trim().replace(/^\d+\.\s+/, ''));
          ol.appendChild(li);
          i++;
        }
        frag.appendChild(ol);
        continue;
      }

      // Paragraph (stops cleanly before adjacent headings, fences, lists, quotes, or GFM tables)
      const pLines = [];
      while (
        i < lines.length &&
        lines[i].trim() &&
        !lines[i].trim().startsWith('```') &&
        !/^(#{1,3})\s+/.test(lines[i].trim()) &&
        !/^[-*+]\s+/.test(lines[i].trim()) &&
        !/^\d+\.\s+/.test(lines[i].trim()) &&
        !lines[i].trim().startsWith('> ') &&
        !(lines[i].trim().includes('|') && i + 1 < lines.length && /^\s*\|?[\s:-]+\|[\s|:-]*$/.test(lines[i + 1]))
      ) {
        pLines.push(lines[i]);
        i++;
      }
      const p = document.createElement('p');
      appendInlineMarkdown(p, pLines.join('\n'));
      frag.appendChild(p);
    }
    return frag;
  }

  function splitDiffByFile(diffText) {
    const raw = String(diffText || '').trim();
    if (!raw) return [];
    const chunks = raw.split(/^diff --git /m).filter((c) => c.trim());
    if (chunks.length === 1 && !raw.startsWith('diff --git ')) {
      const lines = raw.split('\n');
      let adds = 0, dels = 0;
      for (const l of lines) {
        if (l.startsWith('+') && !l.startsWith('+++')) adds++;
        else if (l.startsWith('-') && !l.startsWith('---')) dels++;
      }
      return [{ file: 'workspace.diff', adds, dels, lines }];
    }
    return chunks.map((chunk) => {
      const lines = ('diff --git ' + chunk).split('\n');
      const m = lines[0].match(/diff --git a\/(.+?) b\/(.+)/);
      const file = m ? m[2] : lines[0];
      let adds = 0, dels = 0;
      for (const l of lines) {
        if (l.startsWith('+') && !l.startsWith('+++')) adds++;
        else if (l.startsWith('-') && !l.startsWith('---')) dels++;
      }
      return { file, adds, dels, lines };
    });
  }

  // =========================================================================
  // 3. Slice-Guarded Structural Render Projection (Zero Focus Clobber!)
  // =========================================================================
  function changed(s, prev, keys) {
    if (!prev) return true;
    for (const k of keys) if (s[k] !== prev[k]) return true;
    return false;
  }

  function render(s, prev) {
    // 3a. Topbar & Pair bar
    if (changed(s, prev, ['health', 'transport', 'transportError', 'provider'])) {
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
      el('pair-bar').hidden = s.transport === 'connected';
      const pStatus = el('pair-status');
      pStatus.textContent = s.transportError || 'All traffic uses X25519 + HKDF-SHA256 + AES-256-GCM.';
      pStatus.className = 'pair-hint' + (s.transportError ? ' err' : '');
    }

    // 3b. Layout & Mobile nav
    if (changed(s, prev, ['inspectorOpen', 'mobileView'])) {
      const wsEl = el('workspace');
      wsEl.classList.toggle('inspector-hidden', !s.inspectorOpen);
      wsEl.setAttribute('data-mobile-view', s.mobileView);
      el('inspector-toggle-btn').setAttribute('aria-pressed', String(s.inspectorOpen));
      document.querySelectorAll('.mnav-btn').forEach((b) => {
        b.classList.toggle('active', b.dataset.mobile === s.mobileView);
      });
    }

    // 3c. Left rail stats & session list (NEVER touches #session-filter input focus!)
    const pendingGates = derivePendingGates(s);
    const attentionAgents = deriveAttentionAgents(s);
    const blockedAgents = deriveBlockedAgents(s);
    if (changed(s, prev, ['health', 'gates', 'agents', 'guards', 'sessions', 'activeSessionId', 'sessionFilter', 'transport'])) {
      el('new-session-btn').disabled = s.transport !== 'connected';
      el('stat-peers').textContent = String((s.health && s.health.connected_peers) ?? 0);
      const activeAgentsCount = (s.agents || []).filter((a) => !a.stopped).length;
      el('stat-agents').textContent = String(activeAgentsCount);
      el('stat-gates').textContent = String(pendingGates.length);
      el('stat-guards').textContent = String(s.guards.length);

      const sList = el('session-list');
      clearNode(sList);
      const filtered = deriveFilteredSessions(s);
      if (!filtered.length) {
        sList.appendChild(mk('div', 'meta-text', s.transport === 'connected' ? 'No matching sessions.' : 'Connect to load sessions.'));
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
    }

    // 3d. Center timeline entries (only rebuilt when entries or active session actually changes!)
    if (changed(s, prev, ['sessions', 'activeSessionId', 'entries', 'optimisticUserMsg', 'optimisticSteers', 'autoRefineCards', 'transport'])) {
      el('refresh-all-btn').disabled = s.transport !== 'connected';
      const activeSess = s.sessions.find((x) => x.session_id === s.activeSessionId);
      el('active-thread-title').textContent = activeSess
        ? (activeSess.title || activeSess.session_id)
        : (s.transport === 'connected' ? 'Active Workspace Thread' : 'Connect to start or inspect a session');
      el('active-thread-id').textContent = s.activeSessionId || '';

      const entriesEl = el('timeline-entries');
      clearNode(entriesEl);
      const committed = Array.isArray(s.entries) ? s.entries : [];
      const refinesByAnchor = new Map();
      const unanchoredRefines = [];
      for (const rc of (s.autoRefineCards || [])) {
        const aid = rc && rc._afterEntryId ? String(rc._afterEntryId) : '';
        if (aid && committed.some((e) => String(e.id || '') === aid)) {
          if (!refinesByAnchor.has(aid)) refinesByAnchor.set(aid, []);
          refinesByAnchor.get(aid).push(rc);
        } else {
          unanchoredRefines.push(rc);
        }
      }
      const displayEntries = committed.slice();
      const matchedEntryIds = new Set();
      if (s.optimisticUserMsg && !isOptimisticMatched(committed, s.optimisticUserMsg, matchedEntryIds)) {
        displayEntries.push(s.optimisticUserMsg);
      }
      for (const st of (s.optimisticSteers || [])) {
        if (!isOptimisticMatched(committed, st, matchedEntryIds)) {
          displayEntries.push(st);
        }
      }

      el('empty-state').hidden =
        displayEntries.length > 0 ||
        unanchoredRefines.length > 0 ||
        Boolean(activeStreamText) ||
        Boolean(activeThinkingText) ||
        activeTools.length > 0 ||
        activeRefines.length > 0;

      const expanded = Boolean(s.outputsExpanded);
      let userMsgNum = 0;

      for (const entry of displayEntries) {
        if (isInternalEntry(entry)) continue;
        const role = entry.role || 'assistant';
        if (isAutoRefineEntry(entry)) {
          const meta = (entry.meta && typeof entry.meta === 'object') ? entry.meta : {};
          const norm = normalizeAutoRefinePayload(
            {
              ...meta,
              id: entry.id,
              timestamp_ms: entry.timestamp_ms || meta.timestamp_ms,
              output_full: meta.output_full || meta.verifier_output || entry.content || '',
            },
            String(entry.id || 'entry_refine'),
          );
          entriesEl.appendChild(buildAutoRefineCardEl(norm, expanded));
        } else if (isCompactionEntry(entry)) {
          const card = mk('div', 'msg compaction');
          const det = document.createElement('details');
          const sum = document.createElement('summary');
          const contentText = String(entry.content || '');
          const lineCount = countLines(contentText);
          const leftLabel = lineCount > 0
            ? `◆ Context compacted · ${formatLineCount(lineCount)}`
            : '◆ Context compacted';
          sum.appendChild(mk('span', '', leftLabel));
          const meta = (entry.meta && typeof entry.meta === 'object') ? entry.meta : {};
          const tsLabel = formatMsgTime(entry.timestamp_ms || meta.timestamp_ms || entry.ts);
          const rightLabel = tsLabel || (entry.id ? String(entry.id).slice(0, 10) : '');
          if (rightLabel) sum.appendChild(mk('span', 'mono', rightLabel));
          det.appendChild(sum);
          if (contentText) det.appendChild(mk('pre', 'code-pre', contentText));
          card.appendChild(det);
          entriesEl.appendChild(card);
        } else if (role === 'tool') {
          const det = mk('details', 'tool-details');
          det.open = expanded;
          const sum = document.createElement('summary');
          const meta = (entry.meta && typeof entry.meta === 'object') ? entry.meta : {};
          const tname = meta.tool_name || meta.name || 'tool';
          const rawOut = (typeof meta.output_full === 'string' && meta.output_full)
            ? meta.output_full
            : String(entry.content || '');
          const formatted = formatToolOutputForDisplay(tname, rawOut);
          const displayOut = formatted.text;
          const ok = meta.ok !== false && formatted.ok !== false;
          const lineCount = countLines(displayOut);
          const icon = ok ? '✓ ' : '✗ ';
          const summaryLabel = `${icon}${tname} · ${formatLineCount(lineCount)} · Ctrl+O`;
          sum.appendChild(mk('span', 't-label ' + (ok ? 't-ok' : 't-err'), summaryLabel));
          const rightLabel = typeof meta.elapsed_ms === 'number'
            ? `${meta.elapsed_ms}ms`
            : (entry.id ? String(entry.id).slice(0, 10) : '');
          if (rightLabel) sum.appendChild(mk('span', 'mono t-meta', rightLabel));
          det.appendChild(sum);
          det.appendChild(mk('pre', 'code-pre', displayOut));
          const wrap = mk('div', 'msg tool');
          wrap.appendChild(det);
          entriesEl.appendChild(wrap);
        } else if (role === 'user') {
          userMsgNum += 1;
          const card = mk('article', 'msg user');
          const head = mk('div', 'msg-head');
          const headLeft = mk('div', 'msg-head-left');
          headLeft.appendChild(mk('span', 'msg-badge you', `#${userMsgNum} · You`));

          const rawContent = String(entry.content || '');
          const meta = (entry.meta && typeof entry.meta === 'object') ? entry.meta : {};
          const isSteered = entry.badge === 'Steered' || Boolean(meta.steered) || rawContent.startsWith('[STEERING] ');
          const isQueued = !isSteered && (entry.badge === 'Queued' || Boolean(meta.queued));
          if (isSteered) headLeft.appendChild(mk('span', 'msg-badge steered', 'Steered'));
          else if (isQueued) headLeft.appendChild(mk('span', 'msg-badge queued', 'Queued'));
          head.appendChild(headLeft);

          const headRight = mk('div', 'msg-head-right');
          const tsLabel = formatMsgTime(entry.timestamp_ms || meta.timestamp_ms || entry.ts);
          if (tsLabel) headRight.appendChild(mk('span', 'msg-ts', tsLabel));
          if (entry._optimistic) {
            headRight.appendChild(mk('span', 'msg-badge pending', 'sending'));
          } else if (entry.id) {
            headRight.appendChild(mk('span', 'mono', String(entry.id).slice(0, 10)));
          }
          head.appendChild(headRight);
          card.appendChild(head);

          const body = mk('div', 'msg-body');
          body.textContent = rawContent.startsWith('[STEERING] ')
            ? rawContent.slice('[STEERING] '.length)
            : rawContent;
          card.appendChild(body);
          entriesEl.appendChild(card);
        } else {
          const card = mk('article', 'msg ' + role);
          const head = mk('div', 'msg-head');
          const headLeft = mk('div', 'msg-head-left');
          headLeft.appendChild(mk('span', '', role));
          head.appendChild(headLeft);
          const headRight = mk('div', 'msg-head-right');
          const meta = (entry.meta && typeof entry.meta === 'object') ? entry.meta : {};
          const tsLabel = formatMsgTime(entry.timestamp_ms || meta.timestamp_ms || entry.ts);
          if (tsLabel) headRight.appendChild(mk('span', 'msg-ts', tsLabel));
          if (entry.id) headRight.appendChild(mk('span', 'mono', String(entry.id).slice(0, 10)));
          head.appendChild(headRight);
          card.appendChild(head);
          const body = mk('div', 'msg-body');
          if (role === 'assistant') {
            body.appendChild(renderMarkdownDom(entry.content || ''));
          } else {
            body.textContent = String(entry.content || '');
          }
          card.appendChild(body);
          entriesEl.appendChild(card);
        }

        if (entry.id && !entry._optimistic && refinesByAnchor.has(String(entry.id))) {
          for (const rc of refinesByAnchor.get(String(entry.id))) {
            entriesEl.appendChild(buildAutoRefineCardEl(rc, expanded));
          }
        }
      }

      for (const rc of unanchoredRefines) {
        entriesEl.appendChild(buildAutoRefineCardEl(rc, expanded));
      }

      scrollTimelineIfPinned();
    }

    // 3d-outputs. Toggle outputsExpanded button & all tool/verifier <details> in-place (zero focus/scroll loss!)
    if (changed(s, prev, ['outputsExpanded'])) {
      const btn = el('toggle-outputs-btn');
      if (btn) {
        btn.textContent = s.outputsExpanded ? 'Collapse outputs (Ctrl+O)' : 'Expand outputs (Ctrl+O)';
        btn.setAttribute('aria-pressed', String(s.outputsExpanded));
        btn.classList.toggle('primary', Boolean(s.outputsExpanded));
      }
      syncAllToolDetailsOpen(Boolean(s.outputsExpanded));
    }

    // 3e. Attached Priority Banner Stack (Notice / Lag + Pending Decision Gates + Blocked Agents)
    if (changed(s, prev, ['gates', 'agents', 'noticeBanner', 'noticeTone', 'transport'])) {
      const connected = s.transport === 'connected';
      const bStack = el('banner-stack');
      clearNode(bStack);
      if (s.noticeBanner) {
        const toneCls = s.noticeTone ? ' ' + s.noticeTone : '';
        const nc = mk('div', 'banner-card' + toneCls);
        nc.appendChild(mk('span', 'meta-text', s.noticeBanner));
        const dis = mk('button', 'btn sm', 'Dismiss');
        dis.type = 'button';
        dis.addEventListener('click', () => store.update({ noticeBanner: '', noticeTone: '' }));
        nc.appendChild(dis);
        bStack.appendChild(nc);
      }
      for (const ag of blockedAgents.slice(0, 3)) {
        const card = mk('div', 'banner-card warn');
        const left = mk('div', '');
        left.appendChild(mk('strong', 'mono', `${ag.name} (${ag.id}): `));
        left.appendChild(document.createTextNode(`Managed agent [${ag.kind || 'harness'}] is blocked awaiting attention.`));
        const acts = mk('div', 'banner-actions');
        const inspBtn = mk('button', 'btn primary sm', 'Inspect');
        inspBtn.type = 'button';
        inspBtn.disabled = !connected;
        inspBtn.addEventListener('click', () => {
          selectTab('agents');
          inspectAgentOutput(ag.id);
        });
        const stopBtn = mk('button', 'btn danger sm', 'Stop');
        stopBtn.type = 'button';
        stopBtn.disabled = !connected;
        stopBtn.addEventListener('click', () => stopManagedAgent(ag.id));
        acts.appendChild(inspBtn);
        acts.appendChild(stopBtn);
        card.appendChild(left);
        card.appendChild(acts);
        bStack.appendChild(card);
      }
      for (const g of pendingGates.slice(0, 3)) {
        const card = mk('div', 'banner-card warn');
        const left = mk('div', '');
        left.appendChild(mk('strong', 'mono', g.gate_id + ': '));
        left.appendChild(document.createTextNode(g.prompt || 'Approval requested'));
        const acts = mk('div', 'banner-actions');
        const okBtn = mk('button', 'btn ok sm', 'Approve');
        okBtn.type = 'button';
        okBtn.disabled = !connected;
        okBtn.addEventListener('click', () => decideGate(g.gate_id, 'approve'));
        const noBtn = mk('button', 'btn danger sm', 'Reject');
        noBtn.type = 'button';
        noBtn.disabled = !connected;
        noBtn.addEventListener('click', () => decideGate(g.gate_id, 'reject'));
        acts.appendChild(okBtn);
        acts.appendChild(noBtn);
        card.appendChild(left);
        card.appendChild(acts);
        bStack.appendChild(card);
      }
    }

    // 3f. Composer controls (model selector, effort selector, live Steer/Queue vs Send)
    if (changed(s, prev, ['effort', 'models', 'provider', 'transport', 'turnRunning'])) {
      const mSel = el('model-select');
      const activeModel = (s.provider && s.provider.model) || 'default';
      if (changed(s, prev, ['models', 'provider'])) {
        clearNode(mSel);
        const list = (s.models && s.models.length) ? s.models.slice() : [];
        if (activeModel && !list.includes(activeModel)) list.unshift(activeModel);
        if (!list.length) list.push('default');
        for (const m of list) {
          const opt = document.createElement('option');
          opt.value = m;
          opt.textContent = m;
          if (m === activeModel) opt.selected = true;
          mSel.appendChild(opt);
        }
      }
      mSel.disabled = s.transport !== 'connected';
      el('effort-select').value = s.effort || 'off';
      el('effort-select').disabled = s.transport !== 'connected';
      el('send-btn').hidden = s.turnRunning;
      el('send-btn').disabled = s.transport !== 'connected';
      el('steer-btn').hidden = !s.turnRunning;
      el('queue-btn').hidden = !s.turnRunning;
      el('stop-btn').hidden = !s.turnRunning;
      el('composer-status').textContent = s.turnRunning
        ? 'Streaming (Enter steers, / runs cmd)'
        : (s.transport === 'connected' ? 'Encrypted' : 'Connect first');
    }

    // 3g. Slash / @file autocomplete popover
    if (changed(s, prev, ['slashOpen', 'slashIdx', 'slashItems'])) {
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
            applyCompletionSelection(cmd);
          });
          pop.appendChild(row);
          if (i === s.slashIdx && row.scrollIntoView) {
            row.scrollIntoView({ block: 'nearest' });
          }
        });
      }
    }

    // 3h. Inspector tabs & body (slice-guarded so typing NEVER clobbers RPC inputs!)
    if (changed(s, prev, ['gates', 'agents', 'activeTab'])) {
      const gBadge = el('gates-badge');
      gBadge.hidden = pendingGates.length === 0;
      gBadge.textContent = String(pendingGates.length);
      const aBadge = el('agents-badge');
      if (aBadge) {
        aBadge.hidden = attentionAgents.length === 0;
        aBadge.textContent = String(attentionAgents.length);
      }
      document.querySelectorAll('.tab').forEach((t) => {
        const act = t.dataset.tab === s.activeTab;
        t.classList.toggle('active', act);
        t.setAttribute('aria-selected', String(act));
        t.setAttribute('tabindex', act ? '0' : '-1');
      });
    }
    const inspectorSliceKeys = {
      gates: ['activeTab', 'transport', 'gates'],
      agents: ['activeTab', 'transport', 'agents', 'agentInspect'],
      diffs: ['activeTab', 'transport', 'diffText'],
      proofs: ['activeTab', 'transport', 'guards', 'proofBundles', 'proofVerifyResult'],
      byos: ['activeTab', 'transport', 'byosClis'],
      rpc: ['activeTab', 'transport', 'rpcMethod', 'rpcOutput'],
    };
    if (changed(s, prev, inspectorSliceKeys[s.activeTab] || ['activeTab'])) {
      renderInspectorTab(s, prev);
    }

    // 3i. Command palette
    if (changed(s, prev, ['paletteOpen', 'paletteQuery', 'paletteIdx'])) {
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
            if (i === clampedIdx && row.scrollIntoView) {
              row.scrollIntoView({ block: 'nearest' });
            }
          });
          el('palette-input').setAttribute('aria-activedescendant', 'pal-opt-' + clampedIdx);
        }
      }
    }
  }

  function renderInspectorTab(s, prev) {
    const body = el('inspector-body');
    const connected = s.transport === 'connected';

    // RPC tab uses persistent DOM inputs so typing NEVER loses focus!
    if (s.activeTab === 'rpc') {
      if (!prev || prev.activeTab !== 'rpc' || !rpcTabNodes) {
        clearNode(body);
        const sec = mk('section', 'insp-section');
        sec.appendChild(mk('div', 'section-head', 'Live E2EE v2 RPC Runner'));
        const sel = mk('select', 'select sm');
        sel.style.width = '100%';
        sel.style.marginBottom = '6px';
        for (const [m] of RPCS) {
          const opt = document.createElement('option');
          opt.value = m;
          opt.textContent = m;
          sel.appendChild(opt);
        }
        const pInp = mk('input', 'input sm mono');
        pInp.style.width = '100%';
        pInp.style.marginBottom = '8px';
        pInp.setAttribute('aria-label', 'RPC JSON params');
        sel.addEventListener('change', () => {
          const found = RPCS.find((r) => r[0] === sel.value);
          const nextParams = found ? found[1] : '{}';
          pInp.value = nextParams;
          store.update({ rpcMethod: sel.value, rpcParams: nextParams });
        });
        pInp.addEventListener('input', () => {
          store.update({ rpcParams: pInp.value });
        });
        const runBtn = mk('button', 'btn primary sm', 'Execute over E2EE');
        runBtn.type = 'button';
        runBtn.addEventListener('click', () => runInspectorRpc(sel.value, pInp.value));
        const pre = mk('pre', 'code-pre', '');
        pre.hidden = true;
        sec.appendChild(sel);
        sec.appendChild(pInp);
        sec.appendChild(runBtn);
        sec.appendChild(pre);
        body.appendChild(sec);
        rpcTabNodes = { sel, pInp, runBtn, pre };
      }
      rpcTabNodes.sel.value = s.rpcMethod;
      if (document.activeElement !== rpcTabNodes.pInp && rpcTabNodes.pInp.value !== s.rpcParams) {
        rpcTabNodes.pInp.value = s.rpcParams;
      }
      rpcTabNodes.runBtn.disabled = !connected;
      rpcTabNodes.pre.hidden = !s.rpcOutput;
      rpcTabNodes.pre.textContent = s.rpcOutput || '';
      return;
    }

    rpcTabNodes = null;
    clearNode(body);

    if (s.activeTab === 'gates') {
      const sec = mk('section', 'insp-section');
      const t = mk('div', 'section-head');
      t.appendChild(mk('span', '', 'SQLite WAL Decision Gates'));
      const refBtn = mk('button', 'btn sm', 'Refresh');
      refBtn.type = 'button';
      refBtn.disabled = !connected;
      refBtn.addEventListener('click', () => syncGates());
      t.appendChild(refBtn);
      sec.appendChild(t);
      sec.appendChild(mk('div', 'meta-text', 'First-write-wins atomic approval across desktop, phone, and TUI. Alt+Shift+A approves top pending gate.'));
      body.appendChild(sec);

      const listSec = mk('section', 'insp-section');
      if (!s.gates.length) {
        listSec.appendChild(mk('div', 'meta-text', connected ? 'No decision gates recorded yet.' : 'Connect E2EE to view live gates.'));
      }
      for (const g of s.gates) {
        const row = mk('div', 'insp-row');
        const ct = mk('div', 'section-head');
        ct.appendChild(mk('span', 'mono', g.gate_id));
        const st = g.winner ? `${g.winner} (${g.decided_by || 'peer'})` : 'pending';
        ct.appendChild(mk('span', 'pill ' + (g.winner === 'approve' ? 'ok' : (g.winner ? 'err' : 'warn')), st));
        row.appendChild(ct);
        row.appendChild(mk('div', 'meta-text', g.prompt || ''));
        if (!g.winner) {
          const acts = mk('div', 'banner-actions');
          acts.style.marginTop = '8px';
          const okB = mk('button', 'btn ok sm', 'Approve');
          okB.type = 'button';
          okB.disabled = !connected;
          okB.addEventListener('click', () => decideGate(g.gate_id, 'approve'));
          const noB = mk('button', 'btn danger sm', 'Reject');
          noB.type = 'button';
          noB.disabled = !connected;
          noB.addEventListener('click', () => decideGate(g.gate_id, 'reject'));
          acts.appendChild(okB);
          acts.appendChild(noB);
          row.appendChild(acts);
        }
        listSec.appendChild(row);
      }
      body.appendChild(listSec);
      return;
    }

    if (s.activeTab === 'agents') {
      const sec = mk('section', 'insp-section');
      const head = mk('div', 'section-head');
      head.appendChild(mk('span', '', 'Managed Multi-Harness Agents'));
      const headActs = mk('div', 'banner-actions');
      const reloadBtn = mk('button', 'btn sm', 'Reload');
      reloadBtn.type = 'button';
      reloadBtn.disabled = !connected;
      reloadBtn.title = 'Reload harness detection manifests';
      reloadBtn.addEventListener('click', () => reloadAgentManifests());
      const refBtn = mk('button', 'btn sm', 'Refresh');
      refBtn.type = 'button';
      refBtn.disabled = !connected;
      refBtn.addEventListener('click', () => syncAgents());
      headActs.appendChild(reloadBtn);
      headActs.appendChild(refBtn);
      head.appendChild(headActs);
      sec.appendChild(head);
      sec.appendChild(mk('div', 'meta-text', 'Live lifecycle tracking across arah-agent, Claude, Codex, Antigravity, Kimi, Pi, OpenCode, Gemini, and Cursor.'));
      body.appendChild(sec);

      const listSec = mk('section', 'insp-section');
      if (!s.agents.length) {
        listSec.appendChild(mk('div', 'meta-text', connected ? 'No managed agents running.' : 'Connect E2EE to inspect managed agents.'));
      }
      for (const ag of s.agents) {
        const row = mk('div', 'insp-row');
        const top = mk('div', 'section-head');
        top.appendChild(mk('span', 'mono', `${ag.name} (${ag.id})`));
        const badges = mk('div', 'banner-actions');
        const stateText = ag.stopped ? 'stopped' : (ag.state || 'unknown');
        const pillCls = ag.stopped ? 'pill err'
          : ag.state === 'blocked' ? 'pill warn'
          : (ag.state === 'working' || ag.state === 'done') ? 'pill ok'
          : 'pill';
        badges.appendChild(mk('span', pillCls, stateText));
        if (ag.unseen_done) {
          badges.appendChild(mk('span', 'pill warn', 'unseen done'));
        }
        top.appendChild(badges);
        row.appendChild(top);

        const metaParts = [ag.kind || 'unknown'];
        if (ag.dag_node_id) metaParts.push('dag:' + ag.dag_node_id);
        if (ag.source) metaParts.push(ag.source);
        if (ag.pid) metaParts.push('pid:' + ag.pid);
        row.appendChild(mk('div', 'mono meta-text', metaParts.join(' · ')));

        const acts = mk('div', 'banner-actions');
        acts.style.marginTop = '8px';
        const readBtn = mk('button', 'btn sm', 'Read');
        readBtn.type = 'button';
        readBtn.disabled = !connected;
        readBtn.addEventListener('click', () => inspectAgentOutput(ag.id));
        const explainBtn = mk('button', 'btn sm', 'Explain');
        explainBtn.type = 'button';
        explainBtn.disabled = !connected;
        explainBtn.addEventListener('click', () => explainManagedAgent(ag.id));
        const seenBtn = mk('button', 'btn ok sm', 'Mark Seen');
        seenBtn.type = 'button';
        seenBtn.disabled = !connected || !ag.unseen_done;
        seenBtn.addEventListener('click', () => markAgentSeen(ag.id));
        const stopBtn = mk('button', 'btn danger sm', 'Stop');
        stopBtn.type = 'button';
        stopBtn.disabled = !connected || Boolean(ag.stopped);
        stopBtn.addEventListener('click', () => stopManagedAgent(ag.id));
        acts.appendChild(readBtn);
        acts.appendChild(explainBtn);
        acts.appendChild(seenBtn);
        acts.appendChild(stopBtn);
        row.appendChild(acts);
        listSec.appendChild(row);
      }
      body.appendChild(listSec);

      if (s.agentInspect) {
        const detSec = mk('section', 'insp-section');
        const detHead = mk('div', 'section-head');
        detHead.appendChild(mk('span', 'mono', `${s.agentInspect.mode}: ${s.agentInspect.target}`));
        const clrBtn = mk('button', 'btn sm', 'Clear');
        clrBtn.type = 'button';
        clrBtn.addEventListener('click', () => store.update({ agentInspect: null }));
        detHead.appendChild(clrBtn);
        detSec.appendChild(detHead);
        detSec.appendChild(mk('pre', 'code-pre', s.agentInspect.text || ''));
        body.appendChild(detSec);
      }
      return;
    }

    if (s.activeTab === 'diffs') {
      const sec = mk('section', 'insp-section');
      const ct = mk('div', 'section-head');
      ct.appendChild(mk('span', '', 'Workspace Git Diff'));
      const b = mk('button', 'btn sm', 'Refresh');
      b.type = 'button';
      b.disabled = !connected;
      b.addEventListener('click', () => syncDiff());
      ct.appendChild(b);
      sec.appendChild(ct);

      const files = splitDiffByFile(s.diffText);
      if (!files.length) {
        sec.appendChild(mk('div', 'meta-text', s.transport === 'connected' ? 'Working tree clean.' : 'Connect E2EE to inspect diffs.'));
      } else {
        for (const f of files) {
          const det = mk('details', 'diff-file-details');
          det.open = files.length <= 3;
          const sum = document.createElement('summary');
          sum.appendChild(mk('span', '', f.file));
          const stats = mk('span', 'diff-stats');
          stats.appendChild(mk('span', 'st-add', '+' + f.adds));
          stats.appendChild(mk('span', 'st-del', '-' + f.dels));
          sum.appendChild(stats);
          det.appendChild(sum);

          const pre = mk('pre', 'code-pre');
          const renderLines = (subset) => {
            clearNode(pre);
            for (const line of subset) {
              const cls = line.startsWith('+') && !line.startsWith('+++') ? 'diff-line add'
                : line.startsWith('-') && !line.startsWith('---') ? 'diff-line del'
                : line.startsWith('@@') ? 'diff-line hunk' : 'diff-line';
              pre.appendChild(mk('span', cls, line));
            }
          };
          const LIMIT = 200;
          renderLines(f.lines.slice(0, LIMIT));
          det.appendChild(pre);
          if (f.lines.length > LIMIT) {
            const moreBtn = mk('button', 'btn sm', `Show remaining ${f.lines.length - LIMIT} lines`);
            moreBtn.type = 'button';
            moreBtn.style.marginTop = '6px';
            moreBtn.addEventListener('click', () => {
              renderLines(f.lines);
              moreBtn.remove();
            });
            det.appendChild(moreBtn);
          }
          sec.appendChild(det);
        }
      }
      body.appendChild(sec);
      return;
    }

    if (s.activeTab === 'proofs') {
      const gc = mk('section', 'insp-section');
      gc.appendChild(mk('div', 'section-head', 'Locked Monotonic Guards (' + s.guards.length + ')'));
      if (!s.guards.length) {
        gc.appendChild(mk('div', 'meta-text', 'No profile guards loaded.'));
      } else {
        for (const g of s.guards) gc.appendChild(mk('div', 'mono meta-text', '✓ ' + g));
      }
      body.appendChild(gc);

      const pc = mk('section', 'insp-section');
      const pt = mk('div', 'section-head');
      pt.appendChild(mk('span', '', 'Proof Bundles (arah-pce-v1)'));
      const pb = mk('button', 'btn sm', 'Scan');
      pb.type = 'button';
      pb.disabled = !connected;
      pb.addEventListener('click', () => syncProofs());
      pt.appendChild(pb);
      pc.appendChild(pt);
      if (!s.proofBundles.length) {
        pc.appendChild(mk('div', 'meta-text', 'No sealed proof bundles in .arah-agent/proof_bundles/ yet.'));
      } else {
        for (const bp of s.proofBundles) {
          const row = mk('div', 'section-head');
          row.appendChild(mk('span', 'mono meta-text', bp));
          const vb = mk('button', 'btn sm primary', 'Verify');
          vb.type = 'button';
          vb.disabled = !connected;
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
      const bc = mk('section', 'insp-section');
      const bt = mk('div', 'section-head');
      bt.appendChild(mk('span', '', 'BYOS Subscription Bridges'));
      const bb = mk('button', 'btn sm', 'Probe');
      bb.type = 'button';
      bb.disabled = !connected;
      bb.addEventListener('click', () => syncByos());
      bt.appendChild(bb);
      bc.appendChild(bt);
      bc.appendChild(mk('div', 'meta-text', 'Official ACP & CLI app-server adapters (zero OAuth token spoofing).'));
      body.appendChild(bc);

      const listSec = mk('section', 'insp-section');
      if (!s.byosClis.length) {
        listSec.appendChild(mk('div', 'meta-text', s.transport === 'connected' ? 'No BYOS CLIs probed yet.' : 'Connect E2EE to inspect local subscription CLIs.'));
      }
      for (const cli of s.byosClis) {
        const row = mk('div', 'insp-row');
        const ct = mk('div', 'section-head');
        ct.appendChild(mk('span', '', cli.display_name));
        const badge = cli.installed && cli.credentials_detected ? ['ready', 'ok']
          : cli.installed ? ['login needed', 'warn'] : ['not installed', ''];
        ct.appendChild(mk('span', 'pill ' + badge[1], badge[0]));
        row.appendChild(ct);
        row.appendChild(mk('div', 'mono meta-text', cli.protocol + ' · ' + cli.login_command));
        row.appendChild(mk('div', 'meta-text', cli.compliance_note));
        listSec.appendChild(row);
      }
      body.appendChild(listSec);
    }
  }

  // Persistent streaming leaf (updates text/thinking/tool/auto-refine cards in-place without collapsing <details>!)
  function ensureStreamLeaf() {
    if (streamLeafNodes) return streamLeafNodes;
    const leaf = el('stream-leaf');
    clearNode(leaf);
    const head = mk('div', 'msg-head', 'assistant (streaming)');
    const thinkDet = mk('details', 'tool-details');
    thinkDet.open = Boolean(store.getSnapshot().outputsExpanded);
    thinkDet.hidden = true;
    const thinkSum = mk('summary', '', 'Thinking');
    const thinkPre = mk('pre', 'code-pre', '');
    thinkDet.appendChild(thinkSum);
    thinkDet.appendChild(thinkPre);
    const toolsWrap = mk('div', '');
    const body = mk('div', 'msg-body stream-body', '');
    leaf.appendChild(head);
    leaf.appendChild(thinkDet);
    leaf.appendChild(toolsWrap);
    leaf.appendChild(body);
    streamLeafNodes = {
      leaf,
      thinkDet,
      thinkSum,
      thinkPre,
      toolsWrap,
      body,
      toolNodes: new Map(),
      refineNodes: new Map(),
    };
    return streamLeafNodes;
  }

  function scrollTimelineIfPinned() {
    const tl = el('timeline');
    if (!userScrolledAway) {
      tl.scrollTop = tl.scrollHeight;
      el('jump-latest-btn').hidden = true;
    } else {
      el('jump-latest-btn').hidden = false;
    }
  }

  function syncAllToolDetailsOpen(expand) {
    const tl = el('timeline');
    const wasScrolledAway = userScrolledAway;
    const savedScrollTop = tl ? tl.scrollTop : 0;
    const isOpen = Boolean(expand);
    document.querySelectorAll('#timeline-entries details.tool-details, #stream-leaf details.tool-details').forEach((det) => {
      det.open = isOpen;
    });
    if (tl) {
      if (wasScrolledAway) {
        tl.scrollTop = savedScrollTop;
      } else {
        userScrolledAway = false;
        scrollTimelineIfPinned();
      }
    }
  }

  function toggleOutputsExpanded(forceState) {
    const cur = Boolean(store.getSnapshot().outputsExpanded);
    const next = typeof forceState === 'boolean' ? forceState : !cur;
    if (next === cur) {
      syncAllToolDetailsOpen(next);
    } else {
      store.update({ outputsExpanded: next });
    }
    return next;
  }

  function upsertStreamToolCard(t) {
    const nodes = ensureStreamLeaf();
    nodes.leaf.hidden = false;
    el('empty-state').hidden = true;
    let entry = nodes.toolNodes.get(t.call_id);
    if (!entry) {
      const det = mk('details', 'tool-details');
      det.open = Boolean(store.getSnapshot().outputsExpanded);
      const sum = document.createElement('summary');
      const left = mk('span', 't-label', '');
      const right = mk('span', 'mono t-meta', '');
      sum.appendChild(left);
      sum.appendChild(right);
      const pre = mk('pre', 'code-pre', '');
      pre.hidden = true;
      det.appendChild(sum);
      det.appendChild(pre);
      nodes.toolsWrap.appendChild(det);
      entry = { det, left, right, pre };
      nodes.toolNodes.set(t.call_id, entry);
    }
    const rawBodyOut = t.output_full || t.output_preview || '';
    const formattedOut = rawBodyOut ? formatToolOutputForDisplay(t.name, rawBodyOut).text : '';
    const includeDiff = t.diff && (!formattedOut || !formattedOut.includes(t.diff));
    const detailText = [t.args_preview, t.summary, includeDiff ? t.diff : '', formattedOut].filter(Boolean).join('\n');
    const lineCount = countLines(formattedOut || detailText);
    const icon = !t.done ? '⋯ ' : (t.ok ? '✓ ' : '✗ ');
    entry.left.className = 't-label ' + (!t.done ? 't-run' : (t.ok ? 't-ok' : 't-err'));
    entry.left.textContent = t.done
      ? `${icon}${t.name} · ${formatLineCount(lineCount)} · Ctrl+O`
      : `${icon}${t.name}`;
    entry.right.textContent = t.done ? `${t.elapsed_ms || 0}ms` : 'running';
    entry.pre.hidden = !detailText;
    entry.pre.textContent = detailText;
    scrollTimelineIfPinned();
  }

  function upsertStreamAutoRefineCard(r) {
    const nodes = ensureStreamLeaf();
    nodes.leaf.hidden = false;
    el('empty-state').hidden = true;
    let entry = nodes.refineNodes.get(r.key);
    if (!entry) {
      entry = createAutoRefineDetailsNodes(Boolean(store.getSnapshot().outputsExpanded));
      nodes.toolsWrap.appendChild(entry.det);
      nodes.refineNodes.set(r.key, entry);
    }
    populateAutoRefineDetails(entry, r);
    scrollTimelineIfPinned();
  }

  function renderStreamTextLeaf() {
    const nodes = ensureStreamLeaf();
    const hasContent = Boolean(activeStreamText || activeThinkingText || activeTools.length || activeRefines.length);
    nodes.leaf.hidden = !hasContent;
    if (!hasContent) return;
    el('empty-state').hidden = true;
    nodes.thinkDet.hidden = !activeThinkingText;
    if (activeThinkingText) {
      nodes.thinkSum.textContent = `Thinking (${activeThinkingText.length} chars)`;
      nodes.thinkPre.textContent = activeThinkingText;
    }
    nodes.body.textContent = activeStreamText;
    scrollTimelineIfPinned();
  }

  function resetStreamLeaf() {
    activeStreamText = '';
    activeThinkingText = '';
    activeTools = [];
    activeRefines = [];
    if (streamLeafNodes) {
      streamLeafNodes.toolNodes.clear();
      streamLeafNodes.refineNodes.clear();
      clearNode(streamLeafNodes.toolsWrap);
    }
    renderStreamTextLeaf();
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
    if (connectingClient) { connectingClient.close(); connectingClient = null; }
    if (activeClient) { activeClient.close(); activeClient = null; }
    lastServerEntryId = '';
    lastTurnFinishedSyncAt = 0;
    syncPendingOpts = null;
    store.update({ transport: 'connecting', transportError: '' });
    const client = new ArahE2eeClient(wsUrl, clean, {
      onEvent: handleLiveEvent,
      onClose: (intentional) => {
        if (connectingClient === client) connectingClient = null;
        if (activeClient === client) activeClient = null;
        lastServerEntryId = '';
        lastTurnFinishedSyncAt = 0;
        syncPendingOpts = null;
        store.update({
          transport: intentional ? 'disconnected' : 'error',
          transportError: intentional ? '' : 'E2EE connection closed. Re-enter token to reconnect.',
          turnRunning: false,
          optimisticUserMsg: null,
          optimisticSteers: [],
        });
      },
    });
    connectingClient = client;
    try {
      const sid = await client.connect();
      if (connectingClient !== client) {
        client.close();
        return;
      }
      connectingClient = null;
      activeClient = client;
      store.update({ transport: 'connected', transportError: '', sessionId: sid });
      await client.call('subscribe_events', {});
      await syncAllData();
    } catch (err) {
      if (connectingClient === client) connectingClient = null;
      store.update({ transport: 'error', transportError: String(err.message || err) });
    }
  }

  function handleLiveEvent(ev) {
    const topic = ev.event || ev.type || '';
    const p = ev.payload || ev || {};
    if (topic === 'turn.delta' && p.text) {
      activeStreamText += String(p.text);
      renderStreamTextLeaf();
    } else if (topic === 'turn.thinking' && p.text) {
      activeThinkingText += String(p.text);
      renderStreamTextLeaf();
    } else if (topic === 'tool.start') {
      const item = {
        call_id: p.call_id || String(activeTools.length),
        name: p.name || 'tool',
        args_preview: p.args_preview || '',
        done: false,
        ok: true,
        elapsed_ms: 0,
        summary: '',
        diff: '',
        output_preview: '',
        output_full: '',
        output_lines: null,
      };
      activeTools.push(item);
      upsertStreamToolCard(item);
    } else if (topic === 'tool.end') {
      const outputFull = typeof p.output_full === 'string' ? p.output_full : '';
      const outputPreview = typeof p.output_preview === 'string' ? p.output_preview : '';
      const outputLines = typeof p.output_lines === 'number' ? p.output_lines : null;
      const diffText = typeof p.diff === 'string' ? p.diff : '';
      let found = activeTools.find((t) => t.call_id === p.call_id && !t.done);
      if (found) {
        found.done = true;
        found.ok = p.ok !== false;
        found.elapsed_ms = p.elapsed_ms || 0;
        found.summary = p.summary || '';
        found.diff = diffText;
        found.output_preview = outputPreview;
        found.output_full = outputFull;
        found.output_lines = outputLines;
      } else {
        found = {
          call_id: p.call_id || String(activeTools.length),
          name: p.name || 'tool',
          args_preview: '',
          done: true,
          ok: p.ok !== false,
          elapsed_ms: p.elapsed_ms || 0,
          summary: p.summary || '',
          diff: diffText,
          output_preview: outputPreview,
          output_full: outputFull,
          output_lines: outputLines,
        };
        activeTools.push(found);
      }
      upsertStreamToolCard(found);
    } else if (
      topic === 'auto_refine' ||
      topic === 'turn.auto_refine' ||
      ev.type === 'auto_refine' ||
      p.type === 'auto_refine'
    ) {
      const item = normalizeAutoRefinePayload(p, 'refine_' + activeRefines.length);
      const idx = activeRefines.findIndex((r) => r.key === item.key);
      if (idx >= 0) {
        const prev = activeRefines[idx];
        const mergedOutput = item.verifier_output || prev.verifier_output || '';
        const mergedDiff = item.diff || prev.diff || '';
        const mergedLines = (typeof item.output_lines === 'number' && item.output_lines > 0)
          ? item.output_lines
          : ((typeof prev.output_lines === 'number' && prev.output_lines > 0) ? prev.output_lines : null);
        activeRefines[idx] = {
          ...prev,
          ...item,
          verifier_output: mergedOutput,
          diff: mergedDiff,
          output_lines: mergedLines,
          verifier: item.verifier || prev.verifier || '',
          summary: item.summary || prev.summary || '',
        };
      } else {
        activeRefines.push(item);
      }
      upsertStreamAutoRefineCard(idx >= 0 ? activeRefines[idx] : item);
    } else if (topic === 'gate.opened' || topic === 'gate.decided') {
      syncGates();
    } else if (topic === 'agent.status_changed' || topic === 'agent.attention' || topic === 'agent.completed') {
      if (topic === 'agent.attention' && p.name) {
        store.update({
          noticeBanner: `Managed agent ${p.name} (${p.agent_id || ''}) requires attention (${p.state || 'blocked'}).`,
          noticeTone: 'warn',
        });
      } else if (topic === 'agent.completed' && p.name) {
        store.update({
          noticeBanner: `Managed agent ${p.name} (${p.agent_id || ''}) completed.`,
          noticeTone: 'ok',
        });
      }
      syncAgents();
    } else if (topic === 'peer.connected' || topic === 'peer.disconnected') {
      pollHealthOnce();
    } else if (topic === 'stream.lagged') {
      const dropped = p.skipped ?? p.dropped ?? 0;
      store.update({
        noticeBanner: `Event stream skipped ${dropped} messages under load. Synced latest state.`,
        noticeTone: 'warn',
      });
      syncAllData();
    } else if (topic === 'provider.updated') {
      syncAllData();
    } else if (topic === 'turn.steered') {
      store.update({
        noticeBanner: 'Steering note queued for next step: ' + String(p.text || '').slice(0, 80),
        noticeTone: '',
      });
    } else if (topic === 'turn.queued') {
      store.update({
        noticeBanner: 'Follow-up queued: ' + String(p.text || '').slice(0, 80),
        noticeTone: '',
      });
    } else if (topic === 'turn.completed') {
      const completedRefines = activeRefines.slice();
      resetStreamLeaf();
      syncAllData({ turnFinished: true, completedRefines });
    } else if (topic === 'session.updated') {
      if (store.getSnapshot().turnRunning) {
        syncAllData({ turnFinished: false });
      } else {
        const completedRefines = activeRefines.slice();
        resetStreamLeaf();
        syncAllData({ turnFinished: false, completedRefines });
      }
    }
  }

  function mergeSyncOpts(a, b) {
    const refA = Array.isArray(a && a.completedRefines) ? a.completedRefines : [];
    const refB = Array.isArray(b && b.completedRefines) ? b.completedRefines : [];
    return {
      turnFinished: Boolean((a && a.turnFinished) || (b && b.turnFinished)),
      completedRefines: (refA.length || refB.length) ? [...refA, ...refB] : [],
    };
  }

  async function syncAllData(opts = {}) {
    if (!activeClient) return;
    const safeOpts = (opts && typeof opts === 'object' && !(typeof Event !== 'undefined' && opts instanceof Event))
      ? opts
      : {};
    const hasRefines = Array.isArray(safeOpts.completedRefines) && safeOpts.completedRefines.length > 0;
    if (syncInFlight) {
      if (safeOpts.turnFinished && syncInFlightTurnFinished && !hasRefines) {
        return syncInFlight;
      }
      syncPendingOpts = syncPendingOpts ? mergeSyncOpts(syncPendingOpts, safeOpts) : safeOpts;
      return syncInFlight;
    }
    if (safeOpts.turnFinished && !hasRefines && (Date.now() - lastTurnFinishedSyncAt) < 250) {
      return;
    }
    syncInFlightTurnFinished = Boolean(safeOpts.turnFinished);
    syncInFlight = (async () => {
      try {
        await runSyncAllDataOnce(safeOpts);
        if (safeOpts.turnFinished) {
          lastTurnFinishedSyncAt = Date.now();
        }
      } finally {
        const nextOpts = syncPendingOpts;
        syncPendingOpts = null;
        syncInFlight = null;
        syncInFlightTurnFinished = false;
        if (nextOpts && activeClient) {
          await syncAllData(nextOpts);
        }
      }
    })();
    return syncInFlight;
  }

  async function runSyncAllDataOnce(opts = {}) {
    const client = activeClient;
    if (!client) return;
    const results = await Promise.allSettled([
      client.call('doctor', {}),
      client.call('list_sessions', {}),
      client.call('list_gates', {}),
      client.call('list_guards', {}),
      client.call('workspace_diff', {}),
      client.call('list_proof_bundles', {}),
      client.call('byos_status', {}),
      client.call('list_models', {}),
      client.call('list_files', { limit: 120 }),
      client.call('agent.list', {}),
    ]);
    if (client !== activeClient) return;
    const val = (i) => (results[i] && results[i].status === 'fulfilled' ? results[i].value : null);
    const doc = val(0);
    const sessions = val(1);
    const gates = val(2);
    const guards = val(3);
    const diffRes = val(4);
    const bundles = val(5);
    const byos = val(6);
    const modelsRes = val(7);
    const filesRes = val(8);
    const agentsRes = val(9);

    const cur = store.getSnapshot();
    const activeId = (doc && doc.sessions && doc.sessions.active_session_id) || cur.activeSessionId;
    const sessionChanged = Boolean(activeId && cur.activeSessionId && activeId !== cur.activeSessionId);
    let entries = cur.entries;
    if (activeId) {
      try {
        const er = await client.call('get_session_entries', { session_id: activeId, limit: 80 });
        if (client !== activeClient) return;
        if (er && Array.isArray(er.entries)) entries = er.entries;
      } catch (_) {}
    }
    if (sessionChanged) {
      lastServerEntryId = (entries.length && entries[entries.length - 1].id)
        ? String(entries[entries.length - 1].id)
        : '';
    } else if (entries.length && entries[entries.length - 1].id) {
      lastServerEntryId = String(entries[entries.length - 1].id);
    }
    const latest = store.getSnapshot();
    const patch = {
      activeSessionId: activeId || '',
      entries,
    };
    if (sessionChanged) {
      patch.optimisticUserMsg = null;
      patch.optimisticSteers = [];
      patch.autoRefineCards = [];
    } else if (opts.turnFinished || !latest.turnRunning) {
      patch.optimisticUserMsg = null;
      patch.optimisticSteers = [];
    } else {
      const matchedEntryIds = new Set();
      if (latest.optimisticUserMsg && isOptimisticMatched(entries, latest.optimisticUserMsg, matchedEntryIds)) {
        patch.optimisticUserMsg = null;
      }
      if (Array.isArray(latest.optimisticSteers) && latest.optimisticSteers.length) {
        const remaining = latest.optimisticSteers.filter((st) => !isOptimisticMatched(entries, st, matchedEntryIds));
        if (remaining.length !== latest.optimisticSteers.length) {
          patch.optimisticSteers = remaining;
        }
      }
    }
    if (Array.isArray(opts.completedRefines) && opts.completedRefines.length && !sessionChanged) {
      const recentTail = entries.slice(-8);
      const hasServerRefine = recentTail.some((e) => isAutoRefineEntry(e));
      if (!hasServerRefine) {
        const anchorId = entries.length ? String(entries[entries.length - 1].id || '') : '';
        const existing = Array.isArray(latest.autoRefineCards) ? latest.autoRefineCards : [];
        const seenKeys = new Set(existing.map((c) => c._dedupKey));
        const merged = existing.slice();
        for (const r of opts.completedRefines) {
          const dk = `${anchorId}::${r.key}`;
          if (!seenKeys.has(dk)) {
            seenKeys.add(dk);
            merged.push({ ...r, _afterEntryId: anchorId, _dedupKey: dk });
          }
        }
        patch.autoRefineCards = merged.length > MAX_AUTO_REFINE_CARDS
          ? merged.slice(-MAX_AUTO_REFINE_CARDS)
          : merged;
      }
    }
    if (doc && doc.provider) {
      patch.provider = doc.provider;
      patch.effort = doc.provider.reasoning_effort || 'off';
    }
    if (Array.isArray(sessions)) patch.sessions = sessions;
    if (Array.isArray(gates)) patch.gates = gates;
    if (guards && Array.isArray(guards.guards)) patch.guards = guards.guards;
    if (diffRes && typeof diffRes.diff === 'string') patch.diffText = diffRes.diff;
    if (bundles && Array.isArray(bundles.bundles)) patch.proofBundles = bundles.bundles;
    if (Array.isArray(byos)) patch.byosClis = byos;
    if (modelsRes && Array.isArray(modelsRes.models)) patch.models = modelsRes.models;
    if (filesRes && Array.isArray(filesRes.files)) patch.workspaceFiles = filesRes.files;
    if (agentsRes && Array.isArray(agentsRes.agents)) patch.agents = agentsRes.agents;
    store.update(patch);
  }

  async function syncAgents() {
    if (!activeClient) return;
    try {
      const res = await activeClient.call('agent.list', {});
      store.update({ agents: (res && Array.isArray(res.agents)) ? res.agents : [] });
    } catch (_) {}
  }

  async function reloadAgentManifests() {
    if (!activeClient) return;
    try {
      const res = await activeClient.call('agent.reload_manifests', {});
      const total = (res && typeof res.total_manifests === 'number') ? res.total_manifests : 0;
      store.update({ noticeBanner: `Reloaded ${total} harness detection manifests.`, noticeTone: 'ok' });
      await syncAgents();
    } catch (err) {
      store.update({ noticeBanner: 'Failed to reload manifests: ' + String(err.message || err), noticeTone: 'err' });
    }
  }

  async function inspectAgentOutput(target) {
    if (!activeClient) return;
    try {
      const res = await activeClient.call('agent.read', { target, lines: 80 });
      const text = (res && typeof res.text === 'string' && res.text)
        ? res.text
        : (res && Array.isArray(res.lines) ? res.lines.join('\n') : '');
      store.update({ agentInspect: { mode: 'Output', target, text: text || '(no output)' } });
    } catch (err) {
      store.update({ agentInspect: { mode: 'Output Error', target, text: String(err.message || err) } });
    }
  }

  async function explainManagedAgent(target) {
    if (!activeClient) return;
    try {
      const res = await activeClient.call('agent.explain', { target });
      store.update({ agentInspect: { mode: 'Explain', target, text: JSON.stringify(res, null, 2) } });
    } catch (err) {
      store.update({ agentInspect: { mode: 'Explain Error', target, text: String(err.message || err) } });
    }
  }

  async function markAgentSeen(target) {
    if (!activeClient) return;
    try {
      await activeClient.call('agent.mark_seen', { target });
      await syncAgents();
    } catch (_) {}
  }

  async function stopManagedAgent(target) {
    if (!activeClient) return;
    try {
      await activeClient.call('agent.stop', { target });
      await syncAgents();
    } catch (err) {
      store.update({ noticeBanner: 'Failed to stop agent: ' + String(err.message || err), noticeTone: 'err' });
    }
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
      const fetchedEntries = (res && Array.isArray(res.entries)) ? res.entries : [];
      lastServerEntryId = (fetchedEntries.length && fetchedEntries[fetchedEntries.length - 1].id)
        ? String(fetchedEntries[fetchedEntries.length - 1].id)
        : '';
      lastTurnFinishedSyncAt = 0;
      userScrolledAway = false;
      resetStreamLeaf();
      store.update({
        activeSessionId: sessionId,
        entries: fetchedEntries,
        optimisticUserMsg: null,
        optimisticSteers: [],
        autoRefineCards: [],
        mobileView: 'canvas',
      });
    } catch (_) {}
  }

  async function createNewSession() {
    if (!activeClient) return;
    try {
      const created = await activeClient.call('create_session', {});
      const sid = created && created.session_id ? created.session_id : '';
      lastServerEntryId = '';
      lastTurnFinishedSyncAt = 0;
      userScrolledAway = false;
      resetStreamLeaf();
      store.update({
        activeSessionId: sid,
        entries: [],
        optimisticUserMsg: null,
        optimisticSteers: [],
        autoRefineCards: [],
        mobileView: 'canvas',
      });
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

  function resizeComposer() {
    const inp = el('composer-input');
    inp.style.height = 'auto';
    inp.style.height = Math.min(Math.max(inp.scrollHeight, 52), 180) + 'px';
  }

  async function handleAutoRefineCommand(mode) {
    const rpcMethod = mode === 'status' ? 'refine.status' : 'refine.configure';
    const params = mode === 'status' ? {} : { enabled: mode === 'on', turn_verification: mode === 'on' };
    try {
      const res = await activeClient.call(rpcMethod, params);
      const parts = [];
      if (res && typeof res.enabled === 'boolean') {
        parts.push(res.enabled ? 'enabled' : 'disabled');
      } else if (mode === 'on' || mode === 'off') {
        parts.push(mode === 'on' ? 'enabled' : 'disabled');
      } else if (res && typeof res.status === 'string') {
        parts.push(res.status);
      } else {
        parts.push('ready');
      }
      const maxPasses = res && typeof res.max_passes === 'number'
        ? res.max_passes
        : (res && typeof res.max_iterations === 'number' ? res.max_iterations : null);
      if (maxPasses !== null) parts.push(`max_passes: ${maxPasses}`);
      if (res && Array.isArray(res.verifier_commands)) {
        const cmds = res.verifier_commands.map((c) => String(c || '').trim()).filter(Boolean);
        parts.push(cmds.length ? `verifiers: ${cmds.join(', ')}` : 'verifiers: none');
      } else if (res && typeof res.verifier === 'string' && res.verifier) {
        parts.push(`verifier: ${res.verifier}`);
      }
      if (res && typeof res.mode === 'string' && res.mode) parts.push(`mode: ${res.mode}`);
      if (res && typeof res.revision_count === 'number') parts.push(`revisions: ${res.revision_count}`);
      store.update({
        noticeBanner: 'Auto-refine: ' + parts.join(' · '),
        noticeTone: 'ok',
      });
    } catch (err) {
      const msg = String((err && err.message) || err || 'RPC failed');
      const notExposed = /unknown|not found|unsupported|method/i.test(msg);
      store.update({
        noticeBanner: notExposed
          ? `Auto-refine RPC (${rpcMethod}) is not exposed by this daemon yet.`
          : `Auto-refine error: ${msg}`,
        noticeTone: notExposed ? 'warn' : 'err',
      });
    }
  }

  async function handleSlashCommand(text, turnRunning) {
    const firstTok = text.split(/\s+/)[0] || '';
    if (!firstTok.startsWith('/') || firstTok.slice(1).includes('/')) {
      return false;
    }
    const cmd = firstTok.toLowerCase();
    const rest = text.slice(firstTok.length).trim();
    const inp = el('composer-input');
    const clearDraft = () => {
      inp.value = '';
      resizeComposer();
    };

    // Immediate non-aborting commands: work identically both idle AND while streaming!
    if (cmd === '/diff') { clearDraft(); selectTab('diffs'); await syncDiff(); return true; }
    if (cmd === '/gates') { clearDraft(); selectTab('gates'); await syncGates(); return true; }
    if (cmd === '/agents') { clearDraft(); selectTab('agents'); await syncAgents(); return true; }
    if (cmd === '/verify') { clearDraft(); selectTab('proofs'); await syncProofs(); return true; }
    if (cmd === '/byos') { clearDraft(); selectTab('byos'); await syncByos(); return true; }
    if (cmd === '/doctor') {
      clearDraft();
      store.update({ activeTab: 'rpc', inspectorOpen: true, rpcMethod: 'doctor', rpcParams: '{}' });
      await runInspectorRpc('doctor', '{}');
      return true;
    }
    if (cmd === '/expand') {
      const mode = rest.toLowerCase();
      if (mode && mode !== 'on' && mode !== 'off' && mode !== 'toggle') {
        store.update({ noticeBanner: 'Usage: /expand [on|off|toggle]', noticeTone: 'warn' });
        return true;
      }
      clearDraft();
      const forceState = mode === 'on' ? true : (mode === 'off' ? false : undefined);
      const next = toggleOutputsExpanded(forceState);
      store.update({
        noticeBanner: next
          ? 'Expanded all tool and verifier outputs (Ctrl+O to collapse).'
          : 'Collapsed all tool and verifier outputs (Ctrl+O to expand).',
        noticeTone: '',
      });
      return true;
    }
    if (cmd === '/auto-refine') {
      const mode = (rest.split(/\s+/)[0] || 'status').toLowerCase();
      if (mode !== 'on' && mode !== 'off' && mode !== 'status') {
        store.update({ noticeBanner: 'Usage: /auto-refine [on|off|status]', noticeTone: 'warn' });
        return true;
      }
      if (!activeClient) {
        store.update({ noticeBanner: 'Connect E2EE before running /auto-refine (draft preserved).', noticeTone: 'warn' });
        return true;
      }
      clearDraft();
      await handleAutoRefineCommand(mode);
      return true;
    }
    if (cmd === '/help') {
      clearDraft();
      store.update({
        noticeBanner: 'Commands: /diff, /gates, /agents, /verify, /byos, /doctor, /expand (Ctrl+O), /auto-refine [on|off|status], /help. Idle only: /clear, /new. Palette: Ctrl+K.',
        noticeTone: '',
      });
      return true;
    }

    // Session-mutating / viewport-destructive commands: blocked while streaming (draft preserved!)
    if (cmd === '/new') {
      if (turnRunning) {
        store.update({
          noticeBanner: 'Cannot run /new while a turn is streaming. Stop the turn first or wait for completion.',
          noticeTone: 'warn',
        });
        return true;
      }
      clearDraft();
      await createNewSession();
      return true;
    }
    if (cmd === '/clear') {
      if (turnRunning) {
        store.update({
          noticeBanner: 'Cannot run /clear while a turn is streaming. Stop the turn first or wait for completion.',
          noticeTone: 'warn',
        });
        return true;
      }
      clearDraft();
      const curEntries = store.getSnapshot().entries;
      if (Array.isArray(curEntries) && curEntries.length && curEntries[curEntries.length - 1].id) {
        lastServerEntryId = String(curEntries[curEntries.length - 1].id);
      }
      resetStreamLeaf();
      userScrolledAway = false;
      store.update({
        entries: [],
        optimisticUserMsg: null,
        optimisticSteers: [],
        autoRefineCards: [],
        noticeBanner: 'Cleared viewport · session context retained (Sync to reload, /new for fresh session).',
        noticeTone: '',
      });
      return true;
    }

    // Unknown slash command: NEVER leak /xyz as steering text or prompt to the LLM!
    const suggestion = suggestSlashCommand(cmd);
    const msg = suggestion
      ? `Unknown command "${cmd}". Did you mean ${suggestion}? Type /help for available commands.`
      : `Unknown command "${cmd}". Type /help for available commands.`;
    store.update({ noticeBanner: msg, noticeTone: 'warn' });
    return true;
  }

  async function sendLiveSteer(asFollowup) {
    const inp = el('composer-input');
    const text = inp.value.trim();
    if (!text) return;
    store.update({ slashOpen: false });
    if (await handleSlashCommand(text, true)) return;
    if (!activeClient) return;
    const snap = store.getSnapshot();
    const lastEntry = snap.entries.length ? snap.entries[snap.entries.length - 1] : null;
    const afterEntryId = (lastEntry && lastEntry.id) ? String(lastEntry.id) : lastServerEntryId;
    const optId = 'opt_s_' + Date.now() + '_' + Math.random().toString(36).slice(2, 6);
    const optSteer = {
      id: optId,
      role: 'user',
      content: text,
      ts: Date.now(),
      badge: asFollowup ? 'Queued' : 'Steered',
      afterEntryId,
      _optimistic: true,
    };
    inp.value = '';
    resizeComposer();
    store.update((s) => ({
      ...s,
      optimisticSteers: [...(s.optimisticSteers || []), optSteer],
    }));
    try {
      await activeClient.call(asFollowup ? 'queue_followup' : 'steer_turn', { text });
    } catch (err) {
      inp.value = text;
      resizeComposer();
      store.update((s) => ({
        ...s,
        optimisticSteers: (s.optimisticSteers || []).filter((item) => item.id !== optId),
        noticeBanner: String(err.message || err),
        noticeTone: 'err',
      }));
    }
  }

  async function sendPrompt() {
    const inp = el('composer-input');
    const text = inp.value.trim();
    if (!text) return;
    store.update({ slashOpen: false });

    const s = store.getSnapshot();
    // Route slash commands BEFORE checking turnRunning so /diff, /gates, /expand, etc.
    // work live during streaming and NEVER leak to steer_turn!
    if (await handleSlashCommand(text, s.turnRunning)) {
      return;
    }

    if (s.turnRunning) {
      await sendLiveSteer(false);
      return;
    }

    if (!activeClient) {
      // Preserve draft when disconnected!
      store.update({ transportError: 'Connect your pairing token before sending prompts (draft preserved).' });
      return;
    }

    const lastEntry = s.entries.length ? s.entries[s.entries.length - 1] : null;
    const afterEntryId = (lastEntry && lastEntry.id) ? String(lastEntry.id) : lastServerEntryId;
    const optimisticUserMsg = {
      id: 'opt_' + Date.now(),
      role: 'user',
      content: text,
      ts: Date.now(),
      badge: '',
      afterEntryId,
      _optimistic: true,
    };

    inp.value = '';
    resizeComposer();
    userScrolledAway = false;
    lastTurnFinishedSyncAt = 0;
    store.update({
      turnRunning: true,
      noticeBanner: '',
      noticeTone: '',
      optimisticUserMsg,
      optimisticSteers: [],
    });
    resetStreamLeaf();
    try {
      await activeClient.call('run_prompt', { prompt: text });
    } catch (err) {
      // Restore draft if submission failed!
      if (!inp.value.trim()) {
        inp.value = text;
        resizeComposer();
      }
      store.update({
        optimisticUserMsg: null,
        optimisticSteers: [],
        noticeBanner: 'Turn error: ' + String(err.message || err),
        noticeTone: 'err',
      });
    } finally {
      const completedRefines = activeRefines.slice();
      resetStreamLeaf();
      store.update({ turnRunning: false });
      await syncAllData({ turnFinished: true, completedRefines });
    }
  }

  async function cancelActiveTurn() {
    if (!activeClient) return;
    try { await activeClient.call('cancel_turn', {}); } catch (_) {}
  }

  function selectTab(tab) {
    store.update({ activeTab: tab, inspectorOpen: true, mobileView: 'inspector' });
  }

  function applyCompletionSelection(value) {
    const inp = el('composer-input');
    const s = store.getSnapshot();
    if (s.slashMode === 'file') {
      const pos = inp.selectionStart ?? inp.value.length;
      const before = inp.value.slice(0, pos);
      const after = inp.value.slice(pos);
      const replaced = before.replace(/@[^\s@]*$/, value + ' ');
      inp.value = replaced + after;
      inp.setSelectionRange(replaced.length, replaced.length);
    } else {
      inp.value = value;
    }
    store.update({ slashOpen: false });
    resizeComposer();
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
  el('toggle-outputs-btn').addEventListener('click', () => toggleOutputsExpanded());
  el('refresh-all-btn').addEventListener('click', () => syncAllData());
  el('send-btn').addEventListener('click', sendPrompt);
  el('steer-btn').addEventListener('click', () => sendLiveSteer(false));
  el('queue-btn').addEventListener('click', () => sendLiveSteer(true));
  el('stop-btn').addEventListener('click', cancelActiveTurn);
  el('session-filter').addEventListener('input', (e) => store.update({ sessionFilter: e.target.value }));
  el('model-select').addEventListener('change', async (e) => {
    const model = e.target.value;
    if (activeClient) {
      try {
        await activeClient.call('set_model', { model });
        store.update((s) => ({ ...s, provider: s.provider ? { ...s.provider, model } : { name: 'provider', model } }));
      } catch (_) {}
    }
  });
  el('effort-select').addEventListener('change', async (e) => {
    const eff = e.target.value;
    store.update({ effort: eff });
    if (activeClient) {
      try { await activeClient.call('set_effort', { effort: eff }); } catch (_) {}
    }
  });

  // Smart scroll pinning & Jump-to-latest pill
  const timelineEl = el('timeline');
  timelineEl.addEventListener('scroll', () => {
    const dist = timelineEl.scrollHeight - timelineEl.scrollTop - timelineEl.clientHeight;
    userScrolledAway = dist > 64;
    if (!userScrolledAway) el('jump-latest-btn').hidden = true;
  });
  el('jump-latest-btn').addEventListener('click', () => {
    userScrolledAway = false;
    timelineEl.scrollTop = timelineEl.scrollHeight;
    el('jump-latest-btn').hidden = true;
  });

  // WAI-ARIA Tablist keyboard navigation (ArrowLeft / ArrowRight / Home / End)
  const tabs = Array.from(document.querySelectorAll('.tab'));
  tabs.forEach((t, idx) => {
    t.addEventListener('click', () => selectTab(t.dataset.tab));
    t.addEventListener('keydown', (e) => {
      let nextIdx = -1;
      if (e.key === 'ArrowRight') nextIdx = (idx + 1) % tabs.length;
      else if (e.key === 'ArrowLeft') nextIdx = (idx - 1 + tabs.length) % tabs.length;
      else if (e.key === 'Home') nextIdx = 0;
      else if (e.key === 'End') nextIdx = tabs.length - 1;
      if (nextIdx >= 0) {
        e.preventDefault();
        selectTab(tabs[nextIdx].dataset.tab);
        tabs[nextIdx].focus();
      }
    });
  });

  document.querySelectorAll('.mnav-btn').forEach((b) => {
    b.addEventListener('click', () => store.update({ mobileView: b.dataset.mobile }));
  });

  // Composer auto-grow + `/` slash & `@file` live autocomplete (with isPathWord guard!)
  const composerEl = el('composer-input');
  composerEl.addEventListener('input', () => {
    resizeComposer();
    const v = composerEl.value;
    const pos = composerEl.selectionStart ?? v.length;
    const before = v.slice(0, pos);
    if (v.startsWith('/') && !v.includes('\n') && !v.includes(' ') && !v.slice(1).includes('/')) {
      const q = v.slice(1).toLowerCase();
      const items = SLASH_COMMANDS.filter(([c, d]) => c.slice(1).includes(q) || d.toLowerCase().includes(q));
      store.update({ slashOpen: items.length > 0, slashMode: 'slash', slashItems: items, slashIdx: 0 });
      return;
    }
    const atMatch = before.match(/(?:^|\s)@([^\s@]*)$/);
    if (atMatch) {
      const q = atMatch[1].toLowerCase();
      const files = store.getSnapshot().workspaceFiles || [];
      const items = files
        .filter((f) => !q || f.toLowerCase().includes(q))
        .slice(0, 12)
        .map((f) => ['@' + f, 'attach workspace file']);
      store.update({ slashOpen: items.length > 0, slashMode: 'file', slashItems: items, slashIdx: 0 });
      return;
    }
    if (store.getSnapshot().slashOpen) {
      store.update({ slashOpen: false });
    }
  });
  composerEl.addEventListener('keydown', (e) => {
    if (e.isComposing || e.keyCode === 229) return;
    const s = store.getSnapshot();
    if (s.slashOpen && s.slashItems.length) {
      if (e.key === 'ArrowDown') { e.preventDefault(); store.update({ slashIdx: (s.slashIdx + 1) % s.slashItems.length }); return; }
      if (e.key === 'ArrowUp') { e.preventDefault(); store.update({ slashIdx: (s.slashIdx - 1 + s.slashItems.length) % s.slashItems.length }); return; }
      if (e.key === 'Tab') { e.preventDefault(); applyCompletionSelection(s.slashItems[s.slashIdx][0]); return; }
      if (e.key === 'Escape') { e.preventDefault(); store.update({ slashOpen: false }); return; }
      if (e.key === 'Enter' && !e.shiftKey) {
        e.preventDefault();
        const mode = s.slashMode;
        applyCompletionSelection(s.slashItems[s.slashIdx][0]);
        if (mode === 'slash') sendPrompt();
        return;
      }
    }
    if (e.key === 'Enter' && !e.shiftKey && e.altKey && s.turnRunning) {
      e.preventDefault();
      sendLiveSteer(true);
      return;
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
    if (e.isComposing || e.keyCode === 229) return;
    const s = store.getSnapshot();
    const matches = derivePaletteItems(s);
    if (e.key === 'Escape') { e.preventDefault(); closePalette(); return; }
    if (e.key === 'Tab') { e.preventDefault(); return; }
    if (e.key === 'ArrowDown' && matches.length) { e.preventDefault(); store.update({ paletteIdx: (s.paletteIdx + 1) % matches.length }); return; }
    if (e.key === 'ArrowUp' && matches.length) { e.preventDefault(); store.update({ paletteIdx: (s.paletteIdx - 1 + matches.length) % matches.length }); return; }
    if (e.key === 'Enter' && matches.length) {
      e.preventDefault();
      const chosen = matches[Math.min(s.paletteIdx, matches.length - 1)];
      closePalette();
      chosen.run();
    }
  });

  // Global keyboard shortcuts: Cmd/Ctrl+K palette, Ctrl+O tool outputs, F6/Shift+F6 pane cycling, Alt+Shift+A/R pending gate
  const paneIds = ['rail-pane', 'canvas-pane', 'inspector-pane'];
  window.addEventListener('keydown', (e) => {
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
      e.preventDefault();
      if (store.getSnapshot().paletteOpen) closePalette(); else openPalette();
      return;
    }
    if (e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey && e.key.toLowerCase() === 'o') {
      e.preventDefault();
      toggleOutputsExpanded();
      return;
    }
    if (e.key === 'F6') {
      e.preventDefault();
      const s = store.getSnapshot();
      const visible = s.inspectorOpen ? paneIds : ['rail-pane', 'canvas-pane'];
      const curIdx = visible.findIndex((id) => {
        const p = el(id);
        return p && (p === document.activeElement || p.contains(document.activeElement));
      });
      const step = e.shiftKey ? -1 : 1;
      const nextId = visible[(curIdx + step + visible.length) % visible.length];
      const target = el(nextId);
      if (target) target.focus();
      return;
    }
    if (e.altKey && e.shiftKey && (e.key.toLowerCase() === 'a' || e.key.toLowerCase() === 'r')) {
      const pending = derivePendingGates(store.getSnapshot());
      if (pending.length) {
        e.preventDefault();
        decideGate(pending[0].gate_id, e.key.toLowerCase() === 'a' ? 'approve' : 'reject');
      }
    }
  });

  // Initial synchronous render + one-shot health check + auto-connect if #pair= was supplied
  render(store.getSnapshot(), null);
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
/// inherits host theme tokens dynamically, verifies `ev.source === window.parent`, handles
/// `ui/resource-teardown`, invokes `arah-agent` MCP tools directly, and pushes verified context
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
    --border: var(--color-border-primary, oklch(0.92 0.012 250 / 0.14));
    --fg: var(--color-text-primary, oklch(0.94 0.008 250));
    --muted: var(--color-text-secondary, oklch(0.75 0.014 250));
    --accent: var(--color-accent-primary, oklch(0.76 0.14 235));
    --ok: oklch(0.76 0.14 155);
    --warn: oklch(0.81 0.13 78);
    --app-font-sans: var(--font-sans, -apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif);
    --app-font-mono: var(--font-mono, "SF Mono", Menlo, Consolas, monospace);
  }
  * { box-sizing: border-box; }
  body { margin: 0; padding: 12px; background: var(--bg); color: var(--fg); font-family: var(--app-font-sans); font-size: 13px; }
  .head { display: flex; justify-content: space-between; align-items: center; gap: 8px; margin-bottom: 10px; }
  .title { font-weight: 650; font-size: 14px; }
  .bar { display: flex; gap: 6px; flex-wrap: wrap; margin-bottom: 10px; }
  button { font-family: inherit; font-size: 12px; color: var(--fg); background: var(--surface); border: 1px solid var(--border); border-radius: 6px; padding: 5px 9px; cursor: pointer; }
  button:hover { border-color: var(--accent); color: var(--accent); }
  button:focus-visible { outline: 2px solid var(--accent); outline-offset: -2px; }
  .card { background: var(--surface); border: 1px solid var(--border); border-radius: 8px; padding: 10px 12px; margin-bottom: 8px; }
  pre { margin: 6px 0 0; font-family: var(--app-font-mono); font-size: 11.5px; color: var(--muted); white-space: pre-wrap; word-break: break-word; max-height: 360px; overflow: auto; }
  .status { font-size: 11.5px; color: var(--ok); font-family: var(--app-font-mono); }
</style>
</head>
<body>
  <div class="head">
    <span class="title">arah-agent Verification &amp; Harness Surface</span>
    <span class="status" id="mcp-status">ready</span>
  </div>
  <div class="bar">
    <button type="button" data-tool="arah_console">Doctor &amp; Gates</button>
    <button type="button" data-tool="watchdog_status">Compute Watchdog</button>
    <button type="button" data-tool="vfs_read" data-args='{"uri":"tape://list"}'>Tape Drops</button>
    <button type="button" data-tool="vfs_read" data-args='{"uri":"arah://bundles"}'>Proof Bundles</button>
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
      function applyHostVariables(ctx) {
        if (!ctx || typeof ctx !== 'object') return;
        const root = document.documentElement.style;
        if (ctx.theme === 'light') {
          root.setProperty('--bg', 'oklch(0.985 0.004 245)');
          root.setProperty('--surface', 'oklch(0.955 0.006 245)');
          root.setProperty('--border', 'oklch(0.20 0.015 250 / 0.14)');
          root.setProperty('--fg', 'oklch(0.18 0.015 250)');
          root.setProperty('--muted', 'oklch(0.42 0.018 250)');
          root.setProperty('--accent', 'oklch(0.45 0.17 245)');
        }
        const vars = ctx.styles && ctx.styles.variables;
        if (!vars || typeof vars !== 'object') return;
        for (const [k, v] of Object.entries(vars)) {
          if (typeof k === 'string' && k.startsWith('--') && typeof v === 'string' && !/url\s*\(/i.test(v)) {
            root.setProperty(k, v);
          }
        }
      }
      function notifySize() {
        const h = Math.ceil(document.documentElement.scrollHeight || document.body.scrollHeight || 240);
        const w = Math.ceil(document.documentElement.scrollWidth || document.body.scrollWidth || 320);
        window.parent.postMessage({ jsonrpc: '2.0', method: 'ui/notifications/size-changed', params: { width: w, height: h } }, '*');
      }
      if (typeof ResizeObserver === 'function') {
        new ResizeObserver(() => notifySize()).observe(document.body);
      }
      window.addEventListener('message', (ev) => {
        if (ev.source !== window.parent) return;
        const msg = ev.data;
        if (!msg || typeof msg !== 'object') return;
        // Handle host-originated requests/notifications FIRST so host IDs never collide with pending client IDs!
        if (msg.method !== undefined) {
          if (msg.method === 'ui/resource-teardown' && msg.id !== undefined) {
            window.parent.postMessage({ jsonrpc: '2.0', id: msg.id, result: {} }, '*');
          } else if (msg.method === 'ui/notifications/host-context-changed' && msg.params) {
            applyHostVariables(msg.params.hostContext || msg.params);
          } else if (msg.method === 'ui/notifications/tool-result' && msg.params) {
            lastResult = JSON.stringify(msg.params, null, 2);
            document.getElementById('out').textContent = lastResult;
          }
          return;
        }
        if (msg.id !== undefined && pending.has(msg.id)) {
          const h = pending.get(msg.id);
          pending.delete(msg.id);
          if (msg.error) h.reject(new Error(msg.error.message || 'MCP App RPC error'));
          else h.resolve(msg.result);
        }
      });
      postRpc('ui/initialize', {
        appInfo: { name: 'arah-agent-console', version: '0.5.1' },
        appCapabilities: {},
        protocolVersion: '2026-01-26'
      }).then((res) => {
        if (res && res.hostContext) applyHostVariables(res.hostContext);
        window.parent.postMessage({ jsonrpc: '2.0', method: 'ui/notifications/initialized', params: {} }, '*');
        document.getElementById('mcp-status').textContent = 'connected';
        notifySize();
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
        if (!lastResult) {
          document.getElementById('mcp-status').textContent = 'run an action first';
          return;
        }
        try {
          await postRpc('ui/update-model-context', {
            content: [{ type: 'text', text: 'arah-agent live telemetry:\n' + lastResult.slice(0, 3000) }]
          });
          document.getElementById('mcp-status').textContent = 'attached to context';
        } catch (e) {
          document.getElementById('mcp-status').textContent = 'attach error: ' + String(e.message || e);
        }
      });
    })();
  </script>
</body>
</html>
"###;
