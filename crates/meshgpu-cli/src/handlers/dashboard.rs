use axum::response::Html;

/// Serve the self-contained mesh dashboard. The page is static HTML/CSS/JS
/// with no external dependencies; it polls `/v1/status` for live data. Served
/// unauthenticated (it contains no secrets), but the `/v1/status` data it
/// fetches is subject to the same optional API-key auth as the rest of the
/// API; the page prompts for the key and stores it for the session when a
/// request comes back 401.
pub async fn dashboard() -> Html<&'static str> {
    Html(DASHBOARD_HTML)
}

const DASHBOARD_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>MeshGPU Dashboard</title>
<style>
  :root {
    --bg: #f6f7f9; --card: #fff; --fg: #1b1f24; --muted: #6b7480;
    --border: #e3e6ea; --accent: #2f6feb; --ok: #1a7f37; --bad: #c1341a;
    --chip: #eef1f5;
  }
  @media (prefers-color-scheme: dark) {
    :root {
      --bg: #0f1215; --card: #171b20; --fg: #e6e9ed; --muted: #9aa4af;
      --border: #262c33; --accent: #5b8cff; --ok: #3fb950; --bad: #f0603a;
      --chip: #222932;
    }
  }
  * { box-sizing: border-box; }
  body { margin: 0; background: var(--bg); color: var(--fg);
    font: 14px/1.5 system-ui, -apple-system, Segoe UI, Roboto, sans-serif; }
  header { display: flex; align-items: baseline; gap: 16px; flex-wrap: wrap;
    padding: 18px 22px; border-bottom: 1px solid var(--border); }
  h1 { font-size: 18px; margin: 0; }
  h2 { font-size: 14px; text-transform: uppercase; letter-spacing: .04em;
    color: var(--muted); margin: 0 0 10px; }
  main { padding: 22px; max-width: 1100px; margin: 0 auto; display: grid;
    gap: 22px; }
  .badges { display: flex; gap: 8px; flex-wrap: wrap; margin-left: auto; }
  .chip { background: var(--chip); border: 1px solid var(--border);
    border-radius: 999px; padding: 2px 10px; font-size: 12px; color: var(--muted); }
  .card { background: var(--card); border: 1px solid var(--border);
    border-radius: 10px; padding: 16px; overflow-x: auto; }
  table { width: 100%; border-collapse: collapse; font-variant-numeric: tabular-nums; }
  th, td { text-align: left; padding: 7px 10px; border-bottom: 1px solid var(--border);
    white-space: nowrap; }
  th { color: var(--muted); font-weight: 600; font-size: 12px;
    text-transform: uppercase; letter-spacing: .03em; }
  tr:last-child td { border-bottom: none; }
  .dot { display: inline-block; width: 8px; height: 8px; border-radius: 50%; }
  .dot.up { background: var(--ok); } .dot.down { background: var(--bad); }
  .ok { color: var(--ok); } .bad { color: var(--bad); }
  .muted { color: var(--muted); }
  .empty { color: var(--muted); padding: 8px 2px; }
  .tags span { background: var(--chip); border-radius: 5px; padding: 1px 6px;
    margin: 0 4px 4px 0; display: inline-block; font-size: 12px; }
  #auth { display: none; gap: 8px; align-items: center; }
  #auth input { padding: 5px 8px; border: 1px solid var(--border);
    border-radius: 6px; background: var(--card); color: var(--fg); }
  button { padding: 5px 12px; border: 1px solid var(--border); border-radius: 6px;
    background: var(--accent); color: #fff; cursor: pointer; }
  #err { color: var(--bad); }
  code { background: var(--chip); padding: 1px 5px; border-radius: 4px; }
  textarea, select { width: 100%; padding: 6px 8px; border: 1px solid var(--border);
    border-radius: 6px; background: var(--bg); color: var(--fg); font: inherit; }
  textarea { resize: vertical; }
  .pg-row { display: flex; gap: 8px; margin-bottom: 8px; }
  .pg-row select, .pg-row input { flex: 1; }
  .pg-row input { padding: 6px 8px; border: 1px solid var(--border);
    border-radius: 6px; background: var(--bg); color: var(--fg); font: inherit; }
  .pg-row button { flex: 0 0 auto; }
  button:disabled { opacity: .6; cursor: default; }
  .pg-out { margin-top: 10px; white-space: pre-wrap; word-break: break-word;
    min-height: 1.4em; }
  .pg-out.err { color: var(--bad); }
  .pg-out.muted { color: var(--muted); }
  .pg-out.ok { color: var(--ok); }
  button.mini { padding: 2px 9px; font-size: 12px; background: var(--chip);
    color: var(--fg); }
  .invite-code { font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    word-break: break-all; user-select: all; color: var(--fg); }
</style>
</head>
<body>
<header>
  <h1>MeshGPU <span class="muted" id="node"></span></h1>
  <div class="badges" id="badges"></div>
  <div id="auth">
    <input id="key" type="password" placeholder="API key" autocomplete="off">
    <button id="save">Connect</button>
  </div>
</header>
<main>
  <div id="err"></div>
  <section class="card" id="playground">
    <h2>Chat playground</h2>
    <div class="pg-row">
      <select id="pg-model"></select>
      <button id="pg-send">Send</button>
      <button id="pg-stop" style="display:none">Stop</button>
    </div>
    <textarea id="pg-input" rows="3"
      placeholder="Ask the mesh something, then Send (or Ctrl/Cmd+Enter)"></textarea>
    <div id="pg-out" class="pg-out muted">Pick a model and send a prompt to smoke-test the mesh.</div>
  </section>
  <section class="card">
    <h2>Peers</h2>
    <div class="pg-row">
      <input id="peer-invite" type="text" autocomplete="off"
        placeholder="Paste a peer invite (mesh3-...) to connect at runtime">
      <button id="peer-add">Add peer</button>
      <button id="invite-show">Show invite</button>
    </div>
    <div id="peer-add-out" class="pg-out muted" style="display:none;margin-top:0;margin-bottom:10px"></div>
    <div id="invite-out" class="pg-out muted" style="display:none;margin-top:0;margin-bottom:10px"></div>
    <div id="peers"></div>
  </section>
  <section class="card">
    <h2>Models</h2>
    <div id="models"></div>
  </section>
  <section class="card" id="keys-card" style="display:none">
    <h2>API keys</h2>
    <div id="keys"></div>
  </section>
  <section class="card" id="trust-card" style="display:none">
    <h2>Trust policy</h2>
    <div class="pg-row">
      <span id="trust-default" class="muted" style="align-self:center"></span>
      <button id="trust-toggle">Toggle</button>
    </div>
    <div id="trust-out" class="pg-out muted" style="display:none;margin-top:0;margin-bottom:10px"></div>
    <div id="trust-grants"></div>
  </section>
  <section class="card">
    <h2>Recent routing decisions</h2>
    <div id="routes"></div>
  </section>
  <p class="muted" id="foot"></p>
</main>
<script>
const $ = (id) => document.getElementById(id);
// Escapes quotes as well as angle brackets, because several call sites build
// values inside double-quoted HTML attributes (the per-row Remove and Revoke
// buttons). Escaping only &<> there let a value containing a quote close the
// attribute early and inject its own, including event handlers.
const esc = (s) => String(s).replace(/[&<>"']/g, c => (
  {'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
let keyNeeded = false;

function authHeaders() {
  const k = sessionStorage.getItem('meshgpu_key');
  return k ? { 'Authorization': 'Bearer ' + k } : {};
}

function table(cols, rows) {
  if (!rows.length) return '<div class="empty">None.</div>';
  const head = cols.map(c => '<th>' + esc(c.label) + '</th>').join('');
  const body = rows.map(r =>
    '<tr>' + cols.map(c => '<td>' + c.cell(r) + '</td>').join('') + '</tr>').join('');
  return '<table><thead><tr>' + head + '</tr></thead><tbody>' + body + '</tbody></table>';
}

function ago(secs) {
  if (!secs) return '';
  const d = Math.max(0, Math.floor(Date.now()/1000) - secs);
  if (d < 60) return d + 's ago';
  if (d < 3600) return Math.floor(d/60) + 'm ago';
  return Math.floor(d/3600) + 'h ago';
}

function render(s) {
  $('node').textContent = s.node_name ? '· ' + s.node_name : '';
  $('badges').innerHTML =
    '<span class="chip"><span class="dot ' + (s.mesh_active?'up':'down') + '"></span> ' +
      (s.mesh_active ? 'mesh active' : 'mesh off') + '</span>' +
    '<span class="chip">' + s.peer_count + ' peer' + (s.peer_count===1?'':'s') + '</span>' +
    '<span class="chip">' + s.total_mesh_requests + ' mesh requests</span>';

  $('peers').innerHTML = table([
    { label: 'Node', cell: p => esc(p.node_name) },
    { label: 'Address', cell: p => '<span class="muted">' + esc(p.addr) + '</span>' },
    { label: 'Models', cell: p => p.model_count },
    { label: 'Score', cell: p => p.routing_score },
    { label: 'OK', cell: p => '<span class="ok">' + p.metrics.successes + '</span>' },
    { label: 'Fail', cell: p => '<span class="bad">' + p.metrics.failures + '</span>' },
    { label: 'Active', cell: p => p.metrics.active_requests },
    { label: 'Avg ms', cell: p => Math.round(p.metrics.avg_latency_ms) },
    { label: '', cell: p => '<button class="mini" data-remove-peer="' + esc(p.fingerprint) + '">Remove</button>' },
  ], s.peers || []);

  const models = (s.local_models || []).map(m => ({ model: m, where: 'local' }))
    .concat((s.mesh_models || []).map(m => ({ model: m.model, where: 'mesh:' + m.peer })));
  $('models').innerHTML = table([
    { label: 'Model', cell: m => esc(m.model) },
    { label: 'Served by', cell: m => '<span class="tags"><span>' + esc(m.where) + '</span></span>' },
  ], models);
  pgUpdateModels(models);

  // Per-key usage, only when the proxy has API-key auth configured.
  const keys = s.auth_keys || [];
  $('keys-card').style.display = keys.length ? '' : 'none';
  if (keys.length) {
    $('keys').innerHTML = table([
      { label: 'Key', cell: k => esc(k.name) },
      { label: 'Requests', cell: k => k.requests },
      { label: 'Prompt tokens', cell: k => k.prompt_tokens },
      { label: 'Completion tokens', cell: k => k.completion_tokens },
      { label: 'Rate limit', cell: k => k.rate_per_minute != null
          ? esc(k.rate_per_minute) + '/min'
          : '<span class="muted">none</span>' },
    ], keys);
  }

  $('routes').innerHTML = table([
    { label: 'When', cell: r => '<span class="muted">' + ago(r.unix_secs) + '</span>' },
    { label: 'Model', cell: r => esc(r.model) },
    { label: 'Routed to', cell: r => esc(r.peer) },
    { label: 'Score', cell: r => r.score },
    { label: 'Result', cell: r => r.ok ? '<span class="ok">ok</span>' : '<span class="bad">failed</span>' },
  ], s.recent_routes || []);

  $('foot').textContent = 'Updated ' + new Date().toLocaleTimeString() + ' · refreshes every 3s';
}

async function refresh() {
  try {
    const resp = await fetch('/v1/status', { headers: authHeaders() });
    if (resp.status === 401) { showAuth(true); return; }
    if (!resp.ok) { $('err').textContent = 'Status ' + resp.status; return; }
    showAuth(false);
    $('err').textContent = '';
    render(await resp.json());
  } catch (e) {
    $('err').textContent = 'Cannot reach the proxy.';
  }
}

function showAuth(on) {
  keyNeeded = on;
  $('auth').style.display = on ? 'flex' : 'none';
  if (on) $('err').textContent = 'This proxy requires an API key.';
}

$('save').addEventListener('click', () => {
  const v = $('key').value.trim();
  if (v) { sessionStorage.setItem('meshgpu_key', v); $('key').value = ''; refresh(); }
});
$('key').addEventListener('keydown', e => { if (e.key === 'Enter') $('save').click(); });

// ── Chat playground ──
// Populate the model picker from the same merged model list the Models table
// renders, but only rebuild when the set actually changes so the operator's
// current selection and focus survive the 3s refresh.
function pgUpdateModels(models) {
  const sel = $('pg-model');
  const names = [...new Set(models.map(m => m.model))];
  const existing = Array.from(sel.options).map(o => o.value);
  const same = names.length === existing.length && names.every((n, i) => n === existing[i]);
  if (same) return;
  const current = sel.value;
  sel.innerHTML = names.map(n => '<option value="' + esc(n) + '">' + esc(n) + '</option>').join('');
  if (names.includes(current)) sel.value = current;
}

let pgAbort = null;

async function pgSend() {
  const model = $('pg-model').value;
  const content = $('pg-input').value.trim();
  const out = $('pg-out');
  if (!model) { out.className = 'pg-out err'; out.textContent = 'No model available on the mesh yet.'; return; }
  if (!content) { $('pg-input').focus(); return; }

  out.className = 'pg-out muted';
  out.textContent = '…';
  $('pg-send').style.display = 'none';
  $('pg-stop').style.display = '';
  pgAbort = new AbortController();

  try {
    const resp = await fetch('/v1/chat/completions', {
      method: 'POST',
      headers: Object.assign({ 'Content-Type': 'application/json' }, authHeaders()),
      body: JSON.stringify({ model, messages: [{ role: 'user', content }], stream: true }),
      signal: pgAbort.signal,
    });
    if (resp.status === 401) { showAuth(true); out.className = 'pg-out err'; out.textContent = 'This proxy requires an API key.'; return; }
    if (!resp.ok) {
      let msg = 'Error ' + resp.status;
      try { const j = await resp.json(); if (j.error && j.error.message) msg = j.error.message; } catch (e) {}
      out.className = 'pg-out err'; out.textContent = msg; return;
    }

    out.className = 'pg-out'; out.textContent = '';
    const reader = resp.body.getReader();
    const dec = new TextDecoder();
    let buf = '';
    let got = false;
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      buf += dec.decode(value, { stream: true });
      let nl;
      while ((nl = buf.indexOf('\n')) >= 0) {
        const line = buf.slice(0, nl).trim();
        buf = buf.slice(nl + 1);
        if (!line.startsWith('data:')) continue;
        const data = line.slice(5).trim();
        if (data === '[DONE]') { buf = ''; break; }
        try {
          const j = JSON.parse(data);
          const delta = j.choices && j.choices[0] && j.choices[0].delta && j.choices[0].delta.content;
          if (delta) { out.textContent += delta; got = true; }
        } catch (e) {}
      }
    }
    if (!got) { out.className = 'pg-out muted'; out.textContent = '(no content returned)'; }
  } catch (e) {
    if (e.name === 'AbortError') {
      out.className = 'pg-out muted';
      out.textContent = (out.textContent || '') + '\n(stopped)';
    } else {
      out.className = 'pg-out err';
      out.textContent = 'Request failed: ' + e.message;
    }
  } finally {
    pgAbort = null;
    $('pg-send').style.display = '';
    $('pg-stop').style.display = 'none';
  }
}

$('pg-send').addEventListener('click', pgSend);
$('pg-stop').addEventListener('click', () => { if (pgAbort) pgAbort.abort(); });
$('pg-input').addEventListener('keydown', e => {
  if ((e.metaKey || e.ctrlKey) && e.key === 'Enter') { e.preventDefault(); pgSend(); }
});

// ── Add a peer at runtime (POST /v1/peers) ──
async function addPeer() {
  const invite = $('peer-invite').value.trim();
  const out = $('peer-add-out');
  if (!invite) { $('peer-invite').focus(); return; }
  out.style.display = '';
  out.className = 'pg-out muted';
  out.textContent = 'Connecting…';
  $('peer-add').disabled = true;
  try {
    const resp = await fetch('/v1/peers', {
      method: 'POST',
      headers: Object.assign({ 'Content-Type': 'application/json' }, authHeaders()),
      body: JSON.stringify({ invite }),
    });
    if (resp.status === 401) {
      showAuth(true);
      out.className = 'pg-out err';
      out.textContent = 'This proxy requires an API key.';
      return;
    }
    const j = await resp.json().catch(() => ({}));
    if (!resp.ok) {
      out.className = 'pg-out err';
      out.textContent = (j.error && j.error.message) ? j.error.message : ('Error ' + resp.status);
      return;
    }
    out.className = 'pg-out ok';
    out.textContent = 'Connected to peer ' + (j.fingerprint || '') + '.';
    $('peer-invite').value = '';
    refresh();
  } catch (e) {
    out.className = 'pg-out err';
    out.textContent = 'Request failed: ' + e.message;
  } finally {
    $('peer-add').disabled = false;
  }
}

$('peer-add').addEventListener('click', addPeer);
$('peer-invite').addEventListener('keydown', e => { if (e.key === 'Enter') addPeer(); });

// ── Show this node's invite (POST /v1/invite) ──
async function showInvite() {
  const out = $('invite-out');
  out.style.display = '';
  out.className = 'pg-out muted';
  out.textContent = 'Generating…';
  try {
    const resp = await fetch('/v1/invite', {
      method: 'POST',
      headers: Object.assign({ 'Content-Type': 'application/json' }, authHeaders()),
      body: '{}',
    });
    if (resp.status === 401) { showAuth(true); out.className = 'pg-out err'; out.textContent = 'This proxy requires an API key.'; return; }
    const j = await resp.json().catch(() => ({}));
    if (!resp.ok) {
      out.className = 'pg-out err';
      out.textContent = (j.error && j.error.message) ? j.error.message : ('Error ' + resp.status);
      return;
    }
    out.className = 'pg-out';
    out.innerHTML = 'Invite (advertises ' + esc(j.addr) + '): <span class="invite-code">' + esc(j.invite) + '</span>';
  } catch (e) {
    out.className = 'pg-out err';
    out.textContent = 'Request failed: ' + e.message;
  }
}
$('invite-show').addEventListener('click', showInvite);

// ── Remove a peer (DELETE /v1/peers/{fingerprint}) via table delegation ──
$('peers').addEventListener('click', async (e) => {
  const fp = e.target && e.target.getAttribute && e.target.getAttribute('data-remove-peer');
  if (!fp) return;
  if (!confirm('Disconnect and forget peer ' + fp + '?')) return;
  e.target.disabled = true;
  try {
    const resp = await fetch('/v1/peers/' + encodeURIComponent(fp), {
      method: 'DELETE',
      headers: authHeaders(),
    });
    if (resp.status === 401) { showAuth(true); return; }
    refresh();
  } catch (err) {
    $('err').textContent = 'Could not remove peer: ' + err.message;
  }
});

// ── Trust policy: view + edit (GET/POST /v1/trust) ──
let trustDefaultAllow = true;

async function refreshTrust() {
  try {
    const resp = await fetch('/v1/trust', { headers: authHeaders() });
    if (!resp.ok) { $('trust-card').style.display = 'none'; return; }
    const p = await resp.json();
    $('trust-card').style.display = '';
    trustDefaultAllow = !!p.default_allow;
    $('trust-default').textContent = 'Peers without a grant are '
      + (trustDefaultAllow ? 'ALLOWED' : 'DENIED') + ' by default.';
    const grants = p.grants || [];
    $('trust-grants').innerHTML = table([
      { label: 'Peer', cell: g => '<span class="muted">' + esc((g.peer || '').slice(0, 16)) + '…</span>' },
      { label: 'Models', cell: g => (g.models && g.models.length) ? esc(g.models.join(', ')) : '<span class="bad">deny-all</span>' },
      { label: 'Rate', cell: g => g.rate_per_minute != null ? esc(g.rate_per_minute) + '/min' : '<span class="muted">none</span>' },
      { label: 'Note', cell: g => g.note ? esc(g.note) : '' },
      { label: '', cell: g => '<button class="mini" data-revoke-peer="' + esc(g.peer) + '">Revoke</button>' },
    ], grants);
  } catch (e) {
    $('trust-card').style.display = 'none';
  }
}

async function trustEdit(payload) {
  const out = $('trust-out');
  out.style.display = '';
  out.className = 'pg-out muted';
  out.textContent = 'Applying…';
  try {
    const resp = await fetch('/v1/trust', {
      method: 'POST',
      headers: Object.assign({ 'Content-Type': 'application/json' }, authHeaders()),
      body: JSON.stringify(payload),
    });
    if (resp.status === 401) { showAuth(true); out.className = 'pg-out err'; out.textContent = 'This proxy requires an API key.'; return; }
    const j = await resp.json().catch(() => ({}));
    if (!resp.ok) {
      out.className = 'pg-out err';
      out.textContent = (j.error && j.error.message) ? j.error.message : ('Error ' + resp.status);
      return;
    }
    out.className = 'pg-out ok';
    out.textContent = 'Trust policy updated.';
    refreshTrust();
  } catch (e) {
    out.className = 'pg-out err';
    out.textContent = 'Request failed: ' + e.message;
  }
}

$('trust-toggle').addEventListener('click', () => {
  trustEdit({ action: 'set_default', allow: !trustDefaultAllow });
});
$('trust-grants').addEventListener('click', (e) => {
  const peer = e.target && e.target.getAttribute && e.target.getAttribute('data-revoke-peer');
  if (!peer) return;
  if (!confirm('Revoke all access for this peer?')) return;
  trustEdit({ action: 'revoke', peer });
});

refresh();
refreshTrust();
setInterval(refresh, 3000);
setInterval(refreshTrust, 5000);
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::DASHBOARD_HTML;

    #[test]
    fn dashboard_renders_per_key_usage_section() {
        // The page must carry the API-keys card and read every field the
        // `/v1/status` `auth_keys` snapshot exposes, so real usage shows up.
        assert!(DASHBOARD_HTML.contains(r#"id="keys-card""#));
        assert!(DASHBOARD_HTML.contains("API keys"));
        assert!(DASHBOARD_HTML.contains("s.auth_keys"));
        for field in [
            "k.requests",
            "k.prompt_tokens",
            "k.completion_tokens",
            "k.rate_per_minute",
        ] {
            assert!(DASHBOARD_HTML.contains(field), "dashboard missing {field}");
        }
    }

    #[test]
    fn dashboard_has_chat_playground() {
        // The playground must post a streaming chat request to the OpenAI
        // endpoint and offer a model picker and send/stop controls.
        assert!(DASHBOARD_HTML.contains("Chat playground"));
        assert!(DASHBOARD_HTML.contains(r#"id="pg-model""#));
        assert!(DASHBOARD_HTML.contains(r#"id="pg-send""#));
        assert!(DASHBOARD_HTML.contains("/v1/chat/completions"));
        assert!(
            DASHBOARD_HTML.contains(r#""stream": true"#) || DASHBOARD_HTML.contains("stream: true")
        );
    }

    #[test]
    fn dashboard_has_runtime_add_peer_control() {
        // The Peers card must offer a runtime add-peer control that posts an
        // invite to the /v1/peers admin endpoint.
        assert!(DASHBOARD_HTML.contains(r#"id="peer-invite""#));
        assert!(DASHBOARD_HTML.contains(r#"id="peer-add""#));
        assert!(DASHBOARD_HTML.contains("/v1/peers"));
    }

    #[test]
    fn escaper_covers_quotes_for_attribute_context() {
        // Several rows build values inside double-quoted attributes, so the
        // escaper has to cover quotes as well as angle brackets. Escaping only
        // &<> let a quote-bearing value close the attribute and inject its own.
        let esc_line = DASHBOARD_HTML
            .lines()
            .find(|l| l.contains("const esc ="))
            .expect("dashboard defines esc()");
        let charclass = DASHBOARD_HTML
            .lines()
            .find(|l| l.contains(".replace(/[") && l.contains("/g"))
            .unwrap_or(esc_line);
        for needed in ['&', '<', '>', '"', '\''] {
            assert!(
                charclass.contains(needed),
                "esc() character class must cover {needed:?}: {charclass}"
            );
        }
        assert!(
            DASHBOARD_HTML.contains("&quot;"),
            "quote must map to &quot;"
        );
        assert!(
            DASHBOARD_HTML.contains("&#39;"),
            "apostrophe must map to &#39;"
        );
    }

    #[test]
    fn dashboard_has_operator_console_controls() {
        // Invite generation, per-peer removal, and trust view/edit must all be
        // wired to their admin endpoints.
        assert!(DASHBOARD_HTML.contains(r#"id="invite-show""#));
        assert!(DASHBOARD_HTML.contains("/v1/invite"));
        assert!(DASHBOARD_HTML.contains("data-remove-peer"));
        assert!(DASHBOARD_HTML.contains("/v1/peers/"));
        assert!(DASHBOARD_HTML.contains(r#"id="trust-card""#));
        assert!(DASHBOARD_HTML.contains("/v1/trust"));
        assert!(DASHBOARD_HTML.contains("data-revoke-peer"));
        assert!(DASHBOARD_HTML.contains("set_default"));
    }
}
