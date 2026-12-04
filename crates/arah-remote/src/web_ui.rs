//! Zero-build responsive Web & Mobile remote console served directly by `ArahDaemon`.

pub const WEB_CONSOLE_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>arah-agent — Remote Control Console</title>
<style>
  :root {
    --bg: #0b0e14; --panel: #131822; --border: #232c3d;
    --text: #e6edf5; --muted: #8b9bb4; --accent: #59c2ff; --ok: #3ad996; --warn: #ffb454;
  }
  * { box-sizing: border-box; }
  body { margin: 0; font-family: ui-sans-serif, system-ui, -apple-system, sans-serif; background: var(--bg); color: var(--text); }
  header { display: flex; align-items: center; justify-content: space-between; padding: 14px 20px; border-bottom: 1px solid var(--border); background: var(--panel); }
  .brand { font-weight: 700; letter-spacing: 0.03em; display: flex; align-items: center; gap: 10px; }
  .pill { font-size: 12px; padding: 3px 9px; border-radius: 999px; border: 1px solid var(--border); color: var(--ok); }
  main { max-width: 1040px; margin: 20px auto; padding: 0 16px; display: grid; gap: 16px; grid-template-columns: repeat(auto-fit, minmax(300px, 1fr)); }
  .card { background: var(--panel); border: 1px solid var(--border); border-radius: 12px; padding: 16px; }
  h2 { margin: 0 0 10px 0; font-size: 15px; color: var(--accent); text-transform: uppercase; letter-spacing: 0.06em; }
  pre { background: #090c11; padding: 12px; border-radius: 8px; overflow-x: auto; font-size: 12px; color: var(--muted); }
  code { color: var(--accent); }
  .meta { font-size: 13px; color: var(--muted); line-height: 1.5; }
</style>
</head>
<body>
  <header>
    <div class="brand">arah-agent <span class="pill">E2EE v2 · Private-by-Default</span></div>
    <div class="meta" id="health">Checking daemon...</div>
  </header>
  <main>
    <section class="card">
      <h2>Daemon Status</h2>
      <pre id="status-json">Loading /health ...</pre>
    </section>
    <section class="card">
      <h2>Encrypted CLI Connect</h2>
      <p class="meta">Connect from laptop, workstation, or phone SSH/Tailscale using a pairing token or single-use peer ticket:</p>
      <pre>arah-agent connect --url ws://&lt;host&gt;:&lt;port&gt;/ws --token &lt;PAIRING_TOKEN&gt;</pre>
      <p class="meta">Protocol: <code>arah-e2ee-v2</code> (X25519 + HKDF-SHA256 + AES-256-GCM directional replay-proof frames).</p>
    </section>
  </main>
  <script>
    fetch('/health').then(r => r.json()).then(data => {
      document.getElementById('status-json').textContent = JSON.stringify(data, null, 2);
      document.getElementById('health').textContent = data.shutting_down ? 'Shutting down (503)' : 'Online · ' + (data.profile || 'core');
    }).catch(e => {
      document.getElementById('health').textContent = 'Unavailable: ' + e;
    });
  </script>
</body>
</html>
"#;
