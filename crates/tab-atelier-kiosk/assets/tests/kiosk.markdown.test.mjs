// Self-check for the report viewer's Markdown renderer (assets/markdown.js):
// the constructs the outbox reports actually use, and the XSS-safe contract —
// every text run is escaped, raw HTML is shown as text, only http(s) links.
//
// Run: node assets/tests/kiosk.markdown.test.mjs
import assert from "node:assert/strict";
import { renderMarkdown, renderInline, escapeHtml } from "../markdown.js";

// ============================== block constructs =============================
{
  const html = renderMarkdown("# Titre\n\nUn paragraphe.\n\n## Sous-titre\n");
  assert.match(html, /<h1>Titre<\/h1>/, "h1");
  assert.match(html, /<p>Un paragraphe\.<\/p>/, "paragraph");
  assert.match(html, /<h2>Sous-titre<\/h2>/, "h2");
}

// ============================== GFM table ===================================
{
  const md = "| Quoi | État |\n|---|---:|\n| `compta-tooling` | **OK** |\n| b | `x | y` |\n";
  const html = renderMarkdown(md);
  assert.match(html, /<table>/, "a table");
  assert.match(html, /<th>Quoi<\/th>/, "header cell rendered inline");
  assert.match(html, /<th style="text-align:right">État<\/th>/, "right alignment honoured");
  assert.match(html, /<td style="text-align:right"><strong>OK<\/strong><\/td>/, "bold in a cell");
  assert.match(html, /<td><code>compta-tooling<\/code><\/td>/, "inline code in a cell");
}

// ============================== lists =======================================
{
  const md = "- un\n- deux\n  - imbriqué\n    - encore\n- [x] fait\n- [ ] à faire\n";
  const html = renderMarkdown(md);
  assert.match(html, /<ul><li>un<\/li><li>deux\s*<ul><li>imbriqué\s*<ul><li>encore<\/li><\/ul><\/li><\/ul><\/li>/, "nested list");
  assert.match(html, /<li>☑ fait<\/li>/, "checked task");
  assert.match(html, /<li>☐ à faire<\/li>/, "unchecked task");
  const ol = renderMarkdown("1. premier\n2. second\n");
  assert.match(ol, /<ol><li>premier<\/li><li>second<\/li><\/ol>/, "ordered list");
}

// ============================== code fences =================================
{
  const md = "```sh\necho \"<b>hi</b>\"\n**not bold**\n```\n";
  const html = renderMarkdown(md);
  assert.match(html, /<pre class="md-code" data-lang="sh"><code>/, "fenced code with lang");
  assert.match(html, /&lt;b&gt;hi&lt;\/b&gt;/, "code content escaped");
  assert.match(html, /\*\*not bold\*\*/, "markdown inside code is literal");
}

// ============================== blockquote + rule ===========================
{
  const html = renderMarkdown("> Une note\n> sur deux lignes\n\n---\n");
  assert.match(html, /<blockquote><p>Une note sur deux lignes<\/p><\/blockquote>/, "quote lines joined");
  assert.match(html, /<hr>/, "horizontal rule");
}

// ============================== inline ======================================
{
  assert.equal(renderInline("**gras** et *italique* et ~~barré~~"), "<strong>gras</strong> et <em>italique</em> et <del>barré</del>");
  assert.equal(renderInline("`code` puis **gras avec `code`**"), "<code>code</code> puis <strong>gras avec <code>code</code></strong>");
  assert.equal(renderInline("snake_case_name stays"), "snake_case_name stays", "underscore inside a word is not emphasis");
  assert.equal(
    renderInline("voir [le doc](https://example.org/a) et https://example.org/b."),
    'voir <a href="https://example.org/a" target="_blank" rel="noopener noreferrer">le doc</a> et ' +
      '<a href="https://example.org/b" target="_blank" rel="noopener noreferrer">https://example.org/b</a>.',
    "markdown link and bare URL; trailing punctuation stays out",
  );
}

// ============================== XSS-safe ====================================
{
  const html = renderMarkdown('<script>alert(1)</script>\n\n<img src=x onerror=alert(1)>\n\n[a](javascript:alert(1))\n');
  assert.ok(!/<script/i.test(html), "no script tag survives");
  assert.ok(!/<img/i.test(html), "no img tag survives");
  assert.ok(!/javascript:/i.test(html.replace(/&[a-z]+;|\[|\]|\(|\)/g, "") ) || !/<a [^>]*javascript:/i.test(html), "javascript: URL never becomes an href");
  assert.ok(html.includes("&lt;script&gt;"), "raw HTML is shown as text");
  assert.equal(escapeHtml(`a&b<c>"d"'e`), "a&amp;b&lt;c&gt;&quot;d&quot;&#39;e", "escapeHtml covers the five chars");
  // An attribute-carrying URL is escaped too.
  assert.ok(!/<a [^>]*onclick/i.test(renderInline('x [y](https://e.org/" onclick="alert(1))')), "quotes in a URL cannot break out of href");
}

console.log("ok - kiosk markdown renderer");
