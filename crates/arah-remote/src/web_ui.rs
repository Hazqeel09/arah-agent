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
          <span class="pill mono goal-pill" id="goal-progress-pill" hidden></span>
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
.pill.accent { color: var(--accent); border-color: var(--user-border); }
.pill.goal-pill {
  max-width: 240px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.pill.goal-pill[hidden] { display: none; }
.pill.goal-pill.accent {
  color: var(--accent);
  border-color: var(--user-border);
}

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
.msg-body h4, .msg-body h5, .msg-body h6 { margin: 8px 0 4px; font-size: var(--text-md); font-weight: 650; }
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
.tool-details .t-warn { color: var(--warn); }
.tool-details .t-refine { color: var(--accent); font-weight: 600; }

.subagent-list {
  display: flex;
  flex-direction: column;
  gap: 5px;
  margin: 6px 0;
}
.subagent-list[hidden] { display: none; }
.subagent-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  flex-wrap: wrap;
  padding: 5px 9px;
  border: 1px solid var(--border);
  border-radius: 6px;
  background: var(--code-bg);
  font-size: var(--text-xs);
}
.subagent-main, .subagent-right {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
  flex-wrap: wrap;
}
.subagent-role {
  font-weight: 600;
  color: var(--fg);
}
.subagent-meta {
  color: var(--muted);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  max-width: 36ch;
}
.subagent-state { color: var(--dim); }
.subagent-dur { color: var(--muted); }
.subagent-row .t-ok { color: var(--ok); }
.subagent-row .t-err { color: var(--err); }
.subagent-row .t-run { color: var(--accent); }
.subagent-row .t-warn { color: var(--warn); }
.subagent-guard-badge {
  display: inline-flex;
  align-items: center;
  gap: 3px;
  padding: 1px 6px;
  border-radius: 999px;
  border: 1px solid var(--warn);
  color: var(--warn);
  font-family: var(--font-mono);
  font-size: var(--text-xs);
  font-weight: 600;
}
.subagent-guard-badge[hidden] { display: none; }

.stream-divider {
  display: flex;
  flex-direction: column;
  gap: 4px;
  margin: 6px 0;
  padding: 5px 10px;
  border: 1px dashed var(--border-strong);
  border-radius: 6px;
  background: transparent;
  font-family: var(--font-mono);
  font-size: var(--text-xs);
  color: var(--muted);
}
.stream-divider.in-timeline {
  max-width: 74ch;
  margin: 0 auto 12px;
  padding: 6px 11px;
  border-radius: var(--radius);
}
.stream-divider-row {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 8px;
}
.stream-divider-sub {
  font-family: var(--font-sans);
  font-size: var(--text-xs);
  color: var(--dim);
  white-space: pre-wrap;
  word-break: break-word;
}
.stream-divider details { margin: 0; }
.stream-divider summary {
  cursor: pointer;
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 8px;
  font-family: var(--font-mono);
  font-size: var(--text-xs);
  color: var(--muted);
}
.stream-divider.goal {
  border-style: solid;
  border-color: var(--border);
  background: var(--rail-bg);
}
.stream-divider.goal.ok { border-color: var(--ok); }
.stream-divider.goal.warn { border-color: var(--warn); }
.stream-divider.goal.err { border-color: var(--err); }
.stream-divider .d-ok { color: var(--ok); }
.stream-divider .d-warn { color: var(--warn); }
.stream-divider .d-err { color: var(--err); }
.stream-divider .d-accent { color: var(--accent); }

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

.swarm-goal {
  font-size: var(--text-sm);
  color: var(--fg);
  margin: 4px 0 6px;
  word-break: break-word;
}
.swarm-header-meta {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 5px;
  margin-top: 4px;
}
.swarm-workers-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(220px, 1fr));
  gap: 8px;
  margin-top: 8px;
}
.swarm-worker-card {
  border: 1px solid var(--border);
  border-radius: 7px;
  background: var(--surface);
  padding: 8px 10px;
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.swarm-worker-top {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 6px;
  flex-wrap: wrap;
}
.swarm-worker-name {
  font-family: var(--font-mono);
  font-size: var(--text-sm);
  font-weight: 600;
  color: var(--fg);
  word-break: break-word;
}
.swarm-worker-pills {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 4px;
}
.swarm-worker-stats {
  font-family: var(--font-mono);
  font-size: var(--text-xs);
  color: var(--muted);
}
.swarm-diff-box {
  margin-top: 8px;
  border: 1px solid var(--border);
  border-radius: 7px;
  background: var(--code-bg);
  padding: 8px 10px;
}
.swarm-board-wrap {
  margin-top: 10px;
}
.swarm-board-feed {
  display: flex;
  flex-direction: column;
  gap: 6px;
  margin-top: 6px;
  max-height: 280px;
  overflow-y: auto;
  scrollbar-gutter: stable;
}
.swarm-board-entry {
  border: 1px solid var(--border);
  border-radius: 6px;
  background: var(--surface);
  padding: 7px 9px;
  display: flex;
  flex-direction: column;
  gap: 4px;
}
.swarm-board-head {
  display: flex;
  justify-content: space-between;
  align-items: center;
  gap: 6px;
  flex-wrap: wrap;
  font-size: var(--text-xs);
}
.swarm-board-author {
  font-family: var(--font-mono);
  font-weight: 600;
  color: var(--fg);
}
.swarm-board-mentions {
  display: flex;
  flex-wrap: wrap;
  gap: 4px;
}
.swarm-mention {
  font-family: var(--font-mono);
  font-size: var(--text-xs);
  color: var(--accent);
  background: var(--code-bg);
  border: 1px solid var(--border);
  border-radius: 4px;
  padding: 0 5px;
}
.swarm-board-body {
  font-size: var(--text-sm);
  color: var(--fg);
  white-space: pre-wrap;
  word-break: break-word;
}
.swarm-post-form {
  display: flex;
  gap: 6px;
  align-items: center;
  margin-top: 8px;
}
.swarm-post-form .input {
  flex: 1 1 auto;
  min-width: 0;
}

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
    ['/agents', 'Inspect live managed multi-harness agents and swarm'],
    ['/swarm', 'Inspect live swarm board, workers, diffs & merges'],
    ['/expand', 'Toggle all tool and verifier outputs (Ctrl+O)'],
    ['/auto-refine', 'Configure or check auto-refine [on|off|status]'],
    ['/doctor', 'Run full environment health check'],
    ['/byos', 'Inspect Antigravity, Codex, Kimi, Claude, OpenCode CLIs'],
    ['/help', 'Show available slash commands and shortcuts'],
    ['/clear', 'Clear timeline viewport (idle only)'],
    ['/new', 'Create and switch to a fresh JSONL session (idle only)'],
  ];

  const RPCS = [
    ['doctor', '{}', 'Full environment, Lean 4 & venv health check'],
    ['status', '{}', 'Daemon status, profile & pending gates'],
    ['agent.list', '{}', 'List managed multi-harness agent sessions'],
    ['swarm.status', '{}', 'Inspect active swarm goal, budget & workers'],
    ['swarm.board', '{"limit":100}', 'Read typed stigmergic swarm board entries'],
    ['swarm.diff', '{"worker":""}', 'Inspect worker worktree unified diff'],
    ['swarm.post', '{"body":"","mentions":[],"kind":"post"}', 'Post note or @mention to swarm board'],
    ['swarm.merge', '{"worker":""}', 'Merge verified worker worktree into workspace'],
    ['swarm.stop', '{}', 'Stop active swarm run'],
    ['goal.status', '{}', 'Inspect durable workspace goal state'],
    ['refine.status', '{}', 'Inspect auto-refine config, passes & verifiers'],
    ['refine.list', '{"limit":20}', 'List continual auto-refine revisions and diffs'],
    ['refine.rollback', '{"revision_id":""}', 'Roll back an auto-refine revision by ID'],
    ['list_sessions', '{}', 'List workspace JSONL sessions'],
    ['list_gates', '{}', 'List active & decided SQLite Decision Gates'],
    ['list_guards', '{}', 'Locked monotonic security & scientific guards'],
    ['workspace_diff', '{}', 'Unified workspace git diff'],
    ['list_proof_bundles', '{}', 'List sealed arah-pce-v1 proof bundles'],
    ['byos_status', '{}', 'Passive probe of Antigravity/Codex/Kimi/Claude/OpenCode CLIs'],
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
    streamNotices: [],
    goalProgress: null,
    outputsExpanded: false,
    gates: [],
    agents: [],
    agentInspect: null,
    swarmStatus: null,
    swarmBoard: [],
    swarmDiff: null,
    swarmStopConfirm: false,
    swarmBusy: false,
    swarmPostDraft: '',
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
  let activeSubagents = []; // { subagent_id, role, state, turn, active_tool, elapsed_ms, guard_blocks, ts }
  let activeRefines = []; // normalized auto_refine items emitted during active stream
  let activeStreamNotices = []; // normalized goal / compaction divider notices emitted during active stream
  let streamNoticeSeq = 0;
  let activeClient = null;
  let connectingClient = null;
  let lastFocusedBeforePalette = null;
  let streamLeafNodes = null;
  let rpcTabNodes = null;
  let agentsTabNodes = null;
  let userScrolledAway = false;
  let lastServerEntryId = '';
  let syncInFlight = null;
  let syncInFlightTurnFinished = false;
  let syncPendingOpts = null;
  let lastTurnFinishedSyncAt = 0;
  let swarmMsgSeq = 0;
  let swarmSyncTimer = null;
  const SWARM_SYNC_DEBOUNCE_MS = 150;
  const MAX_AUTO_REFINE_CARDS = 50;
  const MAX_STREAM_NOTICES = 50;
  const MAX_SWARM_BOARD_ENTRIES = 200;
  const MAX_SWARM_WORKERS = 64;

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
      { id: 'act:agents', name: 'Open Agents & Swarm Tab', desc: 'Inspect live swarm board, workers & managed agents', run: () => selectTab('agents') },
      { id: 'act:swarm', name: 'Refresh Swarm Board', desc: 'Sync swarm status, worker cards & typed board feed', run: () => { selectTab('agents'); syncSwarm(); } },
      { id: 'act:diffs', name: 'Open Diffs Tab', desc: 'Inspect live workspace unified diff', run: () => selectTab('diffs') },
      { id: 'act:proofs', name: 'Open Proofs Tab', desc: 'Audit arah-pce-v1 bundles & monotonic guards', run: () => selectTab('proofs') },
      { id: 'act:byos', name: 'Open BYOS Subscriptions', desc: 'Antigravity, Codex, Kimi, Claude, OpenCode CLI status', run: () => selectTab('byos') },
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

  function formatElapsedMs(ms) {
    const n = Number(ms);
    if (!Number.isFinite(n) || n <= 0) return '0ms';
    if (n >= 60000) {
      const totalSecs = Math.floor(n / 1000);
      const mins = Math.floor(totalSecs / 60);
      const secs = totalSecs % 60;
      return `${mins}m ${secs}s`;
    }
    if (n >= 1000) {
      const secs = Math.min(59.9, n / 1000);
      return `${secs.toFixed(1)}s`;
    }
    return `${Math.round(n)}ms`;
  }

  function formatTokenCount(n) {
    const v = Number(n);
    if (!Number.isFinite(v) || v < 0) return '';
    if (v >= 1000000) return `${(v / 1000000).toFixed(1)}M`;
    if (v >= 1000) return `${(v / 1000).toFixed(1)}k`;
    return String(Math.round(v));
  }

  function extractWriteFilePath(diffText, argsPreview) {
    const diffStr = String(diffText || '');
    for (const line of diffStr.split('\n')) {
      if (line.startsWith('+++ ')) {
        const raw = line.slice(4).trim();
        if (raw && raw !== '/dev/null') {
          return raw.startsWith('b/') ? raw.slice(2) : raw;
        }
      }
    }
    const argsStr = String(argsPreview || '').trim();
    if (!argsStr) return '';
    if (argsStr.startsWith('{')) {
      try {
        const parsed = JSON.parse(argsStr);
        if (parsed && typeof parsed.path === 'string' && parsed.path.trim()) {
          return parsed.path.trim();
        }
      } catch (_) {}
    }
    const pm = argsStr.match(/(?:^|[\s,{])"?path"?\s*[:=]\s*"?([^",\s}]+)"?/);
    if (pm && pm[1]) return pm[1];
    if (!/\s/.test(argsStr) && !argsStr.startsWith('{')) return argsStr;
    return '';
  }

  function summarizeWriteFileTool(toolName, opts) {
    if (String(toolName || '').trim().toLowerCase() !== 'write_file') return '';
    const src = (opts && typeof opts === 'object') ? opts : {};
    const candidates = [src.rawContent, src.outputFull, src.outputPreview];
    for (const raw of candidates) {
      const trimmed = String(raw || '').trim();
      if (!trimmed.startsWith('{')) continue;
      try {
        const obj = JSON.parse(trimmed);
        if (obj && typeof obj === 'object' && !Array.isArray(obj)) {
          const p = (typeof obj.path === 'string' && obj.path.trim())
            ? obj.path.trim()
            : extractWriteFilePath(obj.diff || src.diff, src.argsPreview);
          if (typeof obj.lines_before === 'number' && typeof obj.lines_after === 'number') {
            if (obj.lines_before === 0) {
              const countTag = obj.lines_after > 0 ? `+${formatLineCount(obj.lines_after)}` : '0 lines';
              return `created ${p || 'file'} (${countTag})`;
            }
            if (typeof obj.diff === 'string' && obj.diff.trim()) {
              let adds = 0, dels = 0;
              for (const l of obj.diff.split('\n')) {
                if (l.startsWith('+') && !l.startsWith('+++')) adds++;
                else if (l.startsWith('-') && !l.startsWith('---')) dels++;
              }
              return `updated ${p || 'file'} (+${adds} -${dels})`;
            }
            return `updated ${p || 'file'} (${formatLineCount(obj.lines_after)})`;
          }
        }
      } catch (_) {}
    }
    const diffSrc = String(src.diff || src.outputFull || src.outputPreview || '');
    if (diffSrc.trim()) {
      let adds = 0, dels = 0, hasDevNull = false, hasZeroOldHunk = false;
      for (const l of diffSrc.split('\n')) {
        if (l.startsWith('--- /dev/null')) hasDevNull = true;
        else if (/^@@ -0,0 \+/.test(l)) hasZeroOldHunk = true;
        else if (l.startsWith('+') && !l.startsWith('+++')) adds++;
        else if (l.startsWith('-') && !l.startsWith('---')) dels++;
      }
      const p = extractWriteFilePath(diffSrc, src.argsPreview);
      if ((hasDevNull || hasZeroOldHunk) && dels === 0) {
        const countTag = adds > 0 ? `+${formatLineCount(adds)}` : '0 lines';
        return `created ${p || 'file'} (${countTag})`;
      }
      if (adds > 0 || dels > 0) {
        return `updated ${p || 'file'} (+${adds} -${dels})`;
      }
    }
    return '';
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

    if (
      String(toolName || '').trim().toLowerCase() === 'write_file' &&
      typeof obj.path === 'string' &&
      obj.path.trim() &&
      typeof obj.lines_before === 'number' &&
      typeof obj.lines_after === 'number' &&
      obj.lines_before === 0
    ) {
      if (typeof obj.diff === 'string' && obj.diff.trim()) {
        const hdr = `# ${obj.path.trim()} (new file, ${formatLineCount(obj.lines_after)})\n`;
        return { text: hdr + obj.diff.replace(/\n$/, ''), ok: parsedOk };
      }
      return { text: `Created ${obj.path.trim()} (${formatLineCount(obj.lines_after)})`, ok: parsedOk };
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
      ? formatElapsedMs(r.elapsed_ms)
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

  function normalizeSubagentProgress(p, fallbackId) {
    const src = (p && typeof p === 'object') ? p : {};
    const subagentId = String(src.subagent_id || src.id || src.role || fallbackId || 'subagent').trim();
    const role = String(src.role || src.name || 'subagent').trim() || 'subagent';
    const state = String(src.state || src.status || 'running').trim() || 'running';
    const turn = (typeof src.turn === 'number' && Number.isFinite(src.turn)) ? src.turn : null;
    const activeTool = typeof src.active_tool === 'string' ? src.active_tool.trim() : '';
    const elapsedMs = (typeof src.elapsed_ms === 'number' && Number.isFinite(src.elapsed_ms)) ? src.elapsed_ms : 0;
    const guardBlocks = (typeof src.guard_blocks === 'number' && Number.isFinite(src.guard_blocks) && src.guard_blocks > 0)
      ? Math.floor(src.guard_blocks)
      : 0;
    const ts = typeof src.timestamp_ms === 'number' ? src.timestamp_ms : Date.now();
    return {
      subagent_id: subagentId,
      role,
      state,
      turn,
      active_tool: activeTool,
      elapsed_ms: elapsedMs,
      guard_blocks: guardBlocks,
      ts,
    };
  }

  function classifySubagentState(state) {
    const st = String(state || '').trim().toLowerCase();
    if (st === 'completed' || st === 'done' || st === 'succeeded' || st === 'finished' || st === 'ok') {
      return { glyph: '✓', cls: 't-ok' };
    }
    if (st === 'failed' || st === 'error' || st === 'cancelled' || st === 'canceled' || st === 'aborted' || st === 'timed_out' || st === 'timeout') {
      return { glyph: '✗', cls: 't-err' };
    }
    if (st === 'blocked' || st === 'waiting' || st === 'paused') {
      return { glyph: '⊘', cls: 't-warn' };
    }
    return { glyph: '⋯', cls: 't-run' };
  }

  function normalizeGoalProgress(p, tsMs) {
    const src = (p && typeof p === 'object') ? p : {};
    const rawRound = (typeof src.round === 'number' && Number.isFinite(src.round))
      ? src.round
      : ((typeof src.rounds_used === 'number' && Number.isFinite(src.rounds_used)) ? src.rounds_used : null);
    const maxRounds = (typeof src.max_rounds === 'number' && Number.isFinite(src.max_rounds)) ? src.max_rounds : null;
    const status = String(src.status || '').trim();
    const summary = String(
      src.summary || src.completion_summary || src.blocker_reason || src.objective || ''
    ).trim();
    const ts = (typeof tsMs === 'number' && Number.isFinite(tsMs))
      ? tsMs
      : ((typeof src.updated_ms === 'number' && Number.isFinite(src.updated_ms))
        ? src.updated_ms
        : ((typeof src.timestamp_ms === 'number' && Number.isFinite(src.timestamp_ms)) ? src.timestamp_ms : Date.now()));
    return { round: rawRound, max_rounds: maxRounds, status, summary, ts };
  }

  function classifyGoalTone(status) {
    const st = String(status || '').trim().toLowerCase();
    if (st === 'achieved' || st === 'completed' || st === 'converged' || st === 'passed' || st === 'done' || st === 'ok' || st === 'succeeded') {
      return 'ok';
    }
    if (st === 'failed' || st === 'error' || st === 'aborted' || st === 'cancelled' || st === 'canceled' || st === 'rejected') {
      return 'err';
    }
    if (st === 'blocked' || st === 'stalled' || st === 'paused' || st === 'retrying' || st === 'max_rounds' || st === 'budget_exceeded' || st === 'stopped') {
      return 'warn';
    }
    return 'accent';
  }

  function formatGoalLabel(gp) {
    const roundStr = gp.round !== null
      ? (gp.max_rounds !== null && gp.max_rounds > 0
        ? `Goal round ${gp.round}/${gp.max_rounds}`
        : `Goal round ${gp.round}`)
      : 'Goal';
    return gp.status ? `${roundStr} · ${gp.status}` : roundStr;
  }

  function buildGoalNoticeItem(gp) {
    streamNoticeSeq += 1;
    return {
      key: `goal_${gp.round ?? 'x'}_${gp.status || 'update'}_${streamNoticeSeq}`,
      kind: 'goal',
      label: `◆ ${formatGoalLabel(gp)}`,
      summary: gp.summary || '',
      preview: '',
      tone: classifyGoalTone(gp.status),
      ts: gp.ts || Date.now(),
    };
  }

  function buildCompactionNoticeItem(p, tsMs) {
    const src = (p && typeof p === 'object') ? p : {};
    const beforeStr = typeof src.before_tokens === 'number' ? formatTokenCount(src.before_tokens) : '';
    const afterStr = typeof src.after_tokens === 'number' ? formatTokenCount(src.after_tokens) : '';
    const tokenPart = (beforeStr && afterStr)
      ? `${beforeStr} → ${afterStr} tokens`
      : (afterStr ? `${afterStr} tokens` : '');
    const label = tokenPart ? `◆ Context compacted · ${tokenPart}` : '◆ Context compacted';
    const preview = typeof src.summary_preview === 'string' ? src.summary_preview.trim() : '';
    streamNoticeSeq += 1;
    return {
      key: `compaction_${streamNoticeSeq}_${tsMs || Date.now()}`,
      kind: 'compaction',
      label,
      summary: '',
      preview,
      tone: '',
      ts: typeof tsMs === 'number' ? tsMs : Date.now(),
    };
  }

  function buildStreamDividerEl(item, inTimeline) {
    const cls = [
      'stream-divider',
      item.kind === 'goal' ? 'goal' : 'compaction',
      item.kind === 'goal' && item.tone && item.tone !== 'accent' ? item.tone : '',
      inTimeline ? 'in-timeline' : '',
    ].filter(Boolean).join(' ');
    const wrap = mk('div', cls);
    const tsLabel = formatMsgTime(item.ts);
    const toneCls = item.tone ? 'd-' + item.tone : '';
    if (item.preview) {
      const det = document.createElement('details');
      const sum = document.createElement('summary');
      sum.appendChild(mk('span', toneCls, item.label));
      if (tsLabel) sum.appendChild(mk('span', 'mono', tsLabel));
      det.appendChild(sum);
      det.appendChild(mk('pre', 'code-pre', item.preview));
      wrap.appendChild(det);
    } else {
      const row = mk('div', 'stream-divider-row');
      row.appendChild(mk('span', toneCls, item.label));
      if (tsLabel) row.appendChild(mk('span', 'mono', tsLabel));
      wrap.appendChild(row);
      if (item.summary) {
        wrap.appendChild(mk('div', 'stream-divider-sub', item.summary));
      }
    }
    return wrap;
  }

  // =========================================================================
  // 2a-swarm. Stigmergic Swarm Normalization & Bounded Ring Buffer Helpers
  // =========================================================================
  const SWARM_BOARD_KINDS = new Set([
    'goal',
    'assignment',
    'post',
    'status',
    'artifact',
    'verification_receipt',
    'decision',
    'escalation',
  ]);

  function normalizeSwarmIsolation(raw) {
    const val = String(raw || '').trim().toLowerCase();
    if (!val) return '';
    if (val === 'git_worktree' || val === 'worktree' || val === 'worktrees') return 'worktrees';
    if (
      val === 'shared_workspace_with_leases' ||
      val === 'leases' ||
      val === 'shared_leases' ||
      val === 'shared'
    ) {
      return 'leases';
    }
    return val;
  }

  function normalizeSwarmWorker(raw, fallbackIdx) {
    const src = (raw && typeof raw === 'object') ? raw : {};
    const name = String(
      src.name || src.worker || src.worker_name || src.id || ('worker-' + (fallbackIdx + 1))
    ).trim();
    const role = String(src.role || 'author').trim().toLowerCase() || 'author';
    const status = String(src.status || src.dag_status || src.state || 'running').trim().toLowerCase() || 'running';
    const isolation = normalizeSwarmIsolation(src.isolation || src.isolation_mode || '');
    let filesChanged = 0;
    if (typeof src.files_changed === 'number' && Number.isFinite(src.files_changed) && src.files_changed >= 0) {
      filesChanged = Math.floor(src.files_changed);
    } else if (Array.isArray(src.files_changed)) {
      filesChanged = src.files_changed.length;
    } else if (Array.isArray(src.changed_files)) {
      filesChanged = src.changed_files.length;
    } else if (typeof src.changed_files_count === 'number' && Number.isFinite(src.changed_files_count) && src.changed_files_count >= 0) {
      filesChanged = Math.floor(src.changed_files_count);
    }
    const rawGuards = src.guard_blocks ?? src.guard_block_count ?? 0;
    const guardBlocks = (typeof rawGuards === 'number' && Number.isFinite(rawGuards) && rawGuards > 0)
      ? Math.floor(rawGuards)
      : 0;
    const verified = src.verified === true;
    const merged = src.merged === true;
    return {
      name,
      role,
      status,
      isolation,
      files_changed: filesChanged,
      guard_blocks: guardBlocks,
      verified,
      merged,
      branch_name: String(src.branch_name || '').trim(),
      task_id: String(src.task_id || '').trim(),
      verification_summary: String(src.verification_summary || '').trim(),
    };
  }

  function normalizeSwarmStatus(raw, prevStatus) {
    if (!raw || typeof raw !== 'object') return prevStatus || null;
    const src = (raw.swarm && typeof raw.swarm === 'object') ? raw.swarm : raw;
    const rawPrev = (prevStatus && typeof prevStatus === 'object') ? prevStatus : null;
    const incomingSwarmId = typeof src.swarm_id === 'string' ? src.swarm_id.trim() : '';
    const prevSwarmId = (rawPrev && typeof rawPrev.swarm_id === 'string') ? rawPrev.swarm_id.trim() : '';
    const prev = (incomingSwarmId && prevSwarmId && incomingSwarmId !== prevSwarmId) ? null : rawPrev;
    const hasIdentity = Boolean(
      src.swarm_id ||
      src.goal ||
      src.status ||
      Array.isArray(src.workers) ||
      (src.worker && typeof src.worker === 'object')
    );
    if (!hasIdentity && src.active === false) {
      return null;
    }
    if (!hasIdentity && !prev) {
      return null;
    }
    const swarmId = String(src.swarm_id ?? (prev ? prev.swarm_id : '')).trim();
    const goal = String(src.goal ?? (prev ? prev.goal : '')).trim();
    const rawStatus = String(src.status ?? (prev ? prev.status : '')).trim().toLowerCase();
    const status = rawStatus || (src.active === false ? 'stopped' : 'active');
    const active = typeof src.active === 'boolean'
      ? src.active
      : (status === 'active' || status === 'running');
    const iso = normalizeSwarmIsolation(src.isolation ?? src.isolation_mode ?? (prev ? prev.isolation : '')) || 'leases';
    const rawSpent = src.spent_cost_usd ?? src.budget_spent_usd ?? src.cost_spent_usd ?? (prev ? prev.spent_cost_usd : 0);
    const rawCap = src.max_cost_usd ?? src.budget_cap_usd ?? src.cost_cap_usd ?? (prev ? prev.max_cost_usd : 0);
    const spentCost = (typeof rawSpent === 'number' && Number.isFinite(rawSpent) && rawSpent >= 0) ? rawSpent : 0;
    const maxCost = (typeof rawCap === 'number' && Number.isFinite(rawCap) && rawCap >= 0) ? rawCap : 0;

    let workers = Array.isArray(prev && prev.workers) ? prev.workers.slice() : [];
    if (Array.isArray(src.workers)) {
      workers = src.workers
        .slice(0, MAX_SWARM_WORKERS)
        .map((w, idx) => normalizeSwarmWorker(w, idx));
    } else if (src.worker && typeof src.worker === 'object') {
      const nextW = normalizeSwarmWorker(src.worker, workers.length);
      const idx = workers.findIndex((w) => w.name === nextW.name);
      if (idx >= 0) {
        workers[idx] = { ...workers[idx], ...nextW };
      } else {
        workers.push(nextW);
        if (workers.length > MAX_SWARM_WORKERS) {
          workers = workers.slice(-MAX_SWARM_WORKERS);
        }
      }
    }
    return {
      active,
      swarm_id: swarmId,
      goal,
      status,
      isolation: iso,
      spent_cost_usd: spentCost,
      max_cost_usd: maxCost,
      stopped_by_user: Boolean(src.stopped_by_user ?? (prev ? prev.stopped_by_user : false)),
      workers,
    };
  }

  function extractSwarmMentions(text) {
    const out = [];
    const seen = new Set();
    const re = /(?:^|[\s,(])@([a-zA-Z0-9._-]+)/g;
    const src = String(text || '');
    let m;
    while ((m = re.exec(src)) !== null) {
      const name = m[1].trim();
      if (name && !seen.has(name)) {
        seen.add(name);
        out.push(name);
      }
    }
    return out;
  }

  function normalizeSwarmBoardEntry(raw, fallbackSeq) {
    const wrapped = (raw && typeof raw === 'object') ? raw : {};
    const src = (wrapped.entry && typeof wrapped.entry === 'object')
      ? wrapped.entry
      : ((wrapped.message && typeof wrapped.message === 'object') ? wrapped.message : wrapped);
    const swarmId = String(src.swarm_id ?? wrapped.swarm_id ?? '').trim();
    const rawKind = String(src.kind || src.entry_kind || src.type || 'post').trim().toLowerCase();
    const kind = SWARM_BOARD_KINDS.has(rawKind) ? rawKind : (rawKind || 'post');
    const author = String(src.author || src.sender || src.from || 'swarm').trim() || 'swarm';
    const body = String(src.body ?? src.text ?? src.content ?? src.message ?? '');
    const rawMentions = Array.isArray(src.mentions) ? src.mentions : null;
    const mentions = rawMentions
      ? rawMentions
          .map((m) => String(m || '').trim().replace(/^@+/, ''))
          .filter(Boolean)
      : extractSwarmMentions(body);
    const seq = (typeof src.seq === 'number' && Number.isFinite(src.seq)) ? src.seq : null;
    const rawTs = src.timestamp_ms ?? src.created_at_ms ?? src.ts ?? wrapped.timestamp_ms;
    const ts = (typeof rawTs === 'number' && Number.isFinite(rawTs)) ? rawTs : Date.now();
    const explicitId = typeof src.id === 'string' ? src.id.trim() : '';
    const id = explicitId || (
      seq !== null
        ? ('seq_' + (swarmId ? swarmId + '_' : '') + seq)
        : ('msg_' + fallbackSeq + '_' + ts)
    );
    return {
      id,
      seq,
      swarm_id: swarmId,
      kind,
      author,
      mentions,
      body,
      timestamp_ms: ts,
    };
  }

  function isSyntheticSwarmEntryId(id) {
    const s = String(id || '');
    return !s || /^msg_\d+_\d+$/.test(s) || s.startsWith('seq_');
  }

  function mergeSwarmBoardEntry(prev, next) {
    const keepPrevId = !isSyntheticSwarmEntryId(prev.id) && isSyntheticSwarmEntryId(next.id);
    const id = keepPrevId ? prev.id : (next.id || prev.id);
    const prevHasSeq = typeof prev.seq === 'number' && Number.isFinite(prev.seq) && prev.seq > 0;
    const nextHasSeq = typeof next.seq === 'number' && Number.isFinite(next.seq) && next.seq > 0;
    const seq = nextHasSeq ? next.seq : (prevHasSeq ? prev.seq : (next.seq ?? prev.seq ?? null));
    const swarmId = next.swarm_id || prev.swarm_id || '';
    const mentions = (Array.isArray(next.mentions) && next.mentions.length)
      ? next.mentions
      : (Array.isArray(prev.mentions) ? prev.mentions : []);
    const ts = (prevHasSeq && !nextHasSeq) ? prev.timestamp_ms : (next.timestamp_ms ?? prev.timestamp_ms);
    return {
      ...prev,
      ...next,
      id,
      seq,
      swarm_id: swarmId,
      mentions,
      timestamp_ms: ts,
    };
  }

  function isDuplicateSwarmBoardEntry(existing, incoming) {
    if (!existing || !incoming) return false;
    if (existing.id && incoming.id && existing.id === incoming.id) return true;
    const eSeq = (typeof existing.seq === 'number' && Number.isFinite(existing.seq) && existing.seq > 0) ? existing.seq : null;
    const iSeq = (typeof incoming.seq === 'number' && Number.isFinite(incoming.seq) && incoming.seq > 0) ? incoming.seq : null;
    const eSwarm = String(existing.swarm_id || '').trim();
    const iSwarm = String(incoming.swarm_id || '').trim();
    if (eSeq !== null && iSeq !== null && eSeq === iSeq && eSwarm === iSwarm) {
      return true;
    }
    if (eSeq !== null && iSeq !== null && eSeq !== iSeq && eSwarm === iSwarm) {
      return false;
    }
    const swarmCompatible = !eSwarm || !iSwarm || eSwarm === iSwarm;
    if (!swarmCompatible) return false;
    const sameAuthor = String(existing.author || '').trim().toLowerCase() === String(incoming.author || '').trim().toLowerCase();
    const sameKind = String(existing.kind || '').trim().toLowerCase() === String(incoming.kind || '').trim().toLowerCase();
    const sameBody = String(existing.body || '').trim() === String(incoming.body || '').trim();
    if (!sameAuthor || !sameKind || !sameBody) return false;
    const eTs = Number(existing.timestamp_ms);
    const iTs = Number(incoming.timestamp_ms);
    if (!Number.isFinite(eTs) || !Number.isFinite(iTs)) return true;
    return Math.abs(eTs - iTs) <= 2000;
  }

  function appendSwarmBoardEntries(existing, incoming) {
    const base = Array.isArray(existing) ? existing.slice() : [];
    for (const entry of (Array.isArray(incoming) ? incoming : [])) {
      if (!entry || !entry.id) continue;
      let matchIdx = -1;
      for (let i = base.length - 1; i >= 0; i--) {
        if (isDuplicateSwarmBoardEntry(base[i], entry)) {
          matchIdx = i;
          break;
        }
      }
      if (matchIdx >= 0) {
        base[matchIdx] = mergeSwarmBoardEntry(base[matchIdx], entry);
      } else {
        base.push(entry);
      }
    }
    return base.length > MAX_SWARM_BOARD_ENTRIES
      ? base.slice(-MAX_SWARM_BOARD_ENTRIES)
      : base;
  }

  function formatSwarmBudget(spent, cap) {
    const sNum = (typeof spent === 'number' && Number.isFinite(spent) && spent >= 0) ? spent : 0;
    const cNum = (typeof cap === 'number' && Number.isFinite(cap) && cap >= 0) ? cap : 0;
    const sStr = '$' + sNum.toFixed(2);
    if (cNum > 0) {
      return `${sStr} / $${cNum.toFixed(2)} USD`;
    }
    return `${sStr} / unlimited USD`;
  }

  function classifySwarmStatusPill(status) {
    const st = String(status || '').trim().toLowerCase();
    if (st === 'active' || st === 'running' || st === 'done' || st === 'completed') return 'ok';
    if (st === 'finished_unverified' || st === 'pending' || st === 'ready' || st === 'paused') return 'warn';
    if (st === 'stopped' || st === 'failed' || st === 'circuit_broken' || st === 'error') return 'err';
    return '';
  }

  function classifySwarmBoardKindPill(kind) {
    const k = String(kind || '').trim().toLowerCase();
    if (k === 'verification_receipt' || k === 'decision') return 'ok';
    if (k === 'escalation') return 'err';
    if (k === 'goal' || k === 'assignment') return 'accent';
    if (k === 'artifact' || k === 'status') return 'warn';
    return '';
  }

  // =========================================================================
  // 2b. Safe DOM Markdown & Per-File Diff Renderers
  // =========================================================================
  function parseTableCells(row) {
    const s = String(row || '').trim();
    if (!s) return [];
    const cells = [];
    let i = s.startsWith('|') ? 1 : 0;
    let cur = '';
    let codeTicks = 0;
    let endedWithPipe = false;

    while (i < s.length) {
      const ch = s[i];
      if (codeTicks > 0) {
        if (ch === '\\' && i + 1 < s.length && s[i + 1] === '|') {
          cur += '|';
          i += 2;
          endedWithPipe = false;
          continue;
        }
        if (ch === '`') {
          let ticks = 0;
          while (i + ticks < s.length && s[i + ticks] === '`') ticks++;
          cur += s.slice(i, i + ticks);
          i += ticks;
          if (ticks === codeTicks) codeTicks = 0;
          endedWithPipe = false;
          continue;
        }
        cur += ch;
        i++;
        endedWithPipe = false;
        continue;
      }

      if (ch === '\\' && i + 1 < s.length) {
        const next = s[i + 1];
        cur += next === '|' ? '|' : (ch + next);
        i += 2;
        endedWithPipe = false;
        continue;
      }

      if (ch === '`') {
        let ticks = 0;
        while (i + ticks < s.length && s[i + ticks] === '`') ticks++;
        let j = i + ticks;
        let hasClose = false;
        while (j < s.length) {
          if (s[j] === '`') {
            let ct = 0;
            while (j + ct < s.length && s[j + ct] === '`') ct++;
            if (ct === ticks) {
              hasClose = true;
              break;
            }
            j += ct;
            continue;
          }
          j++;
        }
        cur += s.slice(i, i + ticks);
        i += ticks;
        if (hasClose) codeTicks = ticks;
        endedWithPipe = false;
        continue;
      }

      if (ch === '|') {
        cells.push(cur.trim());
        cur = '';
        endedWithPipe = true;
        i++;
        continue;
      }

      cur += ch;
      endedWithPipe = false;
      i++;
    }

    if (!endedWithPipe || cur.trim().length > 0) {
      cells.push(cur.trim());
    }
    return cells;
  }

  function isTableSeparatorRow(line) {
    const t = String(line || '').trim();
    if (!t || !t.includes('|')) return false;
    const cells = parseTableCells(t);
    return cells.length > 0 && cells.every((c) => /^:?-{1,}:?$/.test(c));
  }

  function parseTableAlignments(sepLine) {
    return parseTableCells(sepLine).map((c) => {
      const left = c.startsWith(':');
      const right = c.endsWith(':');
      if (left && right) return 'center';
      if (right) return 'right';
      return 'left';
    });
  }

  function appendInlineMarkdown(parent, text, depth = 0) {
    const src = String(text || '');
    if (!src) return;
    if (depth >= 4) {
      parent.appendChild(document.createTextNode(src));
      return;
    }
    const re = /(``(?:[^`]|`(?!`))+``|`[^`]+`|\*\*(?:[^*]|\*(?!\*))+\*\*|~~(?:[^~]|~(?!~))+~~|\*[^*]+\*|\[([^\]]+)\]\((https?:\/\/[^\s)]+)\))/g;
    let last = 0;
    let m;
    while ((m = re.exec(src)) !== null) {
      if (m.index > last) parent.appendChild(document.createTextNode(src.slice(last, m.index)));
      const tok = m[0];
      if (tok.startsWith('``') && tok.endsWith('``') && tok.length > 4) {
        parent.appendChild(mk('code', '', tok.slice(2, -2).trim()));
      } else if (tok.startsWith('`')) {
        parent.appendChild(mk('code', '', tok.slice(1, -1)));
      } else if (tok.startsWith('**')) {
        const strong = document.createElement('strong');
        appendInlineMarkdown(strong, tok.slice(2, -2), depth + 1);
        parent.appendChild(strong);
      } else if (tok.startsWith('~~')) {
        const del = document.createElement('del');
        appendInlineMarkdown(del, tok.slice(2, -2), depth + 1);
        parent.appendChild(del);
      } else if (tok.startsWith('*')) {
        const em = document.createElement('em');
        appendInlineMarkdown(em, tok.slice(1, -1), depth + 1);
        parent.appendChild(em);
      } else if (tok.startsWith('[')) {
        const a = mk('a', '');
        appendInlineMarkdown(a, m[2], depth + 1);
        a.href = m[3];
        a.target = '_blank';
        a.rel = 'noopener noreferrer';
        parent.appendChild(a);
      }
      last = re.lastIndex;
    }
    if (last < src.length) parent.appendChild(document.createTextNode(src.slice(last)));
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

      // Headings (# through ######)
      const hm = trimmed.match(/^(#{1,6})\s+(.+)$/);
      if (hm) {
        const h = mk('h' + Math.min(hm[1].length, 6), '');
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

      // GFM Pipe table (escape & backtick-aware pipe splitting + inline markdown in every cell)
      if (trimmed.includes('|') && i + 1 < lines.length && isTableSeparatorRow(lines[i + 1])) {
        const headerCells = parseTableCells(lines[i]);
        const aligns = parseTableAlignments(lines[i + 1]);
        const tbl = mk('table', 'md-table');
        const thead = document.createElement('thead');
        const htr = document.createElement('tr');
        for (let ci = 0; ci < headerCells.length; ci++) {
          const th = document.createElement('th');
          if (aligns[ci] && aligns[ci] !== 'left') th.style.textAlign = aligns[ci];
          appendInlineMarkdown(th, headerCells[ci]);
          htr.appendChild(th);
        }
        thead.appendChild(htr);
        tbl.appendChild(thead);
        i += 2;
        const tbody = document.createElement('tbody');
        while (
          i < lines.length &&
          lines[i].trim() &&
          lines[i].trim().includes('|') &&
          !lines[i].trim().startsWith('```') &&
          !lines[i].trim().startsWith('#') &&
          !lines[i].trim().startsWith('>')
        ) {
          const rowCells = parseTableCells(lines[i]);
          const colCount = Math.max(headerCells.length, rowCells.length);
          const tr = document.createElement('tr');
          for (let ci = 0; ci < colCount; ci++) {
            const td = document.createElement('td');
            if (aligns[ci] && aligns[ci] !== 'left') td.style.textAlign = aligns[ci];
            appendInlineMarkdown(td, rowCells[ci] || '');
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
        !/^(#{1,6})\s+/.test(lines[i].trim()) &&
        !/^[-*+]\s+/.test(lines[i].trim()) &&
        !/^\d+\.\s+/.test(lines[i].trim()) &&
        !lines[i].trim().startsWith('> ') &&
        !(lines[i].trim().includes('|') && i + 1 < lines.length && isTableSeparatorRow(lines[i + 1]))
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

    // 3d-goal. Subtle goal progress pill in session header
    if (changed(s, prev, ['goalProgress', 'transport'])) {
      const gPill = el('goal-progress-pill');
      if (gPill) {
        const gp = s.goalProgress;
        if (gp && (gp.round !== null || gp.status)) {
          const label = formatGoalLabel(gp);
          const tone = classifyGoalTone(gp.status);
          gPill.textContent = label;
          gPill.className = 'pill mono goal-pill' + (tone ? ' ' + tone : '');
          gPill.title = gp.summary || label;
          gPill.hidden = false;
        } else {
          gPill.textContent = '';
          gPill.title = '';
          gPill.hidden = true;
        }
      }
    }

    // 3d. Center timeline entries (only rebuilt when entries or active session actually changes!)
    if (changed(s, prev, ['sessions', 'activeSessionId', 'entries', 'optimisticUserMsg', 'optimisticSteers', 'autoRefineCards', 'streamNotices', 'transport'])) {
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
      const noticesByAnchor = new Map();
      const unanchoredNotices = [];
      for (const nt of (s.streamNotices || [])) {
        const aid = nt && nt._afterEntryId ? String(nt._afterEntryId) : '';
        if (aid && committed.some((e) => String(e.id || '') === aid)) {
          if (!noticesByAnchor.has(aid)) noticesByAnchor.set(aid, []);
          noticesByAnchor.get(aid).push(nt);
        } else {
          unanchoredNotices.push(nt);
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
        unanchoredNotices.length > 0 ||
        Boolean(activeStreamText) ||
        Boolean(activeThinkingText) ||
        activeTools.length > 0 ||
        activeSubagents.length > 0 ||
        activeRefines.length > 0 ||
        activeStreamNotices.length > 0;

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
          const wfSummary = ok
            ? summarizeWriteFileTool(tname, {
                rawContent: entry.content,
                outputFull: meta.output_full,
                diff: meta.diff,
              })
            : '';
          const icon = ok ? '✓ ' : '✗ ';
          const summaryLabel = `${icon}${tname} · ${wfSummary || formatLineCount(lineCount)} · Ctrl+O`;
          sum.appendChild(mk('span', 't-label ' + (ok ? 't-ok' : 't-err'), summaryLabel));
          const rightLabel = typeof meta.elapsed_ms === 'number'
            ? formatElapsedMs(meta.elapsed_ms)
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
        if (entry.id && !entry._optimistic && noticesByAnchor.has(String(entry.id))) {
          for (const nt of noticesByAnchor.get(String(entry.id))) {
            entriesEl.appendChild(buildStreamDividerEl(nt, true));
          }
        }
      }

      for (const rc of unanchoredRefines) {
        entriesEl.appendChild(buildAutoRefineCardEl(rc, expanded));
      }
      for (const nt of unanchoredNotices) {
        entriesEl.appendChild(buildStreamDividerEl(nt, true));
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
      agents: [
        'activeTab',
        'transport',
        'agents',
        'agentInspect',
        'swarmStatus',
        'swarmBoard',
        'swarmDiff',
        'swarmStopConfirm',
        'swarmBusy',
      ],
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
      agentsTabNodes = null;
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

    // Agents tab uses persistent DOM containers so live swarm events NEVER clobber Post to Board focus!
    if (s.activeTab === 'agents') {
      rpcTabNodes = null;
      renderAgentsAndSwarmTab(body, s, prev, connected);
      return;
    }

    rpcTabNodes = null;
    agentsTabNodes = null;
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

  function renderAgentsAndSwarmTab(body, s, prev, connected) {
    const freshMount = !prev || prev.activeTab !== 'agents' || !agentsTabNodes;
    if (freshMount) {
      clearNode(body);

      const swarmSec = mk('section', 'insp-section');
      swarmSec.id = 'swarm-panel';
      const swarmHeaderWrap = mk('div', 'swarm-header');
      const swarmWorkersWrap = mk('div', 'swarm-workers-wrap');
      const swarmDiffWrap = mk('div', 'swarm-diff-box');
      swarmDiffWrap.hidden = true;
      const swarmBoardWrap = mk('div', 'swarm-board-wrap');

      const postForm = mk('form', 'swarm-post-form');
      const postInput = mk('input', 'input sm');
      postInput.type = 'text';
      postInput.id = 'swarm-post-input';
      postInput.placeholder = '@worker note or directive...';
      postInput.setAttribute('aria-label', 'Post note or @mention to swarm board');
      postInput.autocomplete = 'off';
      postInput.value = s.swarmPostDraft || '';
      postInput.addEventListener('input', () => {
        store.update({ swarmPostDraft: postInput.value });
      });
      const postBtn = mk('button', 'btn primary sm', 'Send');
      postBtn.type = 'submit';
      postBtn.id = 'swarm-post-btn';
      postForm.addEventListener('submit', (e) => {
        e.preventDefault();
        postSwarmMessage(postInput.value);
      });
      postForm.appendChild(postInput);
      postForm.appendChild(postBtn);

      swarmSec.appendChild(swarmHeaderWrap);
      swarmSec.appendChild(swarmWorkersWrap);
      swarmSec.appendChild(swarmDiffWrap);
      swarmSec.appendChild(swarmBoardWrap);
      swarmSec.appendChild(postForm);
      body.appendChild(swarmSec);

      const managedSec = mk('section', 'insp-section');
      const managedHead = mk('div', 'section-head');
      managedHead.appendChild(mk('span', '', 'Managed Multi-Harness Agents'));
      const managedHeadActs = mk('div', 'banner-actions');
      const reloadBtn = mk('button', 'btn sm', 'Reload');
      reloadBtn.type = 'button';
      reloadBtn.title = 'Reload harness detection manifests';
      reloadBtn.addEventListener('click', () => reloadAgentManifests());
      const refBtn = mk('button', 'btn sm', 'Refresh');
      refBtn.type = 'button';
      refBtn.addEventListener('click', () => syncAgents());
      managedHeadActs.appendChild(reloadBtn);
      managedHeadActs.appendChild(refBtn);
      managedHead.appendChild(managedHeadActs);
      managedSec.appendChild(managedHead);
      managedSec.appendChild(mk('div', 'meta-text', 'Live lifecycle tracking across arah-agent, Claude, Codex, Antigravity, Kimi, Pi, OpenCode, Gemini, and Cursor.'));
      const managedListWrap = mk('div', '');
      managedSec.appendChild(managedListWrap);
      body.appendChild(managedSec);

      const agentInspectWrap = mk('section', 'insp-section');
      agentInspectWrap.hidden = true;
      body.appendChild(agentInspectWrap);

      agentsTabNodes = {
        swarmHeaderWrap,
        swarmWorkersWrap,
        swarmDiffWrap,
        swarmBoardWrap,
        postInput,
        postBtn,
        reloadBtn,
        refBtn,
        managedListWrap,
        agentInspectWrap,
      };
    }

    const nodes = agentsTabNodes;
    if (document.activeElement !== nodes.postInput && nodes.postInput.value !== (s.swarmPostDraft || '')) {
      nodes.postInput.value = s.swarmPostDraft || '';
    }
    nodes.postInput.disabled = !connected || s.swarmBusy;
    nodes.postBtn.disabled = !connected || s.swarmBusy;
    nodes.reloadBtn.disabled = !connected;
    nodes.refBtn.disabled = !connected;

    // 1. Swarm header + worker cards
    if (freshMount || changed(s, prev, ['transport', 'swarmStatus', 'swarmStopConfirm', 'swarmBusy'])) {
      const sw = s.swarmStatus;
      clearNode(nodes.swarmHeaderWrap);
      const top = mk('div', 'section-head');
      top.appendChild(mk('span', '', 'Swarm Board & Workers'));
      const acts = mk('div', 'banner-actions');

      const refreshBtn = mk('button', 'btn sm', 'Refresh');
      refreshBtn.type = 'button';
      refreshBtn.disabled = !connected || s.swarmBusy;
      refreshBtn.addEventListener('click', () => syncSwarm());
      acts.appendChild(refreshBtn);

      const canStop = Boolean(sw && sw.active && sw.status !== 'stopped' && sw.status !== 'completed');
      if (s.swarmStopConfirm && canStop) {
        const confirmBtn = mk('button', 'btn danger sm', 'Confirm Stop');
        confirmBtn.type = 'button';
        confirmBtn.disabled = !connected || s.swarmBusy;
        confirmBtn.addEventListener('click', () => stopSwarmRun());
        const cancelBtn = mk('button', 'btn sm', 'Cancel');
        cancelBtn.type = 'button';
        cancelBtn.disabled = s.swarmBusy;
        cancelBtn.addEventListener('click', () => store.update({ swarmStopConfirm: false }));
        acts.appendChild(confirmBtn);
        acts.appendChild(cancelBtn);
      } else {
        const stopBtn = mk('button', 'btn danger sm', 'Stop Swarm');
        stopBtn.type = 'button';
        stopBtn.disabled = !connected || !canStop || s.swarmBusy;
        stopBtn.addEventListener('click', () => store.update({ swarmStopConfirm: true }));
        acts.appendChild(stopBtn);
      }
      top.appendChild(acts);
      nodes.swarmHeaderWrap.appendChild(top);

      if (!sw) {
        nodes.swarmHeaderWrap.appendChild(mk(
          'div',
          'meta-text',
          connected ? 'No active swarm run in this workspace.' : 'Connect E2EE to inspect live swarm workers and board.',
        ));
      } else {
        if (sw.goal) {
          nodes.swarmHeaderWrap.appendChild(mk('div', 'swarm-goal', sw.goal));
        }
        const metaRow = mk('div', 'swarm-header-meta');
        const stTone = classifySwarmStatusPill(sw.status);
        metaRow.appendChild(mk('span', 'pill mono' + (stTone ? ' ' + stTone : ''), sw.status || 'active'));
        metaRow.appendChild(mk('span', 'pill mono', sw.isolation || 'leases'));
        metaRow.appendChild(mk('span', 'pill mono', formatSwarmBudget(sw.spent_cost_usd, sw.max_cost_usd)));
        if (sw.swarm_id) {
          metaRow.appendChild(mk('span', 'meta-text mono', sw.swarm_id));
        }
        nodes.swarmHeaderWrap.appendChild(metaRow);
      }

      clearNode(nodes.swarmWorkersWrap);
      const workers = (sw && Array.isArray(sw.workers)) ? sw.workers : [];
      if (workers.length) {
        const grid = mk('div', 'swarm-workers-grid');
        for (const w of workers) {
          const card = mk('div', 'swarm-worker-card');
          card.dataset.worker = w.name;

          const wTop = mk('div', 'swarm-worker-top');
          wTop.appendChild(mk('span', 'swarm-worker-name', w.name));
          const pills = mk('div', 'swarm-worker-pills');
          pills.appendChild(mk('span', 'pill mono accent', w.role || 'author'));
          const wTone = classifySwarmStatusPill(w.status);
          pills.appendChild(mk('span', 'pill mono' + (wTone ? ' ' + wTone : ''), w.status || 'running'));
          wTop.appendChild(pills);
          card.appendChild(wTop);

          const badgesRow = mk('div', 'swarm-worker-pills');
          const verLabel = w.merged ? 'merged' : (w.verified ? 'verified' : 'awaiting verification');
          const verCls = (w.merged || w.verified) ? 'pill ok' : 'pill warn';
          badgesRow.appendChild(mk('span', verCls, verLabel));
          if (w.guard_blocks > 0) {
            badgesRow.appendChild(mk(
              'span',
              'pill warn mono',
              `${w.guard_blocks} guard block${w.guard_blocks === 1 ? '' : 's'}`,
            ));
          }
          card.appendChild(badgesRow);

          const isoText = w.isolation || (sw && sw.isolation) || 'leases';
          const filesLabel = `${w.files_changed} file${w.files_changed === 1 ? '' : 's'}`;
          const guardsLabel = `${w.guard_blocks} guard block${w.guard_blocks === 1 ? '' : 's'}`;
          card.appendChild(mk('div', 'swarm-worker-stats', `${isoText} · ${filesLabel} · ${guardsLabel}`));

          const wActs = mk('div', 'banner-actions');
          const diffBtn = mk('button', 'btn sm', 'Diff');
          diffBtn.type = 'button';
          diffBtn.disabled = !connected || s.swarmBusy;
          diffBtn.addEventListener('click', () => fetchWorkerDiff(w.name));

          const mergeBtn = mk('button', 'btn ok sm', w.merged ? 'Merged' : 'Merge');
          mergeBtn.type = 'button';
          mergeBtn.disabled = !connected || w.verified !== true || w.merged === true || s.swarmBusy;
          mergeBtn.title = w.merged
            ? 'Worker changes already merged'
            : (w.verified === true ? 'Merge verified worker patch into workspace' : 'Merge requires verified status');
          mergeBtn.addEventListener('click', () => mergeSwarmWorker(w.name));

          wActs.appendChild(diffBtn);
          wActs.appendChild(mergeBtn);
          card.appendChild(wActs);
          grid.appendChild(card);
        }
        nodes.swarmWorkersWrap.appendChild(grid);
      } else if (sw) {
        nodes.swarmWorkersWrap.appendChild(mk('div', 'meta-text', 'No workers spawned in this swarm yet.'));
      }
    }

    // 2. Worker diff preview pane
    if (freshMount || changed(s, prev, ['swarmDiff'])) {
      clearNode(nodes.swarmDiffWrap);
      if (!s.swarmDiff) {
        nodes.swarmDiffWrap.hidden = true;
      } else {
        nodes.swarmDiffWrap.hidden = false;
        const dHead = mk('div', 'section-head');
        const labelParts = [`Diff: ${s.swarmDiff.worker}`];
        if (typeof s.swarmDiff.insertions === 'number' || typeof s.swarmDiff.deletions === 'number') {
          labelParts.push(`+${s.swarmDiff.insertions || 0} -${s.swarmDiff.deletions || 0}`);
        }
        dHead.appendChild(mk('span', 'mono', labelParts.join(' · ')));
        const closeBtn = mk('button', 'btn sm', 'Clear');
        closeBtn.type = 'button';
        closeBtn.addEventListener('click', () => store.update({ swarmDiff: null }));
        dHead.appendChild(closeBtn);
        nodes.swarmDiffWrap.appendChild(dHead);
        if (s.swarmDiff.error) {
          nodes.swarmDiffWrap.appendChild(mk('div', 'meta-text', s.swarmDiff.error));
        } else {
          const pre = mk('pre', 'code-pre');
          const diffBody = String(s.swarmDiff.text || '');
          if (diffBody.trim()) {
            renderDiffLinesIntoPre(pre, diffBody);
          } else {
            pre.textContent = '(no changes in worker worktree)';
          }
          nodes.swarmDiffWrap.appendChild(pre);
        }
      }
    }

    // 3. Live typed Swarm Board feed (bounded ring buffer, strictly textContent)
    if (freshMount || changed(s, prev, ['swarmBoard', 'transport'])) {
      clearNode(nodes.swarmBoardWrap);
      const entries = Array.isArray(s.swarmBoard) ? s.swarmBoard : [];
      const bHead = mk('div', 'section-head');
      bHead.appendChild(mk('span', '', `Swarm Board (${entries.length})`));
      nodes.swarmBoardWrap.appendChild(bHead);

      const feed = mk('div', 'swarm-board-feed');
      feed.id = 'swarm-board-feed';
      if (!entries.length) {
        feed.appendChild(mk(
          'div',
          'meta-text',
          connected ? 'No swarm board entries yet.' : 'Connect E2EE to view swarm board activity.',
        ));
      } else {
        for (const entry of entries) {
          const row = mk('article', 'swarm-board-entry');
          row.dataset.kind = entry.kind || 'post';

          const head = mk('div', 'swarm-board-head');
          const left = mk('div', 'swarm-worker-pills');
          const kindTone = classifySwarmBoardKindPill(entry.kind);
          left.appendChild(mk('span', 'pill mono' + (kindTone ? ' ' + kindTone : ''), entry.kind || 'post'));
          left.appendChild(mk('span', 'swarm-board-author', entry.author || 'swarm'));
          head.appendChild(left);

          const tsText = formatMsgTime(entry.timestamp_ms);
          if (tsText) {
            head.appendChild(mk('span', 'msg-ts', tsText));
          }
          row.appendChild(head);

          if (Array.isArray(entry.mentions) && entry.mentions.length) {
            const mRow = mk('div', 'swarm-board-mentions');
            for (const mName of entry.mentions) {
              mRow.appendChild(mk('span', 'swarm-mention', '@' + mName));
            }
            row.appendChild(mRow);
          }

          row.appendChild(mk('div', 'swarm-board-body', String(entry.body || '')));
          feed.appendChild(row);
        }
      }
      nodes.swarmBoardWrap.appendChild(feed);
    }

    // 4. Managed Multi-Harness Agents list
    if (freshMount || changed(s, prev, ['transport', 'agents'])) {
      clearNode(nodes.managedListWrap);
      if (!s.agents.length) {
        nodes.managedListWrap.appendChild(mk(
          'div',
          'meta-text',
          connected ? 'No managed agents running.' : 'Connect E2EE to inspect managed agents.',
        ));
      } else {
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
          nodes.managedListWrap.appendChild(row);
        }
      }
    }

    // 5. Managed agent output/explain inspector
    if (freshMount || changed(s, prev, ['agentInspect'])) {
      clearNode(nodes.agentInspectWrap);
      if (!s.agentInspect) {
        nodes.agentInspectWrap.hidden = true;
      } else {
        nodes.agentInspectWrap.hidden = false;
        const detHead = mk('div', 'section-head');
        detHead.appendChild(mk('span', 'mono', `${s.agentInspect.mode}: ${s.agentInspect.target}`));
        const clrBtn = mk('button', 'btn sm', 'Clear');
        clrBtn.type = 'button';
        clrBtn.addEventListener('click', () => store.update({ agentInspect: null }));
        detHead.appendChild(clrBtn);
        nodes.agentInspectWrap.appendChild(detHead);
        nodes.agentInspectWrap.appendChild(mk('pre', 'code-pre', s.agentInspect.text || ''));
      }
    }
  }

  // Persistent streaming leaf (updates text/thinking/subagents/tool/auto-refine cards in-place without collapsing <details>!)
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
    const subagentsWrap = mk('div', 'subagent-list');
    subagentsWrap.hidden = true;
    const toolsWrap = mk('div', '');
    const body = mk('div', 'msg-body stream-body', '');
    leaf.appendChild(head);
    leaf.appendChild(thinkDet);
    leaf.appendChild(subagentsWrap);
    leaf.appendChild(toolsWrap);
    leaf.appendChild(body);
    streamLeafNodes = {
      leaf,
      thinkDet,
      thinkSum,
      thinkPre,
      subagentsWrap,
      toolsWrap,
      body,
      toolNodes: new Map(),
      subagentNodes: new Map(),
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
    const wfSummary = (t.done && t.ok)
      ? summarizeWriteFileTool(t.name, {
          outputFull: t.output_full,
          outputPreview: t.output_preview,
          diff: t.diff,
          argsPreview: t.args_preview,
        })
      : '';
    const runningPath = (!t.done && String(t.name || '').trim().toLowerCase() === 'write_file')
      ? extractWriteFilePath('', t.args_preview)
      : '';
    const icon = !t.done ? '⋯ ' : (t.ok ? '✓ ' : '✗ ');
    entry.left.className = 't-label ' + (!t.done ? 't-run' : (t.ok ? 't-ok' : 't-err'));
    entry.left.textContent = t.done
      ? `${icon}${t.name} · ${wfSummary || formatLineCount(lineCount)} · Ctrl+O`
      : (runningPath ? `${icon}${t.name} · ${runningPath}` : `${icon}${t.name}`);
    entry.right.textContent = t.done ? formatElapsedMs(t.elapsed_ms || 0) : 'running';
    entry.pre.hidden = !detailText;
    entry.pre.textContent = detailText;
    scrollTimelineIfPinned();
  }

  function upsertStreamSubagentRow(sa) {
    const nodes = ensureStreamLeaf();
    nodes.leaf.hidden = false;
    nodes.subagentsWrap.hidden = false;
    el('empty-state').hidden = true;
    let entry = nodes.subagentNodes.get(sa.subagent_id);
    if (!entry) {
      const row = mk('div', 'subagent-row');
      row.dataset.subagentId = sa.subagent_id;
      const main = mk('div', 'subagent-main');
      const glyph = mk('span', 'subagent-glyph t-run', '⋯');
      const roleEl = mk('span', 'subagent-role', '');
      const metaEl = mk('span', 'subagent-meta mono', '');
      const guardBadge = mk('span', 'subagent-guard-badge', '');
      guardBadge.hidden = true;
      main.appendChild(glyph);
      main.appendChild(roleEl);
      main.appendChild(metaEl);
      main.appendChild(guardBadge);

      const right = mk('div', 'subagent-right mono');
      const stateEl = mk('span', 'subagent-state', '');
      const durEl = mk('span', 'subagent-dur', '');
      right.appendChild(stateEl);
      right.appendChild(durEl);

      row.appendChild(main);
      row.appendChild(right);
      nodes.subagentsWrap.appendChild(row);
      entry = { row, glyph, roleEl, metaEl, guardBadge, stateEl, durEl };
      nodes.subagentNodes.set(sa.subagent_id, entry);
    }
    const stInfo = classifySubagentState(sa.state);
    entry.glyph.className = 'subagent-glyph ' + stInfo.cls;
    entry.glyph.textContent = stInfo.glyph;
    entry.roleEl.textContent = sa.role;
    const metaParts = [];
    if (sa.turn !== null) metaParts.push(`turn ${sa.turn}`);
    if (sa.active_tool) metaParts.push(sa.active_tool);
    entry.metaEl.textContent = metaParts.join(' · ');
    entry.metaEl.hidden = metaParts.length === 0;
    if (sa.guard_blocks > 0) {
      entry.guardBadge.hidden = false;
      entry.guardBadge.textContent = `⊘ ${sa.guard_blocks} guard block${sa.guard_blocks === 1 ? '' : 's'}`;
    } else {
      entry.guardBadge.hidden = true;
      entry.guardBadge.textContent = '';
    }
    entry.stateEl.textContent = sa.state;
    entry.durEl.textContent = formatElapsedMs(sa.elapsed_ms);
    scrollTimelineIfPinned();
  }

  function appendStreamNotice(item) {
    const s = store.getSnapshot();
    const streamActive = Boolean(
      s.turnRunning ||
      activeStreamText ||
      activeThinkingText ||
      activeTools.length ||
      activeSubagents.length ||
      activeRefines.length ||
      activeStreamNotices.length
    );
    if (streamActive) {
      const nodes = ensureStreamLeaf();
      nodes.leaf.hidden = false;
      el('empty-state').hidden = true;
      activeStreamNotices.push(item);
      nodes.toolsWrap.appendChild(buildStreamDividerEl(item, false));
      scrollTimelineIfPinned();
      return;
    }
    const anchorId = s.entries.length
      ? String(s.entries[s.entries.length - 1].id || '')
      : lastServerEntryId;
    const dk = `${anchorId}::${item.key}`;
    store.update((cur) => {
      const existing = Array.isArray(cur.streamNotices) ? cur.streamNotices : [];
      if (existing.some((n) => n._dedupKey === dk)) return cur;
      const next = [...existing, { ...item, _afterEntryId: anchorId, _dedupKey: dk }];
      return {
        ...cur,
        streamNotices: next.length > MAX_STREAM_NOTICES ? next.slice(-MAX_STREAM_NOTICES) : next,
      };
    });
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
    const hasContent = Boolean(
      activeStreamText ||
      activeThinkingText ||
      activeTools.length ||
      activeSubagents.length ||
      activeRefines.length ||
      activeStreamNotices.length
    );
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
    activeSubagents = [];
    activeRefines = [];
    activeStreamNotices = [];
    if (streamLeafNodes) {
      streamLeafNodes.toolNodes.clear();
      streamLeafNodes.subagentNodes.clear();
      streamLeafNodes.refineNodes.clear();
      clearNode(streamLeafNodes.subagentsWrap);
      streamLeafNodes.subagentsWrap.hidden = true;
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
    clearSwarmSyncTimer();
    lastServerEntryId = '';
    lastTurnFinishedSyncAt = 0;
    syncPendingOpts = null;
    store.update({ transport: 'connecting', transportError: '' });
    const client = new ArahE2eeClient(wsUrl, clean, {
      onEvent: handleLiveEvent,
      onClose: (intentional) => {
        if (connectingClient === client) connectingClient = null;
        if (activeClient === client) activeClient = null;
        clearSwarmSyncTimer();
        lastServerEntryId = '';
        lastTurnFinishedSyncAt = 0;
        syncPendingOpts = null;
        store.update({
          transport: intentional ? 'disconnected' : 'error',
          transportError: intentional ? '' : 'E2EE connection closed. Re-enter token to reconnect.',
          turnRunning: false,
          goalProgress: null,
          swarmStopConfirm: false,
          swarmBusy: false,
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
    const evTs = typeof ev.timestamp_ms === 'number'
      ? ev.timestamp_ms
      : (typeof p.timestamp_ms === 'number' ? p.timestamp_ms : Date.now());
    if (topic === 'turn.delta' && p.text) {
      activeStreamText += String(p.text);
      renderStreamTextLeaf();
    } else if (topic === 'turn.thinking' && p.text) {
      activeThinkingText += String(p.text);
      renderStreamTextLeaf();
    } else if (topic === 'subagent.progress') {
      const item = normalizeSubagentProgress(
        { ...p, timestamp_ms: evTs },
        'subagent_' + activeSubagents.length,
      );
      const idx = activeSubagents.findIndex((sa) => sa.subagent_id === item.subagent_id);
      if (idx >= 0) {
        activeSubagents[idx] = { ...activeSubagents[idx], ...item };
      } else {
        activeSubagents.push(item);
      }
      upsertStreamSubagentRow(idx >= 0 ? activeSubagents[idx] : item);
    } else if (topic === 'goal.progress') {
      const nextGoal = normalizeGoalProgress(p, evTs);
      const stLower = nextGoal.status.toLowerCase();
      if (stLower === 'cleared' || stLower === 'none' || (nextGoal.round === null && !nextGoal.status)) {
        store.update({ goalProgress: null });
      } else {
        const prevGoal = store.getSnapshot().goalProgress;
        const statusChanged = !prevGoal ||
          prevGoal.status !== nextGoal.status ||
          prevGoal.round !== nextGoal.round;
        store.update({ goalProgress: nextGoal });
        if (statusChanged) {
          appendStreamNotice(buildGoalNoticeItem(nextGoal));
        }
      }
    } else if (topic === 'turn.compaction') {
      appendStreamNotice(buildCompactionNoticeItem(p, evTs));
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
    } else if (topic === 'swarm.updated') {
      const payloadObj = (p.swarm && typeof p.swarm === 'object') ? p.swarm : p;
      const hasFullWorkers = Array.isArray(payloadObj.workers);
      store.update((cur) => {
        const prevSwarmId = (cur.swarmStatus && cur.swarmStatus.swarm_id) ? String(cur.swarmStatus.swarm_id) : '';
        const nextSwarm = normalizeSwarmStatus(p, cur.swarmStatus);
        const nextSwarmId = (nextSwarm && nextSwarm.swarm_id) ? String(nextSwarm.swarm_id) : '';
        const swarmSwitched = Boolean(prevSwarmId && nextSwarmId && prevSwarmId !== nextSwarmId);
        const stoppedOrDone = Boolean(
          nextSwarm && (nextSwarm.status === 'stopped' || nextSwarm.status === 'completed')
        );
        const nextPatch = {
          ...cur,
          swarmStatus: nextSwarm,
          swarmStopConfirm: stoppedOrDone ? false : cur.swarmStopConfirm,
        };
        if (swarmSwitched) {
          nextPatch.swarmDiff = null;
          nextPatch.swarmBoard = Array.isArray(cur.swarmBoard)
            ? cur.swarmBoard.filter((e) => e && e.swarm_id === nextSwarmId)
            : [];
        }
        return nextPatch;
      });
      if (!hasFullWorkers) {
        scheduleSwarmSync();
      }
    } else if (topic === 'swarm.message') {
      const activeSwarm = store.getSnapshot().swarmStatus;
      const activeSwarmId = (activeSwarm && activeSwarm.swarm_id) ? String(activeSwarm.swarm_id).trim() : '';
      const entry = normalizeSwarmBoardEntry(
        { swarm_id: activeSwarmId, ...p, timestamp_ms: evTs },
        swarmMsgSeq + 1,
      );
      if (activeSwarmId && entry.swarm_id && entry.swarm_id !== activeSwarmId) {
        return;
      }
      swarmMsgSeq += 1;
      store.update((cur) => {
        const curSwarmId = (cur.swarmStatus && cur.swarmStatus.swarm_id) ? String(cur.swarmStatus.swarm_id).trim() : '';
        if (curSwarmId && entry.swarm_id && entry.swarm_id !== curSwarmId) {
          return cur;
        }
        const nextBoard = appendSwarmBoardEntries(cur.swarmBoard, [entry]);
        const nextPatch = { ...cur, swarmBoard: nextBoard };
        if (entry.kind === 'escalation') {
          nextPatch.noticeBanner = `Swarm escalation from ${entry.author}: ${String(entry.body || '').slice(0, 120)}`;
          nextPatch.noticeTone = 'warn';
        }
        return nextPatch;
      });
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
      const completedNotices = activeStreamNotices.slice();
      resetStreamLeaf();
      syncAllData({ turnFinished: true, completedRefines, completedNotices });
    } else if (topic === 'session.updated') {
      if (store.getSnapshot().turnRunning) {
        syncAllData({ turnFinished: false });
      } else {
        const completedRefines = activeRefines.slice();
        const completedNotices = activeStreamNotices.slice();
        resetStreamLeaf();
        syncAllData({ turnFinished: false, completedRefines, completedNotices });
      }
    }
  }

  function mergeSyncOpts(a, b) {
    const refA = Array.isArray(a && a.completedRefines) ? a.completedRefines : [];
    const refB = Array.isArray(b && b.completedRefines) ? b.completedRefines : [];
    const notA = Array.isArray(a && a.completedNotices) ? a.completedNotices : [];
    const notB = Array.isArray(b && b.completedNotices) ? b.completedNotices : [];
    return {
      turnFinished: Boolean((a && a.turnFinished) || (b && b.turnFinished)),
      completedRefines: (refA.length || refB.length) ? [...refA, ...refB] : [],
      completedNotices: (notA.length || notB.length) ? [...notA, ...notB] : [],
    };
  }

  async function syncAllData(opts = {}) {
    if (!activeClient) return;
    const safeOpts = (opts && typeof opts === 'object' && !(typeof Event !== 'undefined' && opts instanceof Event))
      ? opts
      : {};
    const hasRefines = Array.isArray(safeOpts.completedRefines) && safeOpts.completedRefines.length > 0;
    const hasNotices = Array.isArray(safeOpts.completedNotices) && safeOpts.completedNotices.length > 0;
    if (syncInFlight) {
      if (safeOpts.turnFinished && syncInFlightTurnFinished && !hasRefines && !hasNotices) {
        return syncInFlight;
      }
      syncPendingOpts = syncPendingOpts ? mergeSyncOpts(syncPendingOpts, safeOpts) : safeOpts;
      return syncInFlight;
    }
    if (safeOpts.turnFinished && !hasRefines && !hasNotices && (Date.now() - lastTurnFinishedSyncAt) < 250) {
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
      client.call('swarm.status', {}),
      client.call('swarm.board', { limit: MAX_SWARM_BOARD_ENTRIES }),
      client.call('goal.status', {}),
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
    const swarmStatusRes = val(10);
    const swarmBoardRes = val(11);
    const goalStatusRes = val(12);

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
      patch.streamNotices = [];
      patch.goalProgress = null;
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
    if (Array.isArray(opts.completedNotices) && opts.completedNotices.length && !sessionChanged) {
      const recentTail = entries.slice(-8);
      const hasServerCompaction = recentTail.some((e) => isCompactionEntry(e));
      const anchorId = entries.length ? String(entries[entries.length - 1].id || '') : '';
      const existing = Array.isArray(latest.streamNotices) ? latest.streamNotices : [];
      const seenKeys = new Set(existing.map((n) => n._dedupKey));
      const merged = existing.slice();
      for (const n of opts.completedNotices) {
        if (n.kind === 'compaction' && hasServerCompaction) continue;
        const dk = `${anchorId}::${n.key}`;
        if (!seenKeys.has(dk)) {
          seenKeys.add(dk);
          merged.push({ ...n, _afterEntryId: anchorId, _dedupKey: dk });
        }
      }
      if (merged.length !== existing.length) {
        patch.streamNotices = merged.length > MAX_STREAM_NOTICES
          ? merged.slice(-MAX_STREAM_NOTICES)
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
    if (swarmStatusRes && typeof swarmStatusRes === 'object') {
      patch.swarmStatus = normalizeSwarmStatus(swarmStatusRes, null);
    }
    if (swarmBoardRes) {
      const rawEntries = Array.isArray(swarmBoardRes)
        ? swarmBoardRes
        : (Array.isArray(swarmBoardRes.entries)
          ? swarmBoardRes.entries
          : (Array.isArray(swarmBoardRes.messages) ? swarmBoardRes.messages : null));
      if (rawEntries) {
        patch.swarmBoard = rawEntries
          .slice(-MAX_SWARM_BOARD_ENTRIES)
          .map((item, idx) => normalizeSwarmBoardEntry(item, idx + 1));
      }
    }
    const docGoal = (doc && doc.goal && typeof doc.goal === 'object') ? doc.goal : null;
    const rpcGoal = (goalStatusRes && typeof goalStatusRes === 'object') ? goalStatusRes : null;
    const rawGoal = (docGoal && (docGoal.status || docGoal.round !== undefined || docGoal.rounds_used !== undefined))
      ? docGoal
      : (rpcGoal || docGoal);
    if (rawGoal) {
      const normGoal = normalizeGoalProgress(rawGoal, rawGoal.updated_ms);
      const stLower = normGoal.status.toLowerCase();
      if (
        stLower === 'cleared' ||
        stLower === 'none' ||
        (rawGoal.active === false && !normGoal.status) ||
        (normGoal.round === null && !normGoal.status)
      ) {
        patch.goalProgress = null;
      } else {
        patch.goalProgress = normGoal;
      }
    }
    store.update(patch);
  }

  function clearSwarmSyncTimer() {
    if (swarmSyncTimer !== null) {
      clearTimeout(swarmSyncTimer);
      swarmSyncTimer = null;
    }
  }

  function scheduleSwarmSync() {
    if (!activeClient) return;
    clearSwarmSyncTimer();
    swarmSyncTimer = setTimeout(() => {
      swarmSyncTimer = null;
      if (activeClient) syncSwarm();
    }, SWARM_SYNC_DEBOUNCE_MS);
  }

  async function syncSwarm() {
    clearSwarmSyncTimer();
    if (!activeClient) return;
    const client = activeClient;
    const results = await Promise.allSettled([
      client.call('swarm.status', {}),
      client.call('swarm.board', { limit: MAX_SWARM_BOARD_ENTRIES }),
    ]);
    if (client !== activeClient) return;
    const stRes = results[0].status === 'fulfilled' ? results[0].value : null;
    const bdRes = results[1].status === 'fulfilled' ? results[1].value : null;
    const patch = {};
    if (stRes && typeof stRes === 'object') {
      patch.swarmStatus = normalizeSwarmStatus(stRes, null);
    }
    if (bdRes) {
      const rawEntries = Array.isArray(bdRes)
        ? bdRes
        : (Array.isArray(bdRes.entries)
          ? bdRes.entries
          : (Array.isArray(bdRes.messages) ? bdRes.messages : null));
      if (rawEntries) {
        patch.swarmBoard = rawEntries
          .slice(-MAX_SWARM_BOARD_ENTRIES)
          .map((item, idx) => normalizeSwarmBoardEntry(item, idx + 1));
      }
    }
    if (Object.keys(patch).length) {
      store.update(patch);
    }
  }

  async function fetchWorkerDiff(workerName) {
    if (!activeClient || !workerName) return;
    try {
      const res = await activeClient.call('swarm.diff', { worker: workerName });
      const text = (res && typeof res.unified_diff === 'string')
        ? res.unified_diff
        : ((res && typeof res.diff === 'string') ? res.diff : '');
      store.update({
        swarmDiff: {
          worker: workerName,
          text,
          insertions: res && typeof res.insertions === 'number' ? res.insertions : null,
          deletions: res && typeof res.deletions === 'number' ? res.deletions : null,
          error: '',
        },
      });
    } catch (err) {
      store.update({
        swarmDiff: {
          worker: workerName,
          text: '',
          insertions: null,
          deletions: null,
          error: 'Failed to load worker diff: ' + String((err && err.message) || err),
        },
      });
    }
  }

  async function mergeSwarmWorker(workerName) {
    if (!activeClient || !workerName) return;
    const snap = store.getSnapshot();
    const workers = (snap.swarmStatus && Array.isArray(snap.swarmStatus.workers))
      ? snap.swarmStatus.workers
      : [];
    const target = workers.find((w) => w.name === workerName);
    if (!target || target.verified !== true) {
      store.update({
        noticeBanner: `Cannot merge ${workerName}: worker is awaiting verification.`,
        noticeTone: 'warn',
      });
      return;
    }
    store.update({ swarmBusy: true });
    try {
      const res = await activeClient.call('swarm.merge', { worker: workerName });
      const outcome = String((res && res.outcome) || 'merged').toLowerCase();
      if (outcome === 'conflict') {
        const rescue = res && res.rescue_branch ? ` (rescue branch: ${res.rescue_branch})` : '';
        store.update({
          noticeBanner: `Merge conflict for ${workerName}${rescue}. ${String((res && res.message) || '')}`.trim(),
          noticeTone: 'warn',
        });
      } else if (outcome === 'no_changes') {
        store.update({
          noticeBanner: `Worker ${workerName} has no changes to merge.`,
          noticeTone: '',
        });
      } else {
        const sha = res && res.merged_sha ? ` (${String(res.merged_sha).slice(0, 8)})` : '';
        store.update({
          noticeBanner: `Merged verified worker ${workerName}${sha}.`,
          noticeTone: 'ok',
        });
      }
      await Promise.all([syncSwarm(), syncDiff()]);
    } catch (err) {
      store.update({
        noticeBanner: `Failed to merge ${workerName}: ` + String((err && err.message) || err),
        noticeTone: 'err',
      });
    } finally {
      store.update({ swarmBusy: false });
    }
  }

  async function postSwarmMessage(rawBody) {
    if (!activeClient) return;
    const body = String(rawBody || '').trim();
    if (!body) return;
    const mentions = extractSwarmMentions(body);
    store.update({ swarmBusy: true });
    try {
      const res = await activeClient.call('swarm.post', {
        body,
        mentions,
        kind: 'post',
        author: 'user',
      });
      store.update((cur) => {
        const next = { ...cur, swarmPostDraft: '' };
        if (res && typeof res === 'object' && (res.id || res.entry || res.body || res.seq !== undefined)) {
          swarmMsgSeq += 1;
          const activeSwarmId = (cur.swarmStatus && cur.swarmStatus.swarm_id) ? String(cur.swarmStatus.swarm_id) : '';
          const entry = normalizeSwarmBoardEntry({ swarm_id: activeSwarmId, ...res }, swarmMsgSeq);
          next.swarmBoard = appendSwarmBoardEntries(cur.swarmBoard, [entry]);
        }
        return next;
      });
      if (agentsTabNodes && agentsTabNodes.postInput) {
        agentsTabNodes.postInput.value = '';
      }
      await syncSwarm();
    } catch (err) {
      store.update({
        noticeBanner: 'Failed to post to swarm board: ' + String((err && err.message) || err),
        noticeTone: 'err',
      });
    } finally {
      store.update({ swarmBusy: false });
    }
  }

  async function stopSwarmRun() {
    if (!activeClient) return;
    store.update({ swarmBusy: true, swarmStopConfirm: false });
    try {
      await activeClient.call('swarm.stop', {});
      store.update({
        noticeBanner: 'Swarm stop requested.',
        noticeTone: 'warn',
      });
      await syncSwarm();
    } catch (err) {
      store.update({
        noticeBanner: 'Failed to stop swarm: ' + String((err && err.message) || err),
        noticeTone: 'err',
      });
    } finally {
      store.update({ swarmBusy: false });
    }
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
        streamNotices: [],
        goalProgress: null,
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
        streamNotices: [],
        goalProgress: null,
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
    if (cmd === '/agents') { clearDraft(); selectTab('agents'); await Promise.all([syncAgents(), syncSwarm()]); return true; }
    if (cmd === '/swarm') { clearDraft(); selectTab('agents'); await Promise.all([syncSwarm(), syncAgents()]); return true; }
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
        noticeBanner: 'Commands: /diff, /gates, /agents, /swarm, /verify, /byos, /doctor, /expand (Ctrl+O), /auto-refine [on|off|status], /help. Idle only: /clear, /new. Palette: Ctrl+K.',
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
        streamNotices: [],
        goalProgress: null,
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
      const completedNotices = activeStreamNotices.slice();
      resetStreamLeaf();
      store.update({ turnRunning: false });
      await syncAllData({ turnFinished: true, completedRefines, completedNotices });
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

  // Optional test-only hook (100% inert in browsers) for Node DOM verification
  if (typeof globalThis !== 'undefined' && globalThis.__ARAH_EXPORT_TEST_API__) {
    globalThis.__ARAH_TEST_API__ = {
      store,
      handleLiveEvent,
      setClient: (c) => { activeClient = c; },
      syncAllData,
      syncSwarm,
      postSwarmMessage,
      fetchWorkerDiff,
      mergeSwarmWorker,
      stopSwarmRun,
      selectTab,
      renderMarkdownDom,
      normalizeSwarmStatus,
      normalizeSwarmBoardEntry,
      appendSwarmBoardEntries,
      formatElapsedMs,
      summarizeWriteFileTool,
      SWARM_SYNC_DEBOUNCE_MS,
      MAX_SWARM_BOARD_ENTRIES,
      MAX_SWARM_WORKERS,
    };
  }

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
        appInfo: { name: 'arah-agent-console', version: '0.5.2' },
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
