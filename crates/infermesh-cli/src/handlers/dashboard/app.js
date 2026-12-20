// InferMesh console: a chat client over the mesh, plus mesh health and node
// configuration.
//
// Assistant text is rendered by md.js, which escapes before it formats. This
// file must never put text that came off the mesh into innerHTML by any other
// route; anything else goes through textContent or esc().
'use strict';

(function () {
  var $ = function (id) { return document.getElementById(id); };

  function esc(s) {
    return String(s).replace(/[&<>"']/g, function (c) {
      return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c];
    });
  }

  // Only touch the DOM when the markup actually changed. A blind rewrite on
  // every poll destroys any text selection inside these panels, and the
  // fingerprint in the peers table is exactly what an operator selects to copy.
  function paint(node, html) {
    if (!node || node.__html === html) return;
    node.__html = html;
    node.innerHTML = html;
    size(node);
  }

  // The page is served with `style-src 'self'`, which discards every inline
  // style attribute, in markup and in strings assigned to innerHTML alike.
  // Sizes that depend on data (a meter's fill, a sparkline bar) are therefore
  // emitted as data-w / data-h percentages and applied here through the
  // CSSOM, which the policy does allow. Everything else is a class.
  function size(root) {
    Array.prototype.forEach.call(root.querySelectorAll('[data-w]'), function (el) {
      el.style.width = el.getAttribute('data-w') + '%';
    });
    Array.prototype.forEach.call(root.querySelectorAll('[data-h]'), function (el) {
      el.style.height = el.getAttribute('data-h') + '%';
    });
  }

  function show(id, on) { $(id).classList.toggle('hide', !on); }

  function authHeaders() {
    var k = null;
    try { k = sessionStorage.getItem('infermesh_key'); } catch (e) { /* private mode */ }
    return k ? { Authorization: 'Bearer ' + k } : {};
  }

  function jsonHeaders() {
    var h = authHeaders();
    h['Content-Type'] = 'application/json';
    return h;
  }

  function num(n) { return (n || 0).toLocaleString(); }
  function pct(n, d) { return d > 0 ? (100 * n / d) : 0; }

  function ago(secs) {
    if (!secs) return '';
    var d = Math.max(0, Math.floor(Date.now() / 1000) - secs);
    if (d < 60) return d + 's ago';
    if (d < 3600) return Math.floor(d / 60) + 'm ago';
    return Math.floor(d / 3600) + 'h ago';
  }

  var toastTimer = null;
  function toast(msg) {
    var t = $('toast');
    t.textContent = msg;
    t.classList.add('on');
    clearTimeout(toastTimer);
    toastTimer = setTimeout(function () { t.classList.remove('on'); }, 2200);
  }

  function note(el, cls, text) {
    el.className = 'note ' + cls;
    el.textContent = text;
  }

  function banner(msg) {
    var b = $('err');
    b.textContent = msg || '';
    b.classList.toggle('on', !!msg);
  }

  function setLive(state, text) {
    $('live-pulse').className = 'pulse ' + state;
    $('live-text').textContent = text;
  }

  function showAuth(on) {
    $('auth').classList.toggle('on', on);
    if (on) { banner('This proxy requires an API key.'); setLive('warn', 'locked'); }
  }

  // ── Conversation store ────────────────────────────────────────────────
  // Browser storage only. It can be unavailable (private windows, blocked
  // site data) and it can be full, so every access is guarded and a failure
  // degrades to an in-memory session rather than breaking the page.

  var STORE_KEY = 'infermesh_chats_v1';
  var storeBroken = false;
  var storeDamaged = false;
  // Ids this tab deleted. The merge in Store.save would otherwise read a
  // deleted conversation back off disk from another tab's copy and
  // resurrect it on the next write.
  var deleted = {};

  // Anything read back from storage is treated as untrusted input. It can be
  // half-written by a tab that closed mid-save, left over from an older
  // schema, or edited by hand. Trusting its shape let a single malformed
  // entry throw during the first render and take the whole console down,
  // including the Mesh and Settings tabs that have nothing to do with chat.
  function sane(c) {
    if (!c || typeof c !== 'object') return null;
    if (typeof c.id !== 'string' || !c.id) return null;
    if (!Array.isArray(c.messages)) return null;
    var messages = c.messages.filter(function (m) {
      return m && typeof m === 'object' &&
        (m.role === 'user' || m.role === 'assistant') &&
        typeof m.content === 'string';
    });
    return {
      id: c.id,
      title: typeof c.title === 'string' && c.title ? c.title : 'Untitled',
      model: typeof c.model === 'string' ? c.model : '',
      system: typeof c.system === 'string' ? c.system : '',
      updated: typeof c.updated === 'number' ? c.updated : 0,
      messages: messages,
    };
  }

  var Store = {
    // Returns what could be salvaged. Entries that fail validation are
    // dropped rather than trusted, and a store that fails entirely degrades
    // to an empty list with a note instead of a blank page.
    load: function () {
      var raw;
      try {
        raw = localStorage.getItem(STORE_KEY);
      } catch (e) { storeBroken = true; return []; }
      if (!raw) return [];
      var list;
      try {
        list = JSON.parse(raw);
      } catch (e) { storeDamaged = true; return []; }
      if (!Array.isArray(list)) { storeDamaged = true; return []; }
      var out = [];
      for (var i = 0; i < list.length; i++) {
        var c = sane(list[i]);
        if (c) out.push(c); else storeDamaged = true;
      }
      return out;
    },
    // Read-modify-write against what is on disk right now, rather than
    // persisting a snapshot taken when the page loaded. Two open tabs each
    // held their own copy and the last writer replaced the other's work
    // wholesale; merging by id keeps both.
    save: function (list) {
      var merged = list;
      try {
        var onDisk = Store.load();
        var mine = {};
        list.forEach(function (c) { mine[c.id] = true; });
        var theirs = onDisk.filter(function (c) { return !mine[c.id] && !deleted[c.id]; });
        merged = list.concat(theirs).sort(function (a, b) { return b.updated - a.updated; });
      } catch (e) { /* fall back to writing our own view */ }
      try {
        localStorage.setItem(STORE_KEY, JSON.stringify(merged));
      } catch (e) {
        storeBroken = true;
        $('store-note').textContent = 'History is not being saved (storage unavailable).';
      }
      return merged;
    },
  };

  var convos = Store.load();
  var currentId = convos.length ? convos[0].id : null;
  var seq = 0;

  function newId() {
    seq++;
    return 'c' + Date.now().toString(36) + seq.toString(36);
  }

  function current() {
    for (var i = 0; i < convos.length; i++) if (convos[i].id === currentId) return convos[i];
    return null;
  }

  function newConvo() {
    var c = { id: newId(), title: 'New chat', model: '', system: '', messages: [], updated: Date.now() };
    convos.unshift(c);
    currentId = c.id;
    Store.save(convos);
    return c;
  }

  function touch(c) {
    c.updated = Date.now();
    convos.sort(function (a, b) { return b.updated - a.updated; });
    Store.save(convos);
  }

  function titleFor(text) {
    var t = String(text).replace(/\s+/g, ' ').trim();
    return t.length > 42 ? t.slice(0, 42) + '…' : (t || 'New chat');
  }

  // ── Conversation rail ─────────────────────────────────────────────────

  function renderRail() {
    $('store-note').textContent = storeBroken
      ? 'History is not being saved (storage unavailable).'
      : storeDamaged
        ? 'Some stored history could not be read and was skipped.'
        : convos.length + (convos.length === 1 ? ' conversation' : ' conversations');

    if (!convos.length) {
      paint($('chat-list'), '<p class="hint pad">No conversations yet.</p>');
      return;
    }
    paint($('chat-list'), convos.map(function (c) {
      var on = c.id === currentId;
      return '<div class="convo-row' + (on ? ' on' : '') + '">' +
        '<button type="button" class="convo" data-convo="' + esc(c.id) + '"' +
        (on ? ' aria-current="true"' : '') + '>' +
        '<span class="t">' + esc(c.title) + '</span></button>' +
        '<button type="button" class="x" data-del="' + esc(c.id) + '" ' +
        'aria-label="Delete conversation ' + esc(c.title) + '">&times;</button>' +
        '</div>';
    }).join(''));
  }

  $('chat-list').addEventListener('click', function (e) {
    var del = e.target.closest && e.target.closest('[data-del]');
    if (del) {
      e.stopPropagation();
      var id = del.getAttribute('data-del');
      var doomed = null;
      convos.forEach(function (c) { if (c.id === id) doomed = c; });
      var turns = doomed ? doomed.messages.length : 0;
      if (!confirm('Delete "' + (doomed ? doomed.title : id) + '"?' +
          (turns ? ' ' + turns + ' message' + (turns === 1 ? '' : 's') + ' will be lost.' : '') +
          ' This cannot be undone.')) {
        return;
      }
      // Remember it, so the read-modify-write merge cannot pick this
      // conversation back up from another tab's copy and resurrect it.
      deleted[id] = true;
      convos = convos.filter(function (c) { return c.id !== id; });
      if (currentId === id) currentId = convos.length ? convos[0].id : null;
      Store.save(convos);
      renderRail();
      renderThread();
      return;
    }
    var row = e.target.closest && e.target.closest('[data-convo]');
    if (!row) return;
    currentId = row.getAttribute('data-convo');
    renderRail();
    renderThread();
    closeDrawer();
  });

  $('chat-new').addEventListener('click', function () {
    newConvo();
    renderRail();
    renderThread();
    closeDrawer();
    $('pg-input').focus();
  });

  function openDrawer() { $('rail').classList.add('open'); $('scrim').classList.add('on'); }
  function closeDrawer() { $('rail').classList.remove('open'); $('scrim').classList.remove('on'); }
  $('drawer-open').addEventListener('click', openDrawer);
  $('scrim').addEventListener('click', closeDrawer);

  // ── Thread ────────────────────────────────────────────────────────────

  var STARTERS = [
    'What models can this mesh serve?',
    'Write a Python function to parse a CSV file',
    'Explain what a QUIC stream is',
  ];

  function welcome() {
    return '<div class="welcome">' +
      '<div class="welcome-mark"><svg viewBox="0 0 24 24" width="26" height="26" fill="none" ' +
      'stroke="currentColor" stroke-width="1.7" stroke-linecap="round">' +
      '<circle cx="12" cy="5.2" r="2"/><circle cx="5.2" cy="17" r="2"/><circle cx="18.8" cy="17" r="2"/>' +
      '<path d="M11 7.2 6.3 15M13 7.2l4.7 7.8M7.3 17.3h9.4"/></svg></div>' +
      '<h2>Ask the mesh</h2>' +
      '<p>Requests run on this node when it has the model, and route to a peer when it does not.</p>' +
      '<div class="starters">' +
      STARTERS.map(function (s) {
        return '<button type="button" class="starter" data-starter="' + esc(s) + '">' + esc(s) + '</button>';
      }).join('') +
      '</div></div>';
  }

  function messageHtml(m, i) {
    var who = m.role === 'user' ? 'You' : 'Assistant';
    var body = m.role === 'user'
      ? '<p>' + esc(m.content).replace(/\n/g, '<br>') + '</p>'
      : (window.MD ? window.MD.render(m.content) : '<p>' + esc(m.content) + '</p>');
    // These are console state, not something the assistant said, so they are
    // rendered here and kept out of `content` and out of the wire.
    if (m.error) body = '<p class="msg-fail">' + esc(m.content) + '</p>';
    if (m.empty) body += '<p class="msg-aside">No content returned.</p>';
    if (m.stopped) body += '<p class="msg-aside">Stopped.</p>';
    var meta = m.usage
      ? '<div class="msg-meta">' + esc(m.model || '') + ' · ' + num(m.usage.total_tokens) + ' tokens</div>'
      : (m.model ? '<div class="msg-meta">' + esc(m.model) + '</div>' : '');
    var actions = m.role === 'assistant' && !m.streaming && !m.error
      ? '<div class="msg-actions">' +
        '<button type="button" class="ghost mini" data-copy-msg="' + i + '">Copy</button>' +
        '<button type="button" class="ghost mini" data-regen="' + i + '">Regenerate</button>' +
        '</div>'
      : '';
    return '<div class="msg ' + m.role + (m.error ? ' failed' : '') + '">' +
      '<div class="avatar">' + (m.role === 'user' ? 'You' : 'AI') + '</div>' +
      '<div class="msg-body"><div class="msg-who">' + who + '</div>' +
      '<div class="msg-text">' + body + (m.streaming ? '<span class="caret"></span>' : '') + '</div>' +
      meta + actions + '</div></div>';
  }

  function renderThread(keepScroll) {
    var c = current();
    var box = $('chat-scroll');
    var atBottom = box.scrollHeight - box.scrollTop - box.clientHeight < 90;

    if (!c || !c.messages.length) {
      paint($('thread'), welcome());
    } else {
      paint($('thread'), c.messages.map(messageHtml).join(''));
    }
    $('sys-input').value = c ? (c.system || '') : '';
    if (c && c.model) selectModel(c.model);
    if (!keepScroll || atBottom) box.scrollTop = box.scrollHeight;
  }

  // Repaint only the message currently streaming.
  //
  // Rebuilding the whole thread on every frame costs time proportional to
  // everything already on screen, not to the tokens arriving: at 60 messages
  // one repaint measured 19.5ms against a 16.7ms frame budget, and the cost
  // is dominated by replacing the thread's innerHTML rather than by parsing
  // markdown. It also destroyed any text selection in the conversation, so
  // copying from an earlier message while a reply streamed was impossible.
  //
  // Falls back to a full render when the streaming message has no node yet,
  // which is the frame it first appears on.
  function paintStreamingMessage(keepScroll) {
    var c = current();
    if (!c || !c.messages.length) return renderThread(keepScroll);
    var i = c.messages.length - 1;
    var m = c.messages[i];
    if (!m || !m.streaming) return renderThread(keepScroll);

    var nodes = $('thread').children;
    if (nodes.length !== c.messages.length) return renderThread(keepScroll);
    var node = nodes[i];
    var text = node && node.querySelector('.msg-text');
    if (!text) return renderThread(keepScroll);

    var box = $('chat-scroll');
    var atBottom = box.scrollHeight - box.scrollTop - box.clientHeight < 90;
    var html = (window.MD ? window.MD.render(m.content) : '<p>' + esc(m.content) + '</p>') +
      '<span class="caret"></span>';
    if (text.__html !== html) {
      text.__html = html;
      text.innerHTML = html;
    }
    if (!keepScroll || atBottom) box.scrollTop = box.scrollHeight;
  }

  $('thread').addEventListener('click', function (e) {
    var t = e.target;
    if (!t.closest) return;

    var starter = t.closest('[data-starter]');
    if (starter) {
      $('pg-input').value = starter.getAttribute('data-starter');
      autoGrow();
      send();
      return;
    }

    var copyCode = t.closest('[data-copy]');
    if (copyCode) {
      var fig = copyCode.closest('figure.code');
      var code = fig && fig.querySelector('code');
      if (code) copyText(code.textContent);
      return;
    }

    var copyMsg = t.closest('[data-copy-msg]');
    if (copyMsg) {
      var c1 = current();
      var m = c1 && c1.messages[+copyMsg.getAttribute('data-copy-msg')];
      if (m) copyText(m.content);
      return;
    }

    var regen = t.closest('[data-regen]');
    if (regen) {
      var c2 = current();
      var idx = +regen.getAttribute('data-regen');
      if (!c2 || busy) return;
      c2.messages = c2.messages.slice(0, idx);
      touch(c2);
      renderThread();
      run(c2);
    }
  });

  function copyText(text) {
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(
        function () { toast('Copied'); },
        function () { toast('Could not copy'); }
      );
    } else {
      toast('Copying is not available here');
    }
  }

  // ── Sending ───────────────────────────────────────────────────────────

  var busy = false;
  var abort = null;

  function selectModel(name) {
    var sel = $('pg-model');
    for (var i = 0; i < sel.options.length; i++) {
      if (sel.options[i].value === name) { sel.value = name; return; }
    }
  }

  function setBusy(on) {
    busy = on;
    show('pg-send', !on);
    show('pg-stop', on);
  }

  function send() {
    if (busy) return;
    var text = $('pg-input').value.trim();
    if (!text) return;
    var model = $('pg-model').value;
    if (!model) { toast('No model available on the mesh yet'); return; }

    var c = current() || newConvo();
    if (!c.messages.length) c.title = titleFor(text);
    c.model = model;
    c.system = $('sys-input').value.trim();
    c.messages.push({ role: 'user', content: text });
    touch(c);

    $('pg-input').value = '';
    autoGrow();
    renderRail();
    renderThread();
    run(c);
  }

  function run(c) {
    var reply = { role: 'assistant', content: '', model: c.model, streaming: true };
    c.messages.push(reply);
    renderThread();
    setBusy(true);
    $('usage').textContent = '';

    // Only real turns go back to the model. An error is proxy diagnostics and
    // a stop marker is console UI; sending either tells the model it said
    // something it did not, and keeps saying it on every following turn.
    var wire = [];
    if (c.system) wire.push({ role: 'system', content: c.system });
    c.messages.forEach(function (m) {
      if (m.streaming || m.error) return;
      if (!m.content) return;
      wire.push({ role: m.role, content: m.content });
    });

    abort = new AbortController();
    var pending = false;

    function flush() {
      pending = false;
      paintStreamingMessage(true);
    }

    fetch('/v1/chat/completions', {
      method: 'POST',
      headers: jsonHeaders(),
      body: JSON.stringify({
        model: c.model,
        messages: wire,
        stream: true,
        stream_options: { include_usage: true },
      }),
      signal: abort.signal,
    }).then(function (resp) {
      if (resp.status === 401) {
        showAuth(true);
        throw new Error('This proxy requires an API key.');
      }
      if (!resp.ok) {
        return resp.json().then(
          function (j) { throw new Error((j.error && j.error.message) || ('Error ' + resp.status)); },
          function () { throw new Error('Error ' + resp.status); }
        );
      }
      var reader = resp.body.getReader();
      var dec = new TextDecoder();
      var buf = '';

      return (function pump() {
        return reader.read().then(function (r) {
          if (r.done) return;
          buf += dec.decode(r.value, { stream: true });
          var nl;
          while ((nl = buf.indexOf('\n')) >= 0) {
            var line = buf.slice(0, nl).trim();
            buf = buf.slice(nl + 1);
            if (line.indexOf('data:') !== 0) continue;
            var data = line.slice(5).trim();
            if (data === '[DONE]') { buf = ''; break; }
            try {
              var j = JSON.parse(data);
              var ch = j.choices && j.choices[0];
              var delta = ch && ch.delta && ch.delta.content;
              if (delta) {
                reply.content += delta;
                // Re-parsing markdown per token would be wasteful, so repaint
                // on the next frame instead of on every chunk.
                if (!pending) { pending = true; requestAnimationFrame(flush); }
              }
              if (j.usage) reply.usage = j.usage;
            } catch (e) { /* a partial or non-JSON line */ }
          }
          return pump();
        });
      })();
    }).catch(function (e) {
      if (e.name === 'AbortError') {
        // Kept out of `content`: the partial text is genuine model output and
        // belongs in context, the marker does not.
        reply.stopped = true;
      } else {
        reply.error = true;
        reply.content = e.message || 'Request failed';
      }
    }).then(function () {
      reply.streaming = false;
      if (!reply.content && !reply.error) reply.empty = true;
      if (reply.usage) {
        $('usage').textContent = num(reply.usage.prompt_tokens) + ' in / ' +
          num(reply.usage.completion_tokens) + ' out';
      }
      abort = null;
      setBusy(false);
      touch(c);
      renderThread(true);
      refresh();
    });
  }

  $('pg-send').addEventListener('click', send);
  $('pg-stop').addEventListener('click', function () { if (abort) abort.abort(); });

  function autoGrow() {
    var t = $('pg-input');
    t.style.height = 'auto';
    t.style.height = Math.min(t.scrollHeight, 210) + 'px';
  }

  $('pg-input').addEventListener('input', autoGrow);
  $('pg-input').addEventListener('keydown', function (e) {
    if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); send(); }
  });
  $('sys-input').addEventListener('change', function () {
    var c = current();
    if (c) { c.system = $('sys-input').value.trim(); touch(c); }
  });
  $('pg-model').addEventListener('change', function () {
    var c = current();
    if (c) { c.model = $('pg-model').value; touch(c); }
  });

  // ── Views ─────────────────────────────────────────────────────────────

  function showView(name) {
    ['chat', 'mesh', 'settings'].forEach(function (v) {
      $('view-' + v).classList.toggle('on', v === name);
    });
    Array.prototype.forEach.call(document.querySelectorAll('.tab'), function (t) {
      var selected = t.getAttribute('data-view') === name;
      t.classList.toggle('on', selected);
      t.setAttribute('aria-selected', selected ? 'true' : 'false');
    });
    try { location.hash = name === 'chat' ? '' : name; } catch (e) { /* ignore */ }
    if (name !== 'chat') closeDrawer();
  }

  var TAB_ORDER = ['chat', 'mesh', 'settings'];
  Array.prototype.forEach.call(document.querySelectorAll('.tab'), function (t) {
    t.addEventListener('click', function () { showView(t.getAttribute('data-view')); });
    t.addEventListener('keydown', function (e) {
      var step = e.key === 'ArrowRight' ? 1 : (e.key === 'ArrowLeft' ? -1 : 0);
      if (!step) return;
      e.preventDefault();
      var i = TAB_ORDER.indexOf(t.getAttribute('data-view'));
      var next = TAB_ORDER[(i + step + TAB_ORDER.length) % TAB_ORDER.length];
      showView(next);
      var el = document.querySelector('.tab[data-view="' + next + '"]');
      if (el) el.focus();
    });
  });

  // ── Mesh view ─────────────────────────────────────────────────────────

  var ICON = {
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
    var cls = function (c, extra) {
      var parts = [];
      if (extra) parts.push(extra);
      if (c.hide) parts.push('h-sm');
      return parts.length ? ' class="' + parts.join(' ') + '"' : '';
    };
    var head = cols.map(function (c) { return '<th' + cls(c) + '>' + esc(c.label) + '</th>'; }).join('');
    var body = rows.map(function (r) {
      return '<tr>' + cols.map(function (c) {
        return '<td' + cls(c, c.num ? 'num' : '') + '>' + c.cell(r) + '</td>';
      }).join('') + '</tr>';
    }).join('');
    return '<table><thead><tr>' + head + '</tr></thead><tbody>' + body + '</tbody></table>';
  }

  // Health comes from consecutive_failures, which distinguishes a peer that is
  // broken right now from one that merely has old failures on its record.
  // A peer's state for display. What the connection says comes first: the
  // request counters describe traffic that already happened, and a peer that
  // has since died still has a perfect record. It used to be shown as
  // "healthy" for as long as it stayed in the table.
  function peerHealth(p) {
    if (p.connected === false) return { k: 'down', label: 'disconnected' };
    if (p.accepting_requests === false) return { k: 'warn', label: 'not accepting' };
    return health(p.metrics);
  }

  function health(m) {
    if (!m) return { k: '', label: 'unknown' };
    if (m.consecutive_failures >= 3) return { k: 'down', label: 'failing' };
    if (m.consecutive_failures > 0) return { k: 'warn', label: 'degraded' };
    return { k: 'up', label: 'healthy' };
  }

  function renderStats(s, peers) {
    var wins = peers.reduce(function (a, p) { return a + (p.metrics.successes || 0); }, 0);
    var fails = peers.reduce(function (a, p) { return a + (p.metrics.failures || 0); }, 0);
    var healthy = peers.filter(function (p) { return peerHealth(p).k === 'up'; }).length;
    var unwell = peers.length - healthy;
    var local = (s.local_models || []).length;
    var viaMesh = (s.mesh_models || []).length;
    var rate = wins + fails > 0 ? Math.round(pct(wins, wins + fails)) + '%' : 'n/a';

    var tile = function (k, v, sub) {
      return '<div class="stat"><div class="stat-k">' + esc(k) + '</div>' +
        '<div class="stat-v">' + v + '</div><div class="stat-sub">' + sub + '</div></div>';
    };

    paint($('stats'),
      tile('Mesh',
        '<span class="c-' + (s.mesh_active ? 'ok' : 'bad') + '">' +
        (s.mesh_active ? 'up' : 'off') + '</span>',
        s.mesh_active ? 'listening for peers' : 'started without mesh networking') +
      tile('Peers', num(s.peer_count),
        peers.length
          ? esc(healthy + ' healthy') + (unwell
            ? ' <span class="tag warn">' + esc(unwell + (unwell === 1 ? ' needs' : ' need') + ' attention') + '</span>'
            : '')
          : 'none connected') +
      tile('Models', num(local + viaMesh), esc(local + ' local') + ' &middot; ' + esc(viaMesh + ' via mesh')) +
      tile('Routed', num(s.total_mesh_requests),
        wins + fails > 0 ? esc(rate + ' success, ' + num(fails) + ' failed') : 'no mesh traffic yet')
    );
  }

  // Two tables over the same peers with different jobs. The Mesh tab answers
  // "how is this peer behaving", so it carries the metrics. Settings answers
  // "is this the peer I mean, and do I want it gone", so it carries identity
  // and the action and drops the rest: the full metric set does not fit the
  // narrower settings column, and scrolling the action out of sight is worse
  // than not showing latency here.
  function peerRows(peers, mode) {
    var manage = mode === 'manage';
    // Routing picks the lowest score, so show preference rather than the raw
    // number alone: the peer a request would go to first reads as a full bar.
    var scores = peers.map(function (p) { return p.routing_score || 0; });
    var best = Math.min.apply(null, scores), worst = Math.max.apply(null, scores);

    var cols = [
      { label: 'Peer', cell: function (p) {
          var h = peerHealth(p);
          return '<div class="peer-id"><span class="pulse ' + h.k + '" title="' + esc(h.label) + '"></span>' +
            '<span><span class="nm">' + esc(p.node_name) + '</span><br>' +
            '<span class="fp">' + esc(p.fingerprint) + '</span></span></div>';
        } },
      { label: 'Address', hide: true, cell: function (p) {
          return '<span class="mono c-muted">' + esc(p.addr) + '</span>';
        } },
      { label: 'Health', cell: function (p) {
          var h = peerHealth(p);
          var c = h.k === 'up' ? 'ok' : (h.k === 'warn' ? 'warn' : 'bad');
          return '<span class="tag ' + c + '">' + esc(h.label) + '</span>';
        } },
      { label: 'Models', num: true, hide: true, skip: manage,
        cell: function (p) { return num(p.model_count); } },
      // Residency and accelerator are only known for peers whose backend
      // reports them. A peer that cannot say is shown as unknown rather than
      // as CPU-only, matching how routing reads it.
      { label: 'Loaded', hide: true, skip: manage, cell: function (p) {
          var loaded = p.loaded_models || [];
          var acc = p.accelerator === true ? '<span class="tag ok" title="Some model is resident on an accelerator">GPU</span>'
            : (p.accelerator === false ? '<span class="tag warn" title="Models are resident, none on an accelerator">CPU</span>'
            : '<span class="tag" title="This peer does not report residency">unknown</span>');
          if (!loaded.length) {
            return acc + ' <span class="c-muted">nothing loaded</span>';
          }
          return acc + ' <span class="mono" title="' + esc(loaded.join(', ')) +
            '">' + esc(loaded.length === 1 ? loaded[0] : loaded.length + ' resident') + '</span>';
        } },
      { label: 'Routing', hide: true, skip: manage, cell: function (p) {
          var w = worst === best ? 100 : Math.max(8, 100 * (1 - (p.routing_score - best) / (worst - best)));
          return '<div class="meter-wrap" title="Lower score routes first">' +
            '<span class="meter-lab">' + num(p.routing_score) + '</span>' +
            '<span class="meter"><i class="pref" data-w="' + w.toFixed(1) + '"></i></span></div>';
        } },
      { label: 'Traffic', hide: true, skip: manage, cell: function (p) {
          var m = p.metrics, tot = (m.successes || 0) + (m.failures || 0);
          if (!tot) return '<span class="c-muted">no traffic</span>';
          return '<div class="meter-wrap"><span class="meter-lab">' +
            '<span class="c-ok">' + num(m.successes) + '</span> / ' +
            '<span class="c-bad">' + num(m.failures) + '</span></span>' +
            '<span class="meter"><i class="ok" data-w="' + pct(m.successes, tot).toFixed(1) + '"></i>' +
            '<i class="bad" data-w="' + pct(m.failures, tot).toFixed(1) + '"></i></span></div>';
        } },
      { label: 'Latency', num: true, hide: true, skip: manage, cell: function (p) {
          return p.metrics.avg_latency_ms
            ? num(Math.round(p.metrics.avg_latency_ms)) + '<span class="c-muted">ms</span>'
            : '<span class="c-muted">&mdash;</span>';
        } },
      { label: 'Active', num: true, hide: true, skip: manage, cell: function (p) {
          return p.metrics.active_requests
            ? '<span class="active-live"><span class="pulse up"></span>' + num(p.metrics.active_requests) + '</span>'
            : '<span class="c-muted">0</span>';
        } },
    ];
    cols = cols.filter(function (c) { return !c.skip; });
    if (manage) {
      cols.push({ label: '', cell: function (p) {
        return '<button type="button" class="ghost mini" data-remove-peer="' + esc(p.fingerprint) + '">Remove</button>';
      } });
    }
    return table(cols, peers);
  }

  function renderPeers(peers) {
    $('peers-count').textContent = peers.length;
    if (!peers.length) {
      paint($('peers'), empty('peers', 'No peers connected',
        'Add one under Settings, or share your invite so another node can dial in.'));
      paint($('peer-admin'), empty('peers', 'No peers connected',
        'Paste an invite above to link another node.'));
      return;
    }
    paint($('peers'), peerRows(peers, 'monitor'));
    paint($('peer-admin'), peerRows(peers, 'manage'));
  }

  var allModels = [];

  function renderModels() {
    var q = $('model-filter').value.trim().toLowerCase();
    var shown = q ? allModels.filter(function (m) { return m.model.toLowerCase().indexOf(q) >= 0; }) : allModels;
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
    var local = shown.filter(function (m) { return m.local; });
    var mesh = shown.filter(function (m) { return !m.local; });
    var html = '';
    if (local.length) {
      html += '<div class="mgroup"><div class="mgroup-h">Local &middot; ' + local.length + '</div>' +
        local.map(function (m) {
          return '<div class="mrow"><span class="mname">' + esc(m.model) + '</span>' +
            '<span class="via"><span class="tag ok">local</span></span></div>';
        }).join('') + '</div>';
    }
    if (mesh.length) {
      html += '<div class="mgroup"><div class="mgroup-h">Via mesh &middot; ' + mesh.length + '</div>' +
        mesh.map(function (m) {
          return '<div class="mrow"><span class="mname">' + esc(m.model) + '</span>' +
            '<span class="via"><span class="tag accent">' + esc(m.peer) + '</span></span></div>';
        }).join('') + '</div>';
    }
    paint($('models'), html);
  }

  $('model-filter').addEventListener('input', renderModels);

  function renderRoutes(routes) {
    $('routes-count').textContent = routes.length;
    if (!routes.length) {
      paint($('routes'), empty('routes', 'Nothing routed over the mesh yet',
        'Requests answered by the local backend are not listed here.'));
      return;
    }
    // Newest first in the payload; the strip reads left to right as oldest to
    // newest so it matches the usual reading of a timeline.
    var strip = routes.slice(0, 40).reverse().map(function (r) {
      return '<i class="' + (r.ok ? '' : 'bad') + '" data-h="' + (r.ok ? 100 : 60) + '"></i>';
    }).join('');

    paint($('routes'), '<div class="spark" aria-hidden="true">' + strip + '</div>' +
      routes.slice(0, 8).map(function (r) {
        return '<div class="route"><span class="pulse ' + (r.ok ? 'up' : 'down') + '"></span>' +
          '<span class="rmodel">' + esc(r.model) + '</span>' +
          '<span class="arrow">&rarr;</span><span class="rpeer">' + esc(r.peer) + '</span>' +
          '<span class="rwhen">' + esc(ago(r.unix_secs)) + '</span></div>';
      }).join(''));
  }

  function renderKeys(keys) {
    show('keys-card', keys.length > 0);
    if (!keys.length) return;
    paint($('keys'), table([
      { label: 'Key', cell: function (k) { return '<span class="nm">' + esc(k.name) + '</span>'; } },
      { label: 'Scope', cell: function (k) {
          return k.scope === 'admin'
            ? '<span class="tag accent">admin</span>'
            : '<span class="tag">' + esc(k.scope || 'inference') + '</span>';
        } },
      { label: 'Requests', num: true, cell: function (k) { return num(k.requests); } },
      { label: 'Prompt', num: true, hide: true, cell: function (k) { return num(k.prompt_tokens); } },
      { label: 'Completion', num: true, hide: true, cell: function (k) { return num(k.completion_tokens); } },
      { label: 'Limit', cell: function (k) {
          return k.rate_per_minute != null
            ? '<span class="tag mono">' + esc(k.rate_per_minute) + '/min</span>'
            : '<span class="c-muted">none</span>';
        } },
    ], keys));
  }

  function renderNodeInfo(s) {
    paint($('node-info'),
      '<div class="kv"><span class="k">Node name</span><span class="v">' + esc(s.node_name || '') + '</span></div>' +
      '<div class="kv"><span class="k">Mesh</span><span class="v">' + (s.mesh_active ? 'active' : 'disabled') + '</span></div>' +
      '<div class="kv"><span class="k">Connected peers</span><span class="v">' + num(s.peer_count) + '</span></div>' +
      '<div class="kv"><span class="k">Mesh requests</span><span class="v">' + num(s.total_mesh_requests) + '</span></div>' +
      '<div class="kv"><span class="k">OpenAI endpoint</span><span class="v">' + esc(location.origin) + '/v1</span></div>');
  }

  function modelOptions(models) {
    var sel = $('pg-model');
    var names = [];
    models.forEach(function (m) { if (names.indexOf(m.model) < 0) names.push(m.model); });
    var existing = Array.prototype.map.call(sel.options, function (o) { return o.value; });
    var same = names.length === existing.length && names.every(function (n, i) { return n === existing[i]; });
    if (same) return;
    var keep = sel.value;
    sel.innerHTML = names.map(function (n) {
      return '<option value="' + esc(n) + '">' + esc(n) + '</option>';
    }).join('');
    var c = current();
    var want = (c && c.model) || keep;
    if (want && names.indexOf(want) >= 0) sel.value = want;
  }

  // Scope of the key in use, from /v1/status: null until the first response.
  // An inference key is served a reduced status (model names only) and gets
  // 403 from every management route, so nothing below asks for those.
  var scope = null;

  function render(s) {
    var was = scope;
    // A daemon that predates scopes sends none; every key was admin there.
    scope = s.scope === 'inference' ? 'inference' : 'admin';
    document.body.classList.toggle('inference', scope === 'inference');

    if (scope === 'inference') {
      allModels = (s.local_models || []).map(function (m) {
        return { model: m, peer: 'local', local: true };
      }).concat((s.mesh_models || []).map(function (m) {
        return { model: m.model, peer: '', local: false };
      }));
      modelOptions(allModels);
      return;
    }
    if (was !== 'admin') refreshTrust();

    var peers = s.peers || [];
    renderStats(s, peers);
    renderPeers(peers);

    allModels = (s.local_models || []).map(function (m) {
      return { model: m, peer: 'local', local: true };
    }).concat((s.mesh_models || []).map(function (m) {
      return { model: m.model, peer: m.peer, local: false };
    }));
    renderModels();
    modelOptions(allModels);

    renderRoutes(s.recent_routes || []);
    renderKeys(s.auth_keys || []);
    renderNodeInfo(s);
  }

  function refresh() {
    return fetch('/v1/status', { headers: authHeaders() }).then(function (resp) {
      if (resp.status === 401) { showAuth(true); return; }
      if (!resp.ok) { banner('Status ' + resp.status + ' from the proxy.'); setLive('warn', 'stale'); return; }
      $('auth').classList.remove('on');
      banner('');
      setLive('up', 'live');
      return resp.json().then(render);
    }).catch(function () {
      banner('Cannot reach the proxy.');
      setLive('down', 'offline');
    });
  }

  $('save').addEventListener('click', function () {
    var v = $('key').value.trim();
    if (!v) return;
    try { sessionStorage.setItem('infermesh_key', v); } catch (e) { /* private mode */ }
    $('key').value = '';
    // A different key may carry a different scope; the next status says which.
    scope = null;
    refresh();
  });
  $('key').addEventListener('keydown', function (e) { if (e.key === 'Enter') $('save').click(); });

  // ── Settings: peers ───────────────────────────────────────────────────

  function addPeer() {
    var invite = $('peer-invite').value.trim();
    var out = $('peer-add-out');
    if (!invite) { $('peer-invite').focus(); return; }
    out.classList.remove('hide');
    note(out, 'muted', 'Connecting…');
    $('peer-add').disabled = true;
    fetch('/v1/peers', { method: 'POST', headers: jsonHeaders(), body: JSON.stringify({ invite: invite }) })
      .then(function (resp) {
        if (resp.status === 401) { showAuth(true); note(out, 'err', 'This proxy requires an API key.'); return; }
        return resp.json().catch(function () { return {}; }).then(function (j) {
          if (!resp.ok) {
            note(out, 'err', (j.error && j.error.message) || ('Error ' + resp.status));
            return;
          }
          note(out, 'ok', 'Connected to peer ' + (j.fingerprint || '') + '.');
          $('peer-invite').value = '';
          refresh();
        });
      })
      .catch(function (e) { note(out, 'err', 'Request failed: ' + e.message); })
      .then(function () { $('peer-add').disabled = false; });
  }

  $('peer-add').addEventListener('click', addPeer);
  $('peer-invite').addEventListener('keydown', function (e) { if (e.key === 'Enter') addPeer(); });

  $('invite-show').addEventListener('click', function () {
    var out = $('invite-out');
    out.classList.remove('hide');
    note(out, 'muted', 'Generating…');
    fetch('/v1/invite', { method: 'POST', headers: jsonHeaders(), body: '{}' })
      .then(function (resp) {
        if (resp.status === 401) { showAuth(true); note(out, 'err', 'This proxy requires an API key.'); return; }
        return resp.json().catch(function () { return {}; }).then(function (j) {
          if (!resp.ok) {
            note(out, 'err', (j.error && j.error.message) || ('Error ' + resp.status));
            return;
          }
          out.className = 'note';
          // A loopback address is all the node can offer by default: it does
          // not know which of its addresses another machine can reach.
          var caveat = j.local_only
            ? '<span class="invite-warn">This invite advertises ' + esc(j.addr) +
              ', a loopback address, so it only works for a node on this same machine. ' +
              'For another machine, run <code>infermesh invite create --addr ' +
              '&lt;this-machine-ip&gt;:' + esc(String(j.addr).split(':').pop()) +
              '</code> on this node.</span>'
            : '';
          out.innerHTML = 'Share this with the node you want to connect (advertises ' +
            esc(j.addr) + '):<span class="invite-code">' + esc(j.invite) + '</span>' + caveat;
        });
      })
      .catch(function (e) { note(out, 'err', 'Request failed: ' + e.message); });
  });

  $('peer-admin').addEventListener('click', function (e) {
    var btn = e.target.closest && e.target.closest('[data-remove-peer]');
    if (!btn) return;
    var fp = btn.getAttribute('data-remove-peer');
    if (!confirm('Disconnect and forget peer ' + fp + '?')) return;
    var out = $('peer-add-out');
    out.classList.remove('hide');
    btn.disabled = true;
    fetch('/v1/peers/' + encodeURIComponent(fp), { method: 'DELETE', headers: authHeaders() })
      .then(function (resp) {
        if (resp.status === 401) { showAuth(true); return; }
        // A rejected removal used to look exactly like a successful one: the
        // row came back on the next refresh with nothing to explain why.
        if (!resp.ok) {
          return resp.json().catch(function () { return {}; }).then(function (j) {
            note(out, 'err', (j.error && j.error.message) || ('Could not remove peer (status ' + resp.status + ')'));
            btn.disabled = false;
          });
        }
        note(out, 'ok', 'Removed peer ' + fp + '.');
        refresh();
      })
      .catch(function (err) {
        note(out, 'err', 'Could not remove peer: ' + err.message);
        btn.disabled = false;
      });
  });

  // ── Settings: trust ───────────────────────────────────────────────────

  var trustDefaultAllow = true;

  function refreshTrust() {
    // Admin only. Before the first status the scope is unknown, and asking
    // anyway would be a guaranteed 403 for an inference key; render() calls
    // this as soon as it learns the key is an admin one.
    if (scope !== 'admin') return Promise.resolve();
    return fetch('/v1/trust', { headers: authHeaders() }).then(function (resp) {
      if (!resp.ok) { show('trust-card', false); return; }
      return resp.json().then(function (p) {
        show('trust-card', true);
        trustDefaultAllow = !!p.default_allow;
        var d = $('trust-default');
        d.className = 'tag ' + (trustDefaultAllow ? 'warn' : 'ok');
        d.textContent = trustDefaultAllow ? 'ungranted peers allowed' : 'ungranted peers denied';
        var grants = p.grants || [];
        // Who each granted key belongs to, in the fingerprint and name the
        // peers table uses, so a grant can be matched to a peer by eye.
        var who = {};
        (p.peers || []).forEach(function (x) { who[x.peer] = x; });
        if (!grants.length) {
          paint($('trust-grants'), '<div class="empty"><p class="empty-t">No per-peer grants</p>' +
            '<p class="empty-h">Every peer is judged by the default above.</p></div>');
          return;
        }
        paint($('trust-grants'), table([
          { label: 'Peer', cell: function (g) {
              var w = who[g.peer];
              if (!w) return '<span class="mono c-muted">' + esc((g.peer || '').slice(0, 16)) + '…</span>';
              return (w.node_name ? '<span class="nm">' + esc(w.node_name) + '</span> ' : '') +
                '<span class="mono c-muted">' + esc(w.fingerprint) + '</span>';
            } },
          { label: 'Models', cell: function (g) {
              return (g.models && g.models.length)
                ? '<span class="mono">' + esc(g.models.join(', ')) + '</span>'
                : '<span class="tag bad">deny-all</span>';
            } },
          { label: 'Pull', hide: true, cell: function (g) {
              // Whether this peer may make the node download a model.
              return g.allow_pull
                ? '<span class="tag">allowed</span>'
                : '<span class="c-muted">no</span>';
            } },
          { label: 'Rate', hide: true, cell: function (g) {
              return g.rate_per_minute != null
                ? '<span class="tag mono">' + esc(g.rate_per_minute) + '/min</span>'
                : '<span class="c-muted">none</span>';
            } },
          { label: 'Note', hide: true, cell: function (g) {
              return g.note ? esc(g.note) : '<span class="c-muted">&mdash;</span>';
            } },
          { label: '', cell: function (g) {
              // Revoke turns the entry into deny-all; Remove deletes it so the
              // peer follows the default again. An entry that is already
              // deny-all has nothing left to revoke.
              var revoked = !(g.models && g.models.length);
              return (revoked ? '' :
                  '<button type="button" class="ghost mini" data-revoke-peer="' + esc(g.peer) + '">Revoke</button> ') +
                '<button type="button" class="ghost mini" data-remove-peer="' + esc(g.peer) + '">Remove</button>';
            } },
        ], grants));
      });
    }).catch(function () { show('trust-card', false); });
  }

  function trustEdit(payload) {
    var out = $('trust-out');
    out.classList.remove('hide');
    note(out, 'muted', 'Applying…');
    fetch('/v1/trust', { method: 'POST', headers: jsonHeaders(), body: JSON.stringify(payload) })
      .then(function (resp) {
        if (resp.status === 401) { showAuth(true); note(out, 'err', 'This proxy requires an API key.'); return; }
        return resp.json().catch(function () { return {}; }).then(function (j) {
          if (!resp.ok) {
            note(out, 'err', (j.error && j.error.message) || ('Error ' + resp.status));
            return;
          }
          note(out, 'ok', 'Trust policy updated.');
          refreshTrust();
        });
      })
      .catch(function (e) { note(out, 'err', 'Request failed: ' + e.message); });
  }

  $('trust-toggle').addEventListener('click', function () {
    trustEdit({ action: 'set_default', allow: !trustDefaultAllow });
  });
  $('trust-grants').addEventListener('click', function (e) {
    var btn = e.target.closest && e.target.closest('[data-revoke-peer]');
    if (btn) {
      if (!confirm('Deny this peer everything, whatever the default says?')) return;
      trustEdit({ action: 'revoke', peer: btn.getAttribute('data-revoke-peer') });
      return;
    }
    btn = e.target.closest && e.target.closest('[data-remove-peer]');
    if (!btn) return;
    var consequence = trustDefaultAllow
      ? 'The default allows ungranted peers, so this peer will be allowed every model.'
      : 'The default denies ungranted peers, so this peer will be denied.';
    if (!confirm('Delete this entry? ' + consequence)) return;
    trustEdit({ action: 'remove', peer: btn.getAttribute('data-remove-peer') });
  });

  // ── Poll loop ─────────────────────────────────────────────────────────
  // Self-scheduling rather than a fixed interval, so a slow response delays
  // the next poll instead of stacking requests behind it, and a hidden tab
  // stops polling altogether instead of talking to the proxy in the
  // background forever.

  function tick() {
    var wait = document.hidden ? Promise.resolve() : refresh();
    wait.then(function () { setTimeout(tick, 3000); });
  }

  function tickTrust() {
    var wait = document.hidden ? Promise.resolve() : refreshTrust();
    wait.then(function () { setTimeout(tickTrust, 6000); });
  }

  document.addEventListener('visibilitychange', function () {
    if (!document.hidden) { refresh(); refreshTrust(); }
  });

  // ── Start ─────────────────────────────────────────────────────────────

  var hash = (location.hash || '').replace('#', '');
  showView(hash === 'mesh' || hash === 'settings' ? hash : 'chat');
  renderRail();
  renderThread();
  autoGrow();
  tick();
  tickTrust();
})();
