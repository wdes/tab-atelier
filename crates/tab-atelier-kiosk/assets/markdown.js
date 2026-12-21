// SPDX-License-Identifier: MPL-2.0

// A dependency-free Markdown renderer for the report viewer (report_viewer.js).
// The reports are plain .md files from the outbox; this turns them into
// readable HTML with no CDN and no build step.
//
// XSS-safe by construction: every text run is HTML-escaped before it enters the
// output, the only tags that reach the DOM are the ones this module emits, and
// only http(s) URLs become links. Raw HTML in the document is shown as text.
//
// ponytail: covers what the outbox reports use — headings, paragraphs, lists
// (nested, ordered, task), GFM tables, fenced code, blockquotes, rules, inline
// code / bold / italic / strike / links. No setext headings, no reference-style
// links, no inline HTML, no footnotes. Add a crate (pulldown-cmark) the day
// this must follow CommonMark.

const ESCAPES = { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" };

/** HTML-escape a value for text or a double-quoted attribute. */
export function escapeHtml(value) {
  return String(value == null ? "" : value).replace(/[&<>"']/g, (ch) => ESCAPES[ch]);
}

/** Only http(s) targets become anchors — `javascript:` and `data:` stay text. */
function isWebUrl(target) {
  return /^https?:\/\//i.test(String(target || "").trim());
}

/** A bare URL in running text, with its trailing sentence punctuation split off. */
function trimBareUrl(token) {
  const m = /^(.*?)([.,;:!?)\]]*)$/.exec(token);
  return m ? [m[1], m[2]] : [token, ""];
}

/** Inline markdown on one text run. Single left-to-right pass: code spans
 *  first (their content is literal), then links, bare URLs, bold, italic,
 *  strike. Everything else is escaped. */
export function renderInline(raw) {
  const text = String(raw == null ? "" : raw);
  const re = /`([^`\n]+)`|\[([^\]\n]+)\]\(([^()\s]+)\)|(https?:\/\/[^\s<>]+)|\*\*([^*\n]+)\*\*|__([^_\n]+)__|(?<![A-Za-z0-9])_([^_\n]+)_(?![A-Za-z0-9])|\*([^*\n]+)\*|~~([^~\n]+)~~/g;
  let out = "";
  let last = 0;
  let m;
  while ((m = re.exec(text)) !== null) {
    out += escapeHtml(text.slice(last, m.index));
    if (m[1] !== undefined) {
      out += `<code>${escapeHtml(m[1])}</code>`;
    } else if (m[2] !== undefined) {
      out += isWebUrl(m[3])
        ? `<a href="${escapeHtml(m[3].trim())}" target="_blank" rel="noopener noreferrer">${escapeHtml(m[2])}</a>`
        : escapeHtml(m[2]);
    } else if (m[4] !== undefined) {
      const [url, tail] = trimBareUrl(m[4]);
      out += `<a href="${escapeHtml(url)}" target="_blank" rel="noopener noreferrer">${escapeHtml(url)}</a>${escapeHtml(tail)}`;
    } else if (m[5] !== undefined || m[6] !== undefined) {
      out += `<strong>${renderInline(m[5] !== undefined ? m[5] : m[6])}</strong>`;
    } else if (m[7] !== undefined || m[8] !== undefined) {
      out += `<em>${renderInline(m[7] !== undefined ? m[7] : m[8])}</em>`;
    } else if (m[9] !== undefined) {
      out += `<del>${renderInline(m[9])}</del>`;
    }
    last = re.lastIndex;
  }
  out += escapeHtml(text.slice(last));
  return out;
}

/** A table row split on its unescaped pipes, outer pipes dropped, cells trimmed. */
function splitTableRow(line) {
  let s = String(line).trim();
  if (s.startsWith("|")) s = s.slice(1);
  if (s.endsWith("|")) s = s.slice(0, -1);
  return s.split(/(?<!\\)\|/).map((cell) => cell.trim().replace(/\\\|/g, "|"));
}

function isTableDelimiter(cells) {
  return cells.length > 0 && cells.every((cell) => /^:?-{1,}:?$/.test(cell));
}

function leadingSpaces(line) {
  const m = /^\s*/.exec(line);
  return m ? m[0].length : 0;
}

/** Does a line open a block of its own (so it ends a paragraph)? */
function startsBlock(lines, i) {
  const line = lines[i];
  if (/^\s*$/.test(line)) return true;
  if (/^\s{0,3}(?:#{1,6}\s|>)/.test(line)) return true;
  if (/^\s*(?:`{3,}|~{3,})/.test(line)) return true;
  if (/^\s{0,3}(?:-{3,}|\*{3,}|_{3,})\s*$/.test(line)) return true;
  if (/^\s*(?:[-*+]|\d+[.)])\s+/.test(line)) return true;
  if (line.includes("|") && i + 1 < lines.length && isTableDelimiter(splitTableRow(lines[i + 1]))) return true;
  return false;
}

/** A list starting at `lines[start]`: flat items, nested by indentation, loose
 *  or tight, ordered or unordered, with `- [ ]` / `- [x]` task markers. */
function parseList(lines, start) {
  const first = /^(\s*)([-*+]|\d+[.)])\s+(.*)$/.exec(lines[start]);
  const baseIndent = first[1].length;
  const ordered = /\d/.test(first[2]);
  const items = [];
  let i = start;

  while (i < lines.length) {
    const marker = /^(\s*)([-*+]|\d+[.)])\s+(.*)$/.exec(lines[i]);
    if (!marker || marker[1].length !== baseIndent || /\d/.test(marker[2]) !== ordered) break;

    const body = [marker[3]];
    i += 1;
    while (i < lines.length) {
      const next = lines[i];
      if (/^\s*$/.test(next)) {
        // A blank line ends the item unless what follows is indented content.
        let j = i + 1;
        while (j < lines.length && /^\s*$/.test(lines[j])) j += 1;
        if (j < lines.length && leadingSpaces(lines[j]) > baseIndent) {
          body.push("");
          i += 1;
          continue;
        }
        break;
      }
      const sibling = /^(\s*)([-*+]|\d+[.)])\s+/.exec(next);
      if (sibling && sibling[1].length <= baseIndent) break;
      if (leadingSpaces(next) > baseIndent) {
        const strip = Math.min(leadingSpaces(next), baseIndent + 2);
        body.push(next.slice(strip));
        i += 1;
        continue;
      }
      // A lazy continuation line belongs to the current item's paragraph.
      if (!sibling && !startsBlock(lines, i)) {
        body.push(next.trim());
        i += 1;
        continue;
      }
      break;
    }

    let task = "";
    const box = /^\[( |x|X)\]\s+(.*)$/.exec(body[0]);
    if (box) {
      task = box[1] === " " ? "☐ " : "☑ ";
      body[0] = box[2];
    }
    const inner = renderBlocks(body).replace(/^<p>([\s\S]*?)<\/p>/, "$1");
    items.push(`<li>${task}${inner}</li>`);
  }

  const tag = ordered ? "ol" : "ul";
  return { html: `<${tag}>${items.join("")}</${tag}>`, next: i };
}

/** Block markdown: headings, rules, tables, quotes, lists, fenced code,
 *  paragraphs. Returns HTML. */
function renderBlocks(lines) {
  const out = [];
  let i = 0;
  const n = lines.length;

  while (i < n) {
    const line = lines[i];

    if (/^\s*$/.test(line)) {
      i += 1;
      continue;
    }

    // Fenced code block: ``` or ~~~, optional language tag, runs to the fence.
    const fence = /^\s*(`{3,}|~{3,})\s*([\w+.#-]*)\s*$/.exec(line);
    if (fence) {
      const close = new RegExp(`^\\s*${fence[1][0] === "`" ? "`{3,}" : "~{3,}"}\\s*$`);
      const body = [];
      i += 1;
      while (i < n && !close.test(lines[i])) {
        body.push(lines[i]);
        i += 1;
      }
      if (i < n) i += 1; // the closing fence
      const lang = fence[2] ? ` data-lang="${escapeHtml(fence[2])}"` : "";
      out.push(`<pre class="md-code"${lang}><code>${escapeHtml(body.join("\n"))}</code></pre>`);
      continue;
    }

    // ATX heading.
    const heading = /^\s{0,3}(#{1,6})\s+(.*?)\s*#*\s*$/.exec(line);
    if (heading) {
      const level = heading[1].length;
      out.push(`<h${level}>${renderInline(heading[2])}</h${level}>`);
      i += 1;
      continue;
    }

    // Horizontal rule.
    if (/^\s{0,3}(?:-{3,}|\*{3,}|_{3,})\s*$/.test(line)) {
      out.push("<hr>");
      i += 1;
      continue;
    }

    // GFM table: a header row with pipes, then a delimiter row (|---|---|).
    if (line.includes("|") && i + 1 < n) {
      const delimiter = splitTableRow(lines[i + 1]);
      if (isTableDelimiter(delimiter)) {
        const headers = splitTableRow(line);
        const align = delimiter.map((cell) =>
          cell.startsWith(":") && cell.endsWith(":") ? "center" : cell.endsWith(":") ? "right" : "",
        );
        const alignAttr = (k) => (align[k] ? ` style="text-align:${align[k]}"` : "");
        const head = headers.map((cell, k) => `<th${alignAttr(k)}>${renderInline(cell)}</th>`).join("");
        i += 2;
        const rows = [];
        while (i < n && lines[i].includes("|") && !/^\s*$/.test(lines[i])) {
          const cells = splitTableRow(lines[i]);
          rows.push(`<tr>${headers.map((_, k) => `<td${alignAttr(k)}>${renderInline(cells[k] ?? "")}</td>`).join("")}</tr>`);
          i += 1;
        }
        out.push(`<div class="md-table-wrap"><table>${`<thead><tr>${head}</tr></thead>`}<tbody>${rows.join("")}</tbody></table></div>`);
        continue;
      }
    }

    // Blockquote: consecutive `>` lines, rendered recursively.
    if (/^\s{0,3}>/.test(line)) {
      const body = [];
      while (i < n && /^\s{0,3}>/.test(lines[i])) {
        body.push(lines[i].replace(/^\s{0,3}>\s?/, ""));
        i += 1;
      }
      out.push(`<blockquote>${renderBlocks(body)}</blockquote>`);
      continue;
    }

    // List.
    if (/^\s*(?:[-*+]|\d+[.)])\s+/.test(line)) {
      const parsed = parseList(lines, i);
      out.push(parsed.html);
      i = parsed.next;
      continue;
    }

    // Paragraph: everything up to the next blank line or block start.
    const para = [];
    while (i < n && !startsBlock(lines, i)) {
      para.push(lines[i].trim());
      i += 1;
    }
    if (para.length) out.push(`<p>${renderInline(para.join(" "))}</p>`);
    else i += 1; // a line that opened no block and matched nothing: skip it
  }

  return out.join("\n");
}

/** Render a Markdown document to HTML. */
export function renderMarkdown(source) {
  const text = String(source == null ? "" : source).replace(/\r\n?/g, "\n");
  return renderBlocks(text.split("\n"));
}
