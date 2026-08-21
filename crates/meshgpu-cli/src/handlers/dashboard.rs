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
<link rel="icon" href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 24 24'%3E%3Crect width='24' height='24' rx='6' fill='%235450d8'/%3E%3Cg fill='none' stroke='white' stroke-width='1.8' stroke-linecap='round'%3E%3Ccircle cx='12' cy='5.8' r='1.9'/%3E%3Ccircle cx='5.8' cy='17' r='1.9'/%3E%3Ccircle cx='18.2' cy='17' r='1.9'/%3E%3Cpath d='M11 7.6 6.9 15.2M13 7.6l4.1 7.6M7.7 17.2h8.6'/%3E%3C/g%3E%3C/svg%3E">
<style>
  /* Light is the base palette; dark overrides only the tokens. Every colour
     the page uses is a token so the two themes cannot drift apart. */
  :root {
    --bg: #f4f6f9;
    --surface: #ffffff;
    --surface-2: #f7f9fc;
    --surface-3: #eef1f6;
    --border: #e2e7ee;
    --border-strong: #cfd6e1;
    --fg: #0f1521;
    --fg-2: #3a4557;
    --muted: #6b7688;
    --accent: #5450d8;
    --accent-ink: #ffffff;
    --accent-soft: rgba(84, 80, 216, .10);
    --ok: #0e8f5c;
    --ok-soft: rgba(14, 143, 92, .14);
    --warn: #a86a00;
    --warn-soft: rgba(168, 106, 0, .15);
    --bad: #c9372c;
    --bad-soft: rgba(201, 55, 44, .13);
    --data: #2f7fd4;
    --shadow: 0 1px 2px rgba(15, 21, 33, .05), 0 6px 16px rgba(15, 21, 33, .05);
    --shadow-sm: 0 1px 2px rgba(15, 21, 33, .06);
    --r: 14px; --r-sm: 9px; --r-xs: 6px;
    --mono: ui-monospace, SFMono-Regular, "SF Mono", Menlo, Consolas, monospace;
  }
  @media (prefers-color-scheme: dark) {
    :root {
      --bg: #07090e;
      --surface: #111520;
      --surface-2: #161b28;
      --surface-3: #1c2231;
      --border: #222937;
      --border-strong: #2f3849;
      --fg: #e9ecf4;
      --fg-2: #b6bfd0;
      --muted: #7b8598;
      --accent: #8f8cff;
      --accent-ink: #0b0d14;
      --accent-soft: rgba(143, 140, 255, .15);
      --ok: #3fd398;
      --ok-soft: rgba(63, 211, 152, .15);
      --warn: #f3b545;
      --warn-soft: rgba(243, 181, 69, .15);
      --bad: #fb7d7d;
      --bad-soft: rgba(251, 125, 125, .15);
      --data: #61aaf8;
      --shadow: 0 1px 2px rgba(0, 0, 0, .34), 0 10px 28px rgba(0, 0, 0, .30);
      --shadow-sm: 0 1px 2px rgba(0, 0, 0, .4);
    }
  }

  * { box-sizing: border-box; }
  html { -webkit-text-size-adjust: 100%; }
  body {
    margin: 0; background: var(--bg); color: var(--fg);
    font: 14px/1.55 system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
    -webkit-font-smoothing: antialiased;
  }
  /* Soft wash behind the header so the page has depth without a heavy chrome. */
  body::before {
    content: ''; position: fixed; inset: 0 0 auto 0; height: 360px; z-index: 0;
    pointer-events: none;
    background:
      radial-gradient(820px 300px at 12% -12%, var(--accent-soft), transparent 68%),
      radial-gradient(680px 260px at 88% -18%, rgba(47, 127, 212, .10), transparent 68%);
  }
  .app { position: relative; z-index: 1; max-width: 1220px; margin: 0 auto; padding: 0 20px 56px; }

  .sr-only {
    position: absolute; width: 1px; height: 1px; padding: 0; margin: -1px;
    overflow: hidden; clip: rect(0 0 0 0); white-space: nowrap; border: 0;
  }

  /* ── Topbar ── */
  .topbar {
    display: flex; align-items: center; gap: 18px; flex-wrap: wrap;
    padding: 22px 0 20px;
  }
  .brand { display: flex; align-items: center; gap: 12px; min-width: 0; }
  .brand-mark {
    width: 40px; height: 40px; flex: 0 0 auto; border-radius: 11px;
    display: grid; place-items: center; color: var(--accent-ink);
    background: linear-gradient(140deg, var(--accent), var(--data));
    box-shadow: var(--shadow-sm);
  }
  .brand h1 { font-size: 17px; margin: 0; letter-spacing: -.01em; font-weight: 650; }
  .node-line { margin: 1px 0 0; display: flex; align-items: center; gap: 7px;
    color: var(--muted); font-size: 12.5px; }
  .node-name { color: var(--fg-2); font-weight: 550; }
  .topbar-right { margin-left: auto; display: flex; align-items: center; gap: 10px; flex-wrap: wrap; }

  .pulse { width: 7px; height: 7px; border-radius: 50%; flex: 0 0 auto;
    background: var(--muted); position: relative; }
  .pulse.up { background: var(--ok); }
  .pulse.up::after {
    content: ''; position: absolute; inset: -3px; border-radius: 50%;
    border: 1px solid var(--ok); opacity: .55; animation: ping 2.4s ease-out infinite;
  }
  .pulse.warn { background: var(--warn); }
  .pulse.down { background: var(--bad); }
  @keyframes ping { 0% { transform: scale(.7); opacity: .7 } 100% { transform: scale(1.9); opacity: 0 } }
  @media (prefers-reduced-motion: reduce) { .pulse.up::after { animation: none } }

  .livetag {
    display: inline-flex; align-items: center; gap: 7px; font-size: 12px;
    color: var(--muted); background: var(--surface); border: 1px solid var(--border);
    padding: 5px 11px; border-radius: 999px; box-shadow: var(--shadow-sm);
  }

  .auth { display: none; gap: 8px; align-items: center; }
  .auth.on { display: flex; }

  /* ── Controls ── */
  input, select, textarea {
    font: inherit; color: var(--fg); background: var(--surface);
    border: 1px solid var(--border-strong); border-radius: var(--r-sm);
    padding: 7px 11px; min-width: 0;
  }
  input::placeholder, textarea::placeholder { color: var(--muted); }
  input:focus-visible, select:focus-visible, textarea:focus-visible, button:focus-visible {
    outline: 2px solid var(--accent); outline-offset: 2px;
  }
  textarea { width: 100%; resize: vertical; line-height: 1.5; }
  select { appearance: none; padding-right: 30px;
    background-image: linear-gradient(45deg, transparent 50%, currentColor 50%),
                      linear-gradient(135deg, currentColor 50%, transparent 50%);
    background-position: right 14px center, right 9px center;
    background-size: 5px 5px, 5px 5px; background-repeat: no-repeat; }
  button {
    font: inherit; font-weight: 550; cursor: pointer; white-space: nowrap;
    padding: 7px 14px; border-radius: var(--r-sm);
    border: 1px solid var(--accent); background: var(--accent); color: var(--accent-ink);
  }
  button:hover:not(:disabled) { filter: brightness(1.08); }
  button:disabled { opacity: .55; cursor: default; }
  button.ghost {
    background: var(--surface); color: var(--fg-2); border-color: var(--border-strong);
  }
  button.ghost:hover:not(:disabled) { background: var(--surface-3); filter: none; }
  button.mini { padding: 3px 10px; font-size: 12px; border-radius: var(--r-xs); }

  /* ── Banner ── */
  .banner {
    display: none; align-items: center; gap: 10px; margin-bottom: 18px;
    padding: 11px 14px; border-radius: var(--r-sm); font-size: 13px;
    background: var(--bad-soft); color: var(--bad);
    border: 1px solid color-mix(in srgb, var(--bad) 30%, transparent);
  }
  .banner.on { display: flex; }

  /* ── Stat rail ── */
  .stats {
    display: grid; grid-template-columns: repeat(4, minmax(0, 1fr));
    gap: 14px; margin-bottom: 18px;
  }
  .stat {
    background: var(--surface); border: 1px solid var(--border); border-radius: var(--r);
    padding: 15px 16px 14px; box-shadow: var(--shadow-sm); min-width: 0;
  }
  .stat-k { font-size: 11px; font-weight: 600; letter-spacing: .06em;
    text-transform: uppercase; color: var(--muted); }
  .stat-v { font-family: var(--mono); font-size: 25px; line-height: 1.15;
    letter-spacing: -.02em; margin-top: 7px; font-variant-numeric: tabular-nums; }
  .stat-v .unit { font-size: 14px; color: var(--muted); margin-left: 3px; }
  .stat-sub { font-size: 12px; color: var(--muted); margin-top: 4px;
    white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }

  /* ── Panels ──
     Six-column grid so panels can claim a half, a third or the full width and
     still line up. The peers table is the widest thing on the page and takes
     the full row; the three working panels below it split the next one. */
  .grid { display: grid; grid-template-columns: repeat(6, minmax(0, 1fr)); gap: 18px; }
  .sp6 { grid-column: span 6; }
  .sp3 { grid-column: span 3; }
  .sp2 { grid-column: span 2; }

  .panel {
    background: var(--surface); border: 1px solid var(--border);
    border-radius: var(--r); box-shadow: var(--shadow); overflow: hidden;
  }
  .panel + .panel { margin-top: 0; }
  .panel-head {
    display: flex; align-items: center; gap: 10px; flex-wrap: wrap;
    padding: 14px 16px; border-bottom: 1px solid var(--border);
  }
  .panel-head h2 { font-size: 13px; margin: 0; font-weight: 620; letter-spacing: -.005em; }
  .panel-head .count {
    font-family: var(--mono); font-size: 11.5px; color: var(--muted);
    background: var(--surface-3); border-radius: 999px; padding: 1px 8px;
  }
  .panel-head .spacer { margin-left: auto; }
  .panel-body { padding: 14px 16px; }
  .panel-body.flush { padding: 0; }
  /* Holds a note that is usually hidden, so it must not reserve height
     when there is nothing to say. */
  .panel-note { padding: 0 16px; }
  .panel-note .note { margin: 13px 0; }
  .scroll-x { overflow-x: auto; }

  /* ── Tables ── */
  table { width: 100%; border-collapse: collapse; font-variant-numeric: tabular-nums; }
  th, td { text-align: left; padding: 10px 14px; white-space: nowrap; }
  th {
    color: var(--muted); font-weight: 600; font-size: 11px;
    text-transform: uppercase; letter-spacing: .055em;
    background: var(--surface-2); border-bottom: 1px solid var(--border);
    position: sticky; top: 0;
  }
  tbody tr { border-bottom: 1px solid var(--border); }
  tbody tr:last-child { border-bottom: none; }
  tbody tr:hover { background: var(--surface-2); }
  td.num { font-family: var(--mono); font-variant-numeric: tabular-nums; }
  .mono { font-family: var(--mono); font-size: 12.5px; }

  .peer-id { display: flex; align-items: center; gap: 9px; }
  .peer-id .who { min-width: 0; }
  .peer-id .nm { font-weight: 560; }
  .peer-id .fp { font-family: var(--mono); font-size: 11px; color: var(--muted); }

  .tag {
    display: inline-block; font-size: 11px; font-weight: 560; padding: 2px 8px;
    border-radius: 999px; background: var(--surface-3); color: var(--fg-2);
  }
  .tag.ok { background: var(--ok-soft); color: var(--ok); }
  .tag.warn { background: var(--warn-soft); color: var(--warn); }
  .tag.bad { background: var(--bad-soft); color: var(--bad); }
  .tag.accent { background: var(--accent-soft); color: var(--accent); }
  .tag.mono { font-family: var(--mono); }

  /* Comparative bars turn bare integers into something scannable. */
  .meter { width: 84px; height: 5px; border-radius: 3px; background: var(--surface-3);
    overflow: hidden; display: flex; margin-top: 5px; }
  .meter i { display: block; height: 100%; }
  .meter i.ok { background: var(--ok); }
  .meter i.bad { background: var(--bad); }
  .meter i.pref { background: var(--accent); }
  .meter-wrap { display: inline-block; }
  .meter-lab { font-family: var(--mono); font-size: 12.5px; }

  .active-live { display: inline-flex; align-items: center; gap: 6px; color: var(--data); }

  /* ── Empty states ── */
  .empty { text-align: center; padding: 26px 16px 28px; color: var(--muted); }
  .empty svg { opacity: .5; margin-bottom: 9px; }
  .empty-t { margin: 0; font-size: 13px; font-weight: 560; color: var(--fg-2); }
  .empty-h { margin: 3px 0 0; font-size: 12.5px; max-width: 38ch;
    margin-left: auto; margin-right: auto; }

  /* ── Rows of controls ── */
  .row { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; }
  .row > .grow { flex: 1 1 190px; min-width: 0; }
  .field { display: flex; flex-direction: column; gap: 5px; }
  .field > label { font-size: 11.5px; font-weight: 600; color: var(--muted);
    letter-spacing: .03em; text-transform: uppercase; }

  .note { font-size: 12.5px; margin: 9px 0 0; white-space: pre-wrap; word-break: break-word; }
  .note.err { color: var(--bad); }
  .note.ok { color: var(--ok); }
  .note.muted { color: var(--muted); }
  .note.hide { display: none; }
  .invite-code { font-family: var(--mono); font-size: 12px; word-break: break-all;
    user-select: all; color: var(--fg); background: var(--surface-3);
    padding: 7px 9px; border-radius: var(--r-xs); display: block; margin-top: 5px; }

  /* ── Playground ── */
  .pg-out {
    margin-top: 11px; padding: 11px 12px; border-radius: var(--r-sm);
    background: var(--surface-2); border: 1px solid var(--border);
    white-space: pre-wrap; word-break: break-word; min-height: 4.2em;
    font-size: 13px; line-height: 1.6; max-height: 340px; overflow-y: auto;
  }
  .pg-out.err { color: var(--bad); }
  .pg-out.muted { color: var(--muted); }

  /* ── Model list ── */
  .mgroup + .mgroup { margin-top: 14px; }
  .mgroup-h { font-size: 11px; font-weight: 600; letter-spacing: .055em;
    text-transform: uppercase; color: var(--muted); margin-bottom: 7px; }
  .mrow { display: flex; align-items: center; gap: 9px; padding: 6px 0;
    border-bottom: 1px solid var(--border); }
  .mrow:last-child { border-bottom: none; }
  .mrow .mname { font-family: var(--mono); font-size: 12.5px; min-width: 0;
    overflow: hidden; text-overflow: ellipsis; }
  .mrow .via { margin-left: auto; flex: 0 0 auto; }

  /* ── Routing activity ── */
  .spark { display: flex; gap: 3px; align-items: flex-end; height: 28px; margin-bottom: 13px; }
  .spark i { flex: 1 1 0; max-width: 7px; min-width: 2px; border-radius: 2px;
    background: var(--ok); opacity: .85; }
  .spark i.bad { background: var(--bad); }
  .route { display: flex; align-items: center; gap: 9px; padding: 7px 0;
    border-bottom: 1px solid var(--border); font-size: 12.5px; }
  .route:last-child { border-bottom: none; }
  .route .rmodel { font-family: var(--mono); min-width: 0; overflow: hidden;
    text-overflow: ellipsis; }
  .route .arrow { color: var(--muted); flex: 0 0 auto; }
  .route .rpeer { color: var(--fg-2); flex: 0 0 auto; }
  .route .rwhen { margin-left: auto; color: var(--muted); font-size: 12px; flex: 0 0 auto; }

  footer { margin-top: 22px; text-align: center; color: var(--muted); font-size: 12px; }

  @media (max-width: 1040px) {
    .sp2 { grid-column: span 3; }
    .sp3 { grid-column: span 6; }
  }
  @media (max-width: 760px) {
    .grid { grid-template-columns: minmax(0, 1fr); }
    .sp6, .sp3, .sp2 { grid-column: span 1; }
    .stats { grid-template-columns: repeat(2, minmax(0, 1fr)); }
  }
  @media (max-width: 560px) {
    .app { padding: 0 14px 40px; }
    .stats { grid-template-columns: minmax(0, 1fr); }
    .topbar-right { width: 100%; margin-left: 0; }
    .auth.on { width: 100%; }
    .auth input { flex: 1 1 auto; }
    /* A nine-column table cannot be read on a phone. Drop the columns an
       operator can get from the detail view and keep the ones that answer
       "is this peer healthy and do I want to remove it". */
    .h-sm { display: none; }
    th, td { padding: 9px 9px; }
  }
</style>
</head>
<body>
<div class="app">

  <header class="topbar">
    <div class="brand">
      <span class="brand-mark" aria-hidden="true">
        <svg viewBox="0 0 24 24" width="22" height="22" fill="none" stroke="currentColor"
             stroke-width="1.7" stroke-linecap="round">
          <circle cx="12" cy="4.6" r="2.1"/><circle cx="4.8" cy="17" r="2.1"/>
          <circle cx="19.2" cy="17" r="2.1"/>
          <path d="M11 6.4 5.9 15.1M13 6.4l5.1 8.7M7 17.3h10"/>
        </svg>
      </span>
      <div>
        <h1>MeshGPU</h1>
        <p class="node-line">
          <span class="pulse" id="mesh-pulse"></span>
          <span class="node-name" id="node">connecting</span>
          <span id="mesh-state"></span>
        </p>
      </div>
    </div>
    <div class="topbar-right">
      <span class="livetag"><span class="pulse up" id="live-pulse"></span><span id="live-text">live</span></span>
      <div id="auth" class="auth">
        <label class="sr-only" for="key">API key</label>
        <input id="key" type="password" placeholder="API key" autocomplete="off">
        <button id="save">Connect</button>
      </div>
    </div>
  </header>

  <div id="err" class="banner" role="alert"></div>

  <section class="stats" id="stats" aria-label="Mesh summary"></section>

  <div class="grid">

    <section class="panel sp6">
      <div class="panel-head">
        <h2>Peers</h2>
        <span class="count" id="peers-count">0</span>
        <span class="spacer"></span>
        <button class="ghost mini" id="invite-show">Show my invite</button>
      </div>
      <div class="panel-body">
        <div class="row">
          <div class="field grow">
            <label for="peer-invite">Connect a node</label>
            <input id="peer-invite" type="text" autocomplete="off"
              placeholder="Paste a peer invite (mesh3-...)">
          </div>
          <button id="peer-add" style="align-self:flex-end">Add peer</button>
        </div>
        <p id="peer-add-out" class="note muted hide"></p>
        <p id="invite-out" class="note muted hide"></p>
      </div>
      <div class="panel-body flush scroll-x" id="peers"></div>
    </section>

    <section class="panel sp2" id="playground">
      <div class="panel-head"><h2>Chat playground</h2></div>
      <div class="panel-body">
        <div class="field" style="margin-bottom:9px">
          <label for="pg-model">Model</label>
          <select id="pg-model"></select>
        </div>
        <div class="field">
          <label for="pg-input">Prompt</label>
          <textarea id="pg-input" rows="3"
            placeholder="Ask the mesh something, then Send (Ctrl/Cmd+Enter)"></textarea>
        </div>
        <div class="row" style="margin-top:9px">
          <button id="pg-send">Send</button>
          <button id="pg-stop" class="ghost" style="display:none">Stop</button>
        </div>
        <div id="pg-out" class="pg-out muted" aria-live="polite">Pick a model and send a prompt to smoke-test the mesh.</div>
      </div>
    </section>

    <section class="panel sp2">
      <div class="panel-head">
        <h2>Models</h2>
        <span class="count" id="models-count">0</span>
      </div>
      <div class="panel-body">
        <div class="field" style="margin-bottom:11px">
          <label class="sr-only" for="model-filter">Filter models</label>
          <input id="model-filter" type="search" autocomplete="off" placeholder="Filter models">
        </div>
        <div id="models"></div>
      </div>
    </section>

    <section class="panel sp2">
      <div class="panel-head">
        <h2>Routing activity</h2>
        <span class="count" id="routes-count">0</span>
      </div>
      <div class="panel-body" id="routes"></div>
    </section>

    <section class="panel sp3" id="trust-card" style="display:none">
      <div class="panel-head">
        <h2>Trust policy</h2>
        <span class="spacer"></span>
        <span id="trust-default" class="tag"></span>
        <button class="ghost mini" id="trust-toggle">Toggle default</button>
      </div>
      <div class="panel-note">
        <p id="trust-out" class="note muted hide"></p>
      </div>
      <div class="panel-body flush scroll-x" id="trust-grants"></div>
    </section>

    <section class="panel sp3" id="keys-card" style="display:none">
      <div class="panel-head"><h2>API keys</h2></div>
      <div class="panel-body flush scroll-x" id="keys"></div>
    </section>

  </div>

  <footer id="foot"></footer>
</div>

<script>
const $ = (id) => document.getElementById(id);
// Escapes quotes as well as angle brackets, because several call sites build
// values inside double-quoted HTML attributes (the per-row Remove and Revoke
// buttons). Escaping only &<> there let a value containing a quote close the
// attribute early and inject its own, including event handlers.
const esc = (s) => String(s).replace(/[&<>"']/g, c => (
  {'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));

// Only touch the DOM when the markup actually changed. A blind rewrite every
// poll destroys any text selection inside these panels, and the fingerprint in
// the peers table is exactly the kind of thing an operator selects to copy.
function paint(node, html) {
  if (node.__html === html) return;
  node.__html = html;
  node.innerHTML = html;
}

function authHeaders() {
  const k = sessionStorage.getItem('meshgpu_key');
  return k ? { 'Authorization': 'Bearer ' + k } : {};
}

function pct(n, d) { return d > 0 ? (100 * n / d) : 0; }
function num(n) { return (n || 0).toLocaleString(); }

function ago(secs) {
  if (!secs) return '';
  const d = Math.max(0, Math.floor(Date.now() / 1000) - secs);
  if (d < 60) return d + 's ago';
  if (d < 3600) return Math.floor(d / 60) + 'm ago';
  return Math.floor(d / 3600) + 'h ago';
}

const ICON = {
  peers: '<svg viewBox="0 0 24 24" width="26" height="26" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"><circle cx="12" cy="5" r="2.4"/><circle cx="5" cy="18" r="2.4"/><circle cx="19" cy="18" r="2.4"/><path d="M10.8 7 6.2 15.8M13.2 7l4.6 8.8M7.4 18h9.2"/></svg>',
  models: '<svg viewBox="0 0 24 24" width="26" height="26" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3 21 7.6v8.8L12 21 3 16.4V7.6z"/><path d="M3 7.6 12 12l9-4.4M12 12v9"/></svg>',
  routes: '<svg viewBox="0 0 24 24" width="26" height="26" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><path d="M3 17h4l3-9 4 12 3-7h4"/></svg>',
};

function empty(icon, title, hint) {
  return '<div class="empty">' + ICON[icon] +
    '<p class="empty-t">' + esc(title) + '</p>' +
    '<p class="empty-h">' + esc(hint) + '</p></div>';
}

// `hide: true` marks a column as droppable on a narrow screen; the class is
// what the stylesheet keys off, so the decision lives with the column.
function table(cols, rows) {
  const cls = (c, extra) => {
    const parts = [];
    if (extra) parts.push(extra);
    if (c.hide) parts.push('h-sm');
    return parts.length ? ' class="' + parts.join(' ') + '"' : '';
  };
  const head = cols.map(c => '<th' + cls(c) + '>' + esc(c.label) + '</th>').join('');
  const body = rows.map(r =>
    '<tr>' + cols.map(c => '<td' + cls(c, c.num ? 'num' : '') + '>' + c.cell(r) + '</td>').join('') + '</tr>').join('');
  return '<table><thead><tr>' + head + '</tr></thead><tbody>' + body + '</tbody></table>';
}

// Health comes from consecutive_failures, which distinguishes a peer that is
// broken right now from one that merely has old failures on its record.
function health(m) {
  if (!m) return { k: '', label: 'unknown' };
  if (m.consecutive_failures >= 3) return { k: 'down', label: 'failing' };
  if (m.consecutive_failures > 0) return { k: 'warn', label: 'degraded' };
  return { k: 'up', label: 'healthy' };
}

function renderStats(s, peers) {
  const wins = peers.reduce((a, p) => a + (p.metrics.successes || 0), 0);
  const fails = peers.reduce((a, p) => a + (p.metrics.failures || 0), 0);
  const healthy = peers.filter(p => health(p.metrics).k === 'up').length;
  const unwell = peers.length - healthy;
  const local = (s.local_models || []).length;
  const viaMesh = (s.mesh_models || []).length;
  const rate = wins + fails > 0 ? Math.round(pct(wins, wins + fails)) + '%' : 'n/a';

  const tile = (k, v, unit, sub) =>
    '<div class="stat"><div class="stat-k">' + esc(k) + '</div>' +
    '<div class="stat-v">' + v + (unit ? '<span class="unit">' + esc(unit) + '</span>' : '') + '</div>' +
    '<div class="stat-sub">' + sub + '</div></div>';

  paint($('stats'),
    tile('Mesh',
         '<span style="color:var(--' + (s.mesh_active ? 'ok' : 'bad') + ')">' +
           (s.mesh_active ? 'up' : 'off') + '</span>', '',
         s.mesh_active ? 'listening for peers' : 'started without mesh networking') +
    tile('Peers', num(s.peer_count), '',
         peers.length
           ? esc(healthy + ' healthy') + (unwell ? ' <span class="tag warn">' + esc(unwell + (unwell === 1 ? ' needs' : ' need') + ' attention') + '</span>' : '')
           : 'none connected') +
    tile('Models', num(local + viaMesh), '',
         esc(local + ' local') + ' &middot; ' + esc(viaMesh + ' via mesh')) +
    tile('Routed', num(s.total_mesh_requests), '',
         wins + fails > 0 ? esc(rate + ' success, ' + num(fails) + ' failed') : 'no mesh traffic yet')
  );
}

function renderPeers(peers) {
  $('peers-count').textContent = peers.length;
  if (!peers.length) {
    paint($('peers'), empty('peers', 'No peers connected',
      'Paste an invite above to link another node, or share yours with Show my invite.'));
    return;
  }
  // Routing picks the lowest score, so show preference rather than the raw
  // number alone: the peer a request would go to first reads as a full bar.
  const scores = peers.map(p => p.routing_score || 0);
  const best = Math.min.apply(null, scores), worst = Math.max.apply(null, scores);

  paint($('peers'), table([
    { label: 'Peer', cell: p => {
        const h = health(p.metrics);
        return '<div class="peer-id"><span class="pulse ' + h.k + '" title="' + esc(h.label) + '"></span>' +
          '<span class="who"><span class="nm">' + esc(p.node_name) + '</span><br>' +
          '<span class="fp">' + esc(p.fingerprint) + '</span></span></div>';
      } },
    { label: 'Address', hide: true, cell: p => '<span class="mono" style="color:var(--muted)">' + esc(p.addr) + '</span>' },
    { label: 'Health', cell: p => {
        const h = health(p.metrics);
        const cls = h.k === 'up' ? 'ok' : (h.k === 'warn' ? 'warn' : 'bad');
        return '<span class="tag ' + cls + '">' + esc(h.label) + '</span>';
      } },
    { label: 'Models', num: true, hide: true, cell: p => num(p.model_count) },
    { label: 'Routing', hide: true, cell: p => {
        const w = worst === best ? 100 : Math.max(8, 100 * (1 - (p.routing_score - best) / (worst - best)));
        return '<div class="meter-wrap" title="Lower score routes first">' +
          '<span class="meter-lab">' + num(p.routing_score) + '</span>' +
          '<span class="meter"><i class="pref" style="width:' + w.toFixed(1) + '%"></i></span></div>';
      } },
    { label: 'Traffic', hide: true, cell: p => {
        const m = p.metrics, tot = (m.successes || 0) + (m.failures || 0);
        if (!tot) return '<span style="color:var(--muted)">no traffic</span>';
        return '<div class="meter-wrap">' +
          '<span class="meter-lab"><span style="color:var(--ok)">' + num(m.successes) + '</span>' +
          ' / <span style="color:var(--bad)">' + num(m.failures) + '</span></span>' +
          '<span class="meter"><i class="ok" style="width:' + pct(m.successes, tot).toFixed(1) + '%"></i>' +
          '<i class="bad" style="width:' + pct(m.failures, tot).toFixed(1) + '%"></i></span></div>';
      } },
    { label: 'Latency', num: true, hide: true, cell: p => p.metrics.avg_latency_ms
        ? num(Math.round(p.metrics.avg_latency_ms)) + '<span style="color:var(--muted)">ms</span>'
        : '<span style="color:var(--muted)">&mdash;</span>' },
    { label: 'Active', num: true, hide: true, cell: p => p.metrics.active_requests
        ? '<span class="active-live"><span class="pulse up"></span>' + num(p.metrics.active_requests) + '</span>'
        : '<span style="color:var(--muted)">0</span>' },
    { label: '', cell: p => '<button class="ghost mini" data-remove-peer="' + esc(p.fingerprint) + '">Remove</button>' },
  ], peers));
}

let allModels = [];

function renderModels() {
  const q = $('model-filter').value.trim().toLowerCase();
  const shown = q ? allModels.filter(m => m.model.toLowerCase().includes(q)) : allModels;
  $('models-count').textContent = allModels.length;

  if (!allModels.length) {
    paint($('models'), empty('models', 'No models available',
      'The local backend reported nothing and no peer is advertising a model.'));
    return;
  }
  if (!shown.length) {
    paint($('models'), '<div class="empty"><p class="empty-t">No match</p>' +
      '<p class="empty-h">Nothing matches that filter.</p></div>');
    return;
  }
  const local = shown.filter(m => m.local), mesh = shown.filter(m => !m.local);
  let html = '';
  if (local.length) {
    html += '<div class="mgroup"><div class="mgroup-h">Local &middot; ' + local.length + '</div>' +
      local.map(m => '<div class="mrow"><span class="mname">' + esc(m.model) + '</span>' +
        '<span class="via"><span class="tag ok">local</span></span></div>').join('') + '</div>';
  }
  if (mesh.length) {
    html += '<div class="mgroup"><div class="mgroup-h">Via mesh &middot; ' + mesh.length + '</div>' +
      mesh.map(m => '<div class="mrow"><span class="mname">' + esc(m.model) + '</span>' +
        '<span class="via"><span class="tag accent">' + esc(m.peer) + '</span></span></div>').join('') + '</div>';
  }
  paint($('models'), html);
}

function renderRoutes(routes) {
  $('routes-count').textContent = routes.length;
  if (!routes.length) {
    paint($('routes'), empty('routes', 'Nothing routed over the mesh yet',
      'Requests answered by the local backend are not listed here.'));
    return;
  }
  // Newest first in the payload; the strip reads left to right as oldest to
  // newest so it matches the usual reading of a timeline.
  const strip = routes.slice(0, 40).reverse()
    .map(r => '<i class="' + (r.ok ? '' : 'bad') + '" style="height:' + (r.ok ? 100 : 60) + '%"></i>').join('');

  paint($('routes'), '<div class="spark" aria-hidden="true">' + strip + '</div>' +
    routes.slice(0, 8).map(r =>
      '<div class="route"><span class="pulse ' + (r.ok ? 'up' : 'down') + '"></span>' +
      '<span class="rmodel">' + esc(r.model) + '</span>' +
      '<span class="arrow">&rarr;</span><span class="rpeer">' + esc(r.peer) + '</span>' +
      '<span class="rwhen">' + esc(ago(r.unix_secs)) + '</span></div>').join(''));
}

function renderKeys(keys) {
  $('keys-card').style.display = keys.length ? '' : 'none';
  // Trust and keys share a row. When keys is hidden trust takes the full
  // width rather than sitting beside an empty half.
  $('trust-card').className = 'panel ' + (keys.length ? 'sp3' : 'sp6');
  if (!keys.length) return;
  paint($('keys'), table([
    { label: 'Key', cell: k => '<span class="nm">' + esc(k.name) + '</span>' },
    { label: 'Requests', num: true, cell: k => num(k.requests) },
    { label: 'Prompt', num: true, hide: true, cell: k => num(k.prompt_tokens) },
    { label: 'Completion', num: true, hide: true, cell: k => num(k.completion_tokens) },
    { label: 'Limit', cell: k => k.rate_per_minute != null
        ? '<span class="tag mono">' + esc(k.rate_per_minute) + '/min</span>'
        : '<span style="color:var(--muted)">none</span>' },
  ], keys));
}

function render(s) {
  const peers = s.peers || [];
  $('node').textContent = s.node_name || 'unnamed node';
  $('mesh-state').textContent = s.mesh_active ? '' : '(mesh off)';
  $('mesh-pulse').className = 'pulse ' + (s.mesh_active ? 'up' : 'down');

  renderStats(s, peers);
  renderPeers(peers);

  allModels = (s.local_models || []).map(m => ({ model: m, peer: 'local', local: true }))
    .concat((s.mesh_models || []).map(m => ({ model: m.model, peer: m.peer, local: false })));
  renderModels();
  pgUpdateModels(allModels);

  renderRoutes(s.recent_routes || []);
  renderKeys(s.auth_keys || []);

  $('foot').textContent = 'Updated ' + new Date().toLocaleTimeString() + ' · refreshes every 3s';
}

$('model-filter').addEventListener('input', renderModels);

function setLive(state, text) {
  $('live-pulse').className = 'pulse ' + state;
  $('live-text').textContent = text;
}

function banner(msg) {
  const b = $('err');
  b.textContent = msg || '';
  b.classList.toggle('on', !!msg);
}

async function refresh() {
  try {
    const resp = await fetch('/v1/status', { headers: authHeaders() });
    if (resp.status === 401) { showAuth(true); return; }
    if (!resp.ok) { banner('Status ' + resp.status + ' from the proxy.'); setLive('warn', 'stale'); return; }
    showAuth(false);
    banner('');
    setLive('up', 'live');
    render(await resp.json());
  } catch (e) {
    banner('Cannot reach the proxy.');
    setLive('down', 'offline');
  }
}

function showAuth(on) {
  $('auth').classList.toggle('on', on);
  if (on) { banner('This proxy requires an API key.'); setLive('warn', 'locked'); }
}

$('save').addEventListener('click', () => {
  const v = $('key').value.trim();
  if (v) { sessionStorage.setItem('meshgpu_key', v); $('key').value = ''; refresh(); refreshTrust(); }
});
$('key').addEventListener('keydown', e => { if (e.key === 'Enter') $('save').click(); });

// ── Chat playground ──
// Rebuild the picker only when the model set actually changes, so the
// operator's current selection and focus survive the refresh.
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
  out.textContent = 'Waiting for the first token…';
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

function note(el, cls, text) {
  el.className = 'note ' + cls;
  el.textContent = text;
}

// ── Add a peer at runtime (POST /v1/peers) ──
async function addPeer() {
  const invite = $('peer-invite').value.trim();
  const out = $('peer-add-out');
  if (!invite) { $('peer-invite').focus(); return; }
  note(out, 'muted', 'Connecting…');
  $('peer-add').disabled = true;
  try {
    const resp = await fetch('/v1/peers', {
      method: 'POST',
      headers: Object.assign({ 'Content-Type': 'application/json' }, authHeaders()),
      body: JSON.stringify({ invite }),
    });
    if (resp.status === 401) { showAuth(true); note(out, 'err', 'This proxy requires an API key.'); return; }
    const j = await resp.json().catch(() => ({}));
    if (!resp.ok) {
      note(out, 'err', (j.error && j.error.message) ? j.error.message : ('Error ' + resp.status));
      return;
    }
    note(out, 'ok', 'Connected to peer ' + (j.fingerprint || '') + '.');
    $('peer-invite').value = '';
    refresh();
  } catch (e) {
    note(out, 'err', 'Request failed: ' + e.message);
  } finally {
    $('peer-add').disabled = false;
  }
}

$('peer-add').addEventListener('click', addPeer);
$('peer-invite').addEventListener('keydown', e => { if (e.key === 'Enter') addPeer(); });

// ── Show this node's invite (POST /v1/invite) ──
async function showInvite() {
  const out = $('invite-out');
  note(out, 'muted', 'Generating…');
  try {
    const resp = await fetch('/v1/invite', {
      method: 'POST',
      headers: Object.assign({ 'Content-Type': 'application/json' }, authHeaders()),
      body: '{}',
    });
    if (resp.status === 401) { showAuth(true); note(out, 'err', 'This proxy requires an API key.'); return; }
    const j = await resp.json().catch(() => ({}));
    if (!resp.ok) {
      note(out, 'err', (j.error && j.error.message) ? j.error.message : ('Error ' + resp.status));
      return;
    }
    out.className = 'note';
    out.innerHTML = 'Share this with the node you want to connect (advertises ' +
      esc(j.addr) + '):<span class="invite-code">' + esc(j.invite) + '</span>';
  } catch (e) {
    note(out, 'err', 'Request failed: ' + e.message);
  }
}
$('invite-show').addEventListener('click', showInvite);

// ── Remove a peer (DELETE /v1/peers/{fingerprint}) via table delegation ──
$('peers').addEventListener('click', async (e) => {
  const fp = e.target && e.target.getAttribute && e.target.getAttribute('data-remove-peer');
  if (!fp) return;
  if (!confirm('Disconnect and forget peer ' + fp + '?')) return;
  const out = $('peer-add-out');
  e.target.disabled = true;
  try {
    const resp = await fetch('/v1/peers/' + encodeURIComponent(fp), {
      method: 'DELETE',
      headers: authHeaders(),
    });
    if (resp.status === 401) { showAuth(true); return; }
    // A rejected removal used to look exactly like a successful one: the row
    // came back on the next refresh with nothing to explain why.
    if (!resp.ok) {
      const j = await resp.json().catch(() => ({}));
      note(out, 'err', (j.error && j.error.message) ? j.error.message : ('Could not remove peer (status ' + resp.status + ')'));
      e.target.disabled = false;
      return;
    }
    note(out, 'ok', 'Removed peer ' + fp + '.');
    refresh();
  } catch (err) {
    note(out, 'err', 'Could not remove peer: ' + err.message);
    e.target.disabled = false;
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
    const d = $('trust-default');
    d.className = 'tag ' + (trustDefaultAllow ? 'warn' : 'ok');
    d.textContent = trustDefaultAllow
      ? 'ungranted peers allowed'
      : 'ungranted peers denied';
    const grants = p.grants || [];
    if (!grants.length) {
      paint($('trust-grants'), '<div class="empty"><p class="empty-t">No per-peer grants</p>' +
        '<p class="empty-h">Every peer is judged by the default above.</p></div>');
      return;
    }
    paint($('trust-grants'), table([
      { label: 'Peer', cell: g => '<span class="mono" style="color:var(--muted)">' + esc((g.peer || '').slice(0, 16)) + '…</span>' },
      { label: 'Models', cell: g => (g.models && g.models.length)
          ? '<span class="mono">' + esc(g.models.join(', ')) + '</span>'
          : '<span class="tag bad">deny-all</span>' },
      { label: 'Rate', cell: g => g.rate_per_minute != null
          ? '<span class="tag mono">' + esc(g.rate_per_minute) + '/min</span>'
          : '<span style="color:var(--muted)">none</span>' },
      { label: 'Note', cell: g => g.note ? esc(g.note) : '<span style="color:var(--muted)">&mdash;</span>' },
      { label: '', cell: g => '<button class="ghost mini" data-revoke-peer="' + esc(g.peer) + '">Revoke</button>' },
    ], grants));
  } catch (e) {
    $('trust-card').style.display = 'none';
  }
}

async function trustEdit(payload) {
  const out = $('trust-out');
  note(out, 'muted', 'Applying…');
  try {
    const resp = await fetch('/v1/trust', {
      method: 'POST',
      headers: Object.assign({ 'Content-Type': 'application/json' }, authHeaders()),
      body: JSON.stringify(payload),
    });
    if (resp.status === 401) { showAuth(true); note(out, 'err', 'This proxy requires an API key.'); return; }
    const j = await resp.json().catch(() => ({}));
    if (!resp.ok) {
      note(out, 'err', (j.error && j.error.message) ? j.error.message : ('Error ' + resp.status));
      return;
    }
    note(out, 'ok', 'Trust policy updated.');
    refreshTrust();
  } catch (e) {
    note(out, 'err', 'Request failed: ' + e.message);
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

// ── Poll loop ──
// Self-scheduling rather than setInterval so a slow response delays the next
// poll instead of stacking requests behind it, and a hidden tab stops polling
// altogether instead of talking to the proxy forever in the background.
let timer = null;

function schedule(fn, ms) { return setTimeout(fn, ms); }

async function tick() {
  if (!document.hidden) { await refresh(); }
  timer = schedule(tick, 3000);
}

async function tickTrust() {
  if (!document.hidden) { await refreshTrust(); }
  schedule(tickTrust, 5000);
}

document.addEventListener('visibilitychange', () => {
  if (!document.hidden) { refresh(); refreshTrust(); }
});

tick();
tickTrust();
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

    /// Every form control needs an accessible name. Placeholders do not count:
    /// they are not reliably announced and they vanish once the field has
    /// content. A new control must not be able to land without one.
    #[test]
    fn every_form_control_has_an_accessible_name() {
        let ids: Vec<&str> = DASHBOARD_HTML
            .match_indices("<input ")
            .chain(DASHBOARD_HTML.match_indices("<select "))
            .chain(DASHBOARD_HTML.match_indices("<textarea "))
            .filter_map(|(at, _)| {
                let tag = &DASHBOARD_HTML[at..DASHBOARD_HTML[at..].find('>').map(|e| at + e)?];
                let id_at = tag.find(r#"id=""#)? + 4;
                let rest = &tag[id_at..];
                Some(&rest[..rest.find('"')?])
            })
            .collect();

        assert!(
            ids.len() >= 4,
            "expected to find the dashboard's form controls, found {ids:?}"
        );
        for id in ids {
            let labelled = DASHBOARD_HTML.contains(&format!(r#"for="{id}""#));
            let aria = DASHBOARD_HTML.contains(&format!(r#"aria-label="{id}""#));
            assert!(
                labelled || aria,
                "control #{id} has no <label for> and no aria-label"
            );
        }
    }

    /// The error slot is where an unreachable proxy is reported. Without a
    /// live region that message is shown but never announced.
    #[test]
    fn status_regions_are_announced() {
        assert!(DASHBOARD_HTML.contains(r#"role="alert""#));
        assert!(DASHBOARD_HTML.contains(r#"aria-live="polite""#));
    }

    /// Polling must stop while the tab is hidden and must not stack requests,
    /// so the loop reschedules itself after each pass rather than firing on a
    /// fixed interval regardless of what came back.
    #[test]
    fn poll_loop_is_self_scheduling_and_pauses_when_hidden() {
        assert!(
            !DASHBOARD_HTML.contains("setInterval("),
            "a fixed interval stacks requests and polls a hidden tab"
        );
        assert!(DASHBOARD_HTML.contains("document.hidden"));
        assert!(DASHBOARD_HTML.contains("visibilitychange"));
    }
}
