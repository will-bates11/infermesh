#!/usr/bin/env node
// Tests for the console's markdown renderer.
//
// The renderer turns text that came from a peer into HTML, so most of what is
// checked here is that hostile input stays inert. The page also carries a
// content security policy that blocks script execution outright, but that is
// a backstop: these tests are what say the renderer is correct on its own.
//
// No dependencies and no test framework, so this runs anywhere node does:
//
//   node scripts/test-dashboard-md.js

'use strict';

const MD = require('../crates/infermesh-cli/src/handlers/dashboard/md.js');

let passed = 0;
const failures = [];

function check(name, fn) {
  try {
    fn();
    passed++;
  } catch (e) {
    failures.push(name + '\n    ' + e.message);
  }
}

function assert(cond, msg) {
  if (!cond) throw new Error(msg || 'assertion failed');
}

const ALLOWED_TAGS = new Set([
  'p', 'br', 'strong', 'em', 'del', 'code', 'pre', 'figure', 'figcaption',
  'span', 'button', 'a', 'ul', 'ol', 'li', 'blockquote', 'hr',
  'h1', 'h2', 'h3', 'h4', 'h5', 'h6',
]);
const ALLOWED_ATTRS = new Set(['class', 'href', 'target', 'rel', 'type', 'data-copy', 'start']);
const SAFE_HREF = /^(?:https?:\/\/|mailto:|#)/i;

// Every '<' in the input is escaped before any markdown rule runs, so every
// literal tag in the output is one the renderer chose to emit. Checking that
// set against an allowlist proves nothing from the input reached tag position,
// which substring matching cannot do: escaped text legitimately contains
// things like "onerror=" without them being live attributes.
function inert(html, what) {
  const tagRe = /<\/?([a-zA-Z][a-zA-Z0-9]*)((?:\s[^>]*)?)\/?>/g;
  let m;
  let tags = 0;
  while ((m = tagRe.exec(html)) !== null) {
    tags++;
    const tag = m[1].toLowerCase();
    assert(ALLOWED_TAGS.has(tag), what + ': emitted <' + tag + '>');
    const attrRe = /([a-zA-Z][a-zA-Z0-9-]*)(?:\s*=\s*"([^"]*)")?/g;
    let a;
    while ((a = attrRe.exec(m[2] || '')) !== null) {
      const name = a[1].toLowerCase();
      assert(ALLOWED_ATTRS.has(name), what + ': emitted attribute ' + name + ' on <' + tag + '>');
      if (name === 'href') {
        assert(SAFE_HREF.test(a[2] || ''), what + ': emitted unsafe href ' + a[2]);
      }
      if (name === 'start') {
        assert(tag === 'ol' && /^\d{1,9}$/.test(a[2] || ''), what + ': emitted start=' + a[2] + ' on <' + tag + '>');
      }
    }
  }
  // A '<' that is not part of one of those tags would be unescaped input.
  const bare = (html.match(/</g) || []).length;
  assert(bare === tags, what + ': ' + (bare - tags) + ' unescaped < left in the output');
}

// ── Injection ──────────────────────────────────────────────────────────────

const HOSTILE = [
  '<script>alert(1)</script>',
  '<img src=x onerror=alert(1)>',
  '<svg/onload=alert(1)>',
  '<iframe src="javascript:alert(1)"></iframe>',
  '<body onpageshow=alert(1)>',
  '<details open ontoggle=alert(1)>',
  '<a href="javascript:alert(1)">click</a>',
  '[click](javascript:alert(1))',
  '[click](JaVaScRiPt:alert(1))',
  '[click](data:text/html;base64,PHNjcmlwdD5hbGVydCgxKTwvc2NyaXB0Pg==)',
  '**bold<script>alert(1)</script>**',
  '`<script>alert(1)</script>`',
  '```\n<script>alert(1)</script>\n```',
  '```html\n<img src=x onerror=alert(1)>\n```',
  '> <script>alert(1)</script>',
  '# <img src=x onerror=alert(1)>',
  '- <script>alert(1)</script>',
  '<a href="x" onmouseover="alert(1)">y</a>',
  '"><script>alert(1)</script>',
  "'><img src=x onerror=alert(1)>",
  '<<SCRIPT>alert(1);//<</SCRIPT>',
  '<scr<script>ipt>alert(1)</scr</script>ipt>',
];

HOSTILE.forEach((payload, i) => {
  check('hostile input stays inert [' + i + '] ' + JSON.stringify(payload.slice(0, 40)), () => {
    inert(MD.render(payload), 'payload ' + i);
  });
});

check('a forged placeholder cannot smuggle raw html back in', () => {
  // Placeholders are built from NUL, and NUL is stripped from the input
  // before any are minted, so this must render as ordinary text.
  const out = MD.render('\u00000\u0000 and \u000099\u0000');
  inert(out, 'forged placeholder');
  assert(!out.includes('<figure'), 'input forged a code block: ' + out);
});

check('control characters are stripped rather than passed through', () => {
  const out = MD.render('a\u0001b\u0002c\u0000d');
  assert(out.includes('abcd'), 'expected control characters removed, got ' + out);
});

check('highlighted code escapes its tokens', () => {
  const out = MD.render('```js\nvar x = "<script>alert(1)</script>";\n```');
  inert(out, 'highlighted code');
  assert(out.includes('&lt;script&gt;'), 'code body was not escaped: ' + out);
});

check('an unterminated fence does not leak its body', () => {
  const out = MD.render('```js\n<script>alert(1)</script>');
  inert(out, 'unterminated fence');
});

// ── Rendering ──────────────────────────────────────────────────────────────

check('renders headings', () => {
  assert(MD.render('# Title').includes('<h1>Title</h1>'));
  assert(MD.render('### Deep').includes('<h3>Deep</h3>'));
});

check('renders emphasis', () => {
  assert(MD.render('**bold**').includes('<strong>bold</strong>'));
  assert(MD.render('a *it* b').includes('<em>it</em>'));
  assert(MD.render('~~gone~~').includes('<del>gone</del>'));
});

check('does not treat snake_case as emphasis', () => {
  const out = MD.render('call some_function_name here');
  assert(!out.includes('<em>'), 'snake_case became emphasis: ' + out);
});

check('renders lists', () => {
  const ul = MD.render('- one\n- two');
  assert(ul.includes('<ul>') && (ul.match(/<li>/g) || []).length === 2, ul);
  const ol = MD.render('1. one\n2. two');
  assert(ol.includes('<ol>') && (ol.match(/<li>/g) || []).length === 2, ol);
});

check('renders blockquotes', () => {
  const out = MD.render('> quoted');
  assert(out.includes('<blockquote>') && out.includes('quoted'), out);
});

check('renders inline code without markdown inside it', () => {
  const out = MD.render('use `a **b** c` here');
  assert(out.includes('<code class="inline">'), out);
  assert(!out.includes('<strong>'), 'markdown was applied inside inline code: ' + out);
});

check('a numbered list keeps its number after a code block', () => {
  const out = MD.render('1. one\n\n```\nx\n```\n\n2. two\n3. three');
  assert(out.includes('<ol><li>one</li></ol>'), out);
  assert(out.includes('<ol start="2"><li>two</li><li>three</li></ol>'), out);
});

check('a numbered list may start at another number', () => {
  assert(MD.render('7) seven\n8) eight').includes('<ol start="7"><li>seven</li><li>eight</li></ol>'));
  assert(MD.render('0. zero').includes('<ol start="0">'));
});

check('an absurd list number is not carried into the markup', () => {
  const out = MD.render('99999999999999999999. big');
  assert(out.includes('<ol><li>big</li></ol>'), out);
  inert(out, 'huge list number');
});

check('renders fenced code with a language label and copy control', () => {
  const out = MD.render('```python\nprint("hi")\n```');
  assert(out.includes('<figure class="code">'), out);
  assert(out.includes('>python<'), 'language label missing: ' + out);
  assert(out.includes('data-copy'), 'copy control missing: ' + out);
  assert(out.includes('t-kw') || out.includes('t-str'), 'nothing highlighted: ' + out);
});

check('keeps safe links and demotes unsafe ones to text', () => {
  const ok = MD.render('[docs](https://example.com/a?b=1)');
  assert(ok.includes('href="https://example.com/a?b=1"'), ok);
  assert(ok.includes('rel="noopener noreferrer nofollow"'), ok);
  const bad = MD.render('[x](ftp://example.com)');
  assert(!bad.includes('<a '), 'unsafe scheme became a link: ' + bad);
});

check('preserves paragraph and line breaks', () => {
  const out = MD.render('one\ntwo\n\nthree');
  assert((out.match(/<p>/g) || []).length === 2, out);
  assert(out.includes('<br>'), out);
});

check('handles empty and null input', () => {
  assert(MD.render('') === '');
  assert(MD.render(null) === '');
  assert(MD.render(undefined) === '');
});

check('is not quadratic on a large document', () => {
  const big = ('lorem ipsum dolor sit amet **bold** `code` \n').repeat(4000);
  const started = Date.now();
  MD.render(big);
  const ms = Date.now() - started;
  assert(ms < 4000, 'rendering 4000 lines took ' + ms + 'ms');
});

// ── Report ─────────────────────────────────────────────────────────────────

if (failures.length) {
  console.error('\n' + failures.length + ' failing:\n');
  failures.forEach(f => console.error('  ' + f + '\n'));
  console.error(passed + ' passed, ' + failures.length + ' failed');
  process.exit(1);
}
console.log(passed + ' passed');
