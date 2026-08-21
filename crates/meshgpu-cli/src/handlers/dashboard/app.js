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
