// Markdown rendering and syntax highlighting for assistant messages.
//
// Everything here processes text that came off the mesh, which means it came
// from a peer, which means it is not trusted. The page's content security
// policy is the backstop that stops injected script from executing, but this
// module is the part that is supposed to make injection impossible in the
// first place, so it is written to be safe on its own:
//
//   1. Control characters are stripped from the input, including NUL. The
//      placeholders used while parsing are built from NUL, so stripping it
//      first is what makes a placeholder unforgeable by the input.
//   2. Fenced code and inline code are lifted out into placeholders before
//      anything else, so their contents can never be reinterpreted as markup.
//   3. Everything that remains is HTML-escaped *before* any markdown
//      transformation runs. Every transformation therefore operates on text
//      that is already inert, and only ever adds tags of its own.
//   4. Link targets are checked against an allowlist of schemes. Anything
//      else renders as plain text rather than as a link.
//
// The highlighter tokenizes the raw source but escapes each token as it is
// emitted, so it never has to reason about entities in already-escaped text.
//
// No DOM access, so this file can be exercised directly under node. See
// scripts/test-dashboard-md.js.
(function (root) {
  'use strict';

  function esc(s) {
    return String(s).replace(/[&<>"']/g, function (c) {
      return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c];
    });
  }

  // ── Syntax highlighting ────────────────────────────────────────────────

  var KEYWORDS = {
    js: 'as async await break case catch class const continue debugger default delete do else export extends finally for from function get if import in instanceof let new of return set static super switch this throw try typeof var void while yield true false null undefined',
    rust: 'as async await break const continue crate dyn else enum extern fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait type unsafe use where while true false',
    python: 'and as assert async await break class continue def del elif else except finally for from global if import in is lambda nonlocal not or pass raise return try while with yield True False None',
    go: 'break case chan const continue default defer else fallthrough for func go goto if import interface map package range return select struct switch type var true false nil',
    json: 'true false null',
    bash: 'if then else elif fi for in while do done case esac function return export local source set unset trap shift',
    sql: 'select from where insert into update delete create table drop alter add join left right full inner outer on group by order having limit offset values as and or not null is distinct union all primary key foreign references index view',
    yaml: 'true false null yes no on off',
    toml: 'true false',
  };

  var ALIAS = {
    javascript: 'js', jsx: 'js', ts: 'js', typescript: 'js', tsx: 'js', mjs: 'js', cjs: 'js',
    py: 'python', rs: 'rust', golang: 'go', sh: 'bash', shell: 'bash', zsh: 'bash', console: 'bash',
    yml: 'yaml', postgres: 'sql', psql: 'sql', mysql: 'sql',
  };

  var HASH_COMMENT = '#[^\\n]*';
  var SLASH_COMMENT = '\\/\\/[^\\n]*|\\/\\*[\\s\\S]*?\\*\\/';

  var COMMENT = {
    js: SLASH_COMMENT, rust: SLASH_COMMENT, go: SLASH_COMMENT, css: '\\/\\*[\\s\\S]*?\\*\\/',
    python: HASH_COMMENT, bash: HASH_COMMENT, yaml: HASH_COMMENT, toml: HASH_COMMENT,
    sql: '--[^\\n]*|\\/\\*[\\s\\S]*?\\*\\/',
  };

  var STRING =
    '"(?:\\\\.|[^"\\\\])*"' +
    "|'(?:\\\\.|[^'\\\\])*'" +
    '|`(?:\\\\.|[^`\\\\])*`';

  var cache = {};

  function pattern(lang) {
    if (cache[lang]) return cache[lang];
    var parts = [];
    if (COMMENT[lang]) parts.push('(?<com>' + COMMENT[lang] + ')');
    parts.push('(?<str>' + STRING + ')');
    parts.push('(?<num>\\b\\d[\\d_]*(?:\\.\\d+)?(?:[eE][+-]?\\d+)?\\b)');
    if (KEYWORDS[lang]) {
      parts.push('(?<kw>\\b(?:' + KEYWORDS[lang].trim().split(/\s+/).join('|') + ')\\b)');
    }
    parts.push('(?<fn>\\b[A-Za-z_]\\w*(?=\\s*\\())');
    parts.push('(?<typ>\\b[A-Z][A-Za-z0-9_]*\\b)');
    cache[lang] = new RegExp(parts.join('|'), 'g');
    return cache[lang];
  }

  function highlight(code, lang) {
    lang = ALIAS[lang] || lang;
    // An unknown language still gets strings and numbers, which is most of
    // the readability win, without pretending to know its keywords.
    var re = pattern(KEYWORDS[lang] || COMMENT[lang] ? lang : '_plain');
    var out = '';
    var last = 0;
    var m;
    re.lastIndex = 0;
    while ((m = re.exec(code)) !== null) {
      if (m[0] === '') { re.lastIndex++; continue; }
      if (m.index > last) out += esc(code.slice(last, m.index));
      var cls = null;
      for (var k in m.groups) {
        if (m.groups[k] !== undefined) { cls = k; break; }
      }
      // The token text is escaped here, so the highlighter can work on raw
      // source and never has to parse around existing entities.
      out += '<span class="t-' + cls + '">' + esc(m[0]) + '</span>';
      last = m.index + m[0].length;
    }
    out += esc(code.slice(last));
    return out;
  }

  function codeBlock(code, lang) {
    var label = (lang || '').toLowerCase();
    return '<figure class="code">' +
      '<figcaption class="code-bar">' +
      '<span class="code-lang">' + esc(label || 'text') + '</span>' +
      '<button type="button" class="code-copy" data-copy>Copy</button>' +
      '</figcaption>' +
      '<pre><code>' + highlight(code, label) + '</code></pre></figure>';
  }

  // ── Markdown ───────────────────────────────────────────────────────────

  var SAFE_HREF = /^(?:https?:\/\/|mailto:|#)/i;

  function inline(text) {
    // `text` is already HTML-escaped. Every rule below only inserts tags of
    // its own around it, so nothing here can introduce markup from the input.
    return text
      .replace(/\[([^\]\n]*)\]\(([^)\s]+)\)/g, function (m, label, href) {
        if (!SAFE_HREF.test(href)) return m;
        return '<a href="' + href + '" target="_blank" rel="noopener noreferrer nofollow">' +
          label + '</a>';
      })
      .replace(/\*\*([^\n]+?)\*\*/g, '<strong>$1</strong>')
      .replace(/__([^\n]+?)__/g, '<strong>$1</strong>')
      .replace(/(^|[^*\w])\*([^*\n]+?)\*(?!\*)/g, '$1<em>$2</em>')
      .replace(/(^|[^_\w])_([^_\n]+?)_(?!_)/g, '$1<em>$2</em>')
      .replace(/~~([^\n]+?)~~/g, '<del>$1</del>');
  }

  function blocks(src, parts) {
    var lines = src.split('\n');
    var out = [];
    var para = [];
    var i = 0;

    function flush() {
      if (!para.length) return;
      out.push('<p>' + inline(para.join('\n')).replace(/\n/g, '<br>') + '</p>');
      para = [];
    }

    while (i < lines.length) {
      var line = lines[i];
      var whole = line.match(/^\u0000(\d+)\u0000\s*$/);

      if (whole) { flush(); out.push(parts[+whole[1]] || ''); i++; continue; }

      if (/^\s*$/.test(line)) { flush(); i++; continue; }

      var h = line.match(/^(#{1,6})\s+(.*)$/);
      if (h) {
        flush();
        var lvl = h[1].length;
        out.push('<h' + lvl + '>' + inline(h[2].trim()) + '</h' + lvl + '>');
        i++;
        continue;
      }

      if (/^\s*(?:---+|\*\*\*+|___+)\s*$/.test(line)) { flush(); out.push('<hr>'); i++; continue; }

      if (/^\s*&gt;\s?/.test(line)) {
        flush();
        var quote = [];
        while (i < lines.length && /^\s*&gt;\s?/.test(lines[i])) {
          quote.push(lines[i].replace(/^\s*&gt;\s?/, ''));
          i++;
        }
        out.push('<blockquote>' + blocks(quote.join('\n'), parts) + '</blockquote>');
        continue;
      }

      var bullet = /^\s*[-*+]\s+(.*)$/;
      var number = /^\s*(\d+)[.)]\s+(.*)$/;
      if (bullet.test(line) || number.test(line)) {
        flush();
        var ordered = !bullet.test(line);
        var rule = ordered ? number : bullet;
        // A list interrupted by a code block resumes as a new list, so it
        // keeps the number its first line carries instead of restarting at 1.
        // The value is parsed digits and nothing else, and long runs of
        // digits are ignored rather than emitted.
        var open = '<ol>';
        if (ordered) {
          var digits = line.match(number)[1];
          if (digits.length <= 9 && parseInt(digits, 10) !== 1) {
            open = '<ol start="' + parseInt(digits, 10) + '">';
          }
        }
        var items = [];
        while (i < lines.length && rule.test(lines[i])) {
          var parts2 = lines[i].match(rule);
          items.push('<li>' + inline(parts2[parts2.length - 1]) + '</li>');
          i++;
        }
        out.push(ordered ? open + items.join('') + '</ol>' : '<ul>' + items.join('') + '</ul>');
        continue;
      }

      para.push(line);
      i++;
    }
    flush();
    return out.join('');
  }

  function render(src) {
    if (src == null) return '';
    src = String(src).replace(/\r\n?/g, '\n');
    // Strip control characters. This includes NUL, which the placeholders
    // below are built from, so the input cannot forge one.
    src = src.replace(/[\u0000-\u0008\u000B\u000C\u000E-\u001F\u007F]/g, '');

    var parts = [];
    function hold(html) {
      parts.push(html);
      return '\u0000' + (parts.length - 1) + '\u0000';
    }

    // Fenced code first, so nothing inside a fence is ever treated as markup
    // or as markdown.
    src = src.replace(
      /(^|\n)[ \t]*```([A-Za-z0-9_+#.-]*)[ \t]*\n([\s\S]*?)(?:\n[ \t]*```|$)/g,
      function (m, pre, lang, code) {
        return pre + hold(codeBlock(code, lang));
      }
    );
    // An unterminated fence still opens a block rather than leaking its body
    // into the paragraph flow.
    src = src.replace(/(^|\n)[ \t]*```([A-Za-z0-9_+#.-]*)[ \t]*\n?([\s\S]*)$/g,
      function (m, pre, lang, code) {
        return pre + hold(codeBlock(code, lang));
      });

    src = src.replace(/`([^`\n]+)`/g, function (m, code) {
      return hold('<code class="inline">' + esc(code) + '</code>');
    });

    // Whole-line placeholders are reinstated by the block walker so a code
    // block is not wrapped in a paragraph; inline ones are reinstated here.
    return blocks(esc(src), parts).replace(/\u0000(\d+)\u0000/g, function (m, i) {
      return parts[+i] || '';
    });
  }

  var MD = { render: render, highlight: highlight, esc: esc };

  if (typeof module !== 'undefined' && module.exports) module.exports = MD;
  else root.MD = MD;
})(typeof globalThis !== 'undefined' ? globalThis : this);
