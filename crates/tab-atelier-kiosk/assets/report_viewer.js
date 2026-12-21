// SPDX-License-Identifier: MPL-2.0

// The report viewer page (GET /decisions/view?path=…&token=…). It fetches the
// document through the sandboxed /decisions/file route — the same one the raw
// link uses — and renders its Markdown with assets/markdown.js. The token
// rides in the query, exactly as on the rest of the Kiosk pages.
import { escapeHtml, renderMarkdown } from "./markdown.js";

const params = new URLSearchParams(location.search);
const path = params.get("path") || "";
const token = params.get("token") || "";

const body = document.getElementById("md-body");
const titleEl = document.getElementById("md-title");
const rawEl = document.getElementById("md-raw");
const backEl = document.getElementById("md-back");

const name = path.split("/").pop() || path || "document";
const query = `path=${encodeURIComponent(path)}${token ? `&token=${encodeURIComponent(token)}` : ""}`;

if (rawEl) rawEl.href = `/decisions/file?${query}`;
if (backEl) backEl.href = `/kiosk${token ? `?token=${encodeURIComponent(token)}` : ""}`;
if (titleEl) titleEl.textContent = name;
document.title = `${name} · tab-atelier`;

async function load() {
  if (!path) {
    body.innerHTML = `<p class="md-error">Aucun document demandé (paramètre <code>path</code> manquant).</p>`;
    return;
  }
  try {
    const res = await fetch(`/decisions/file?path=${encodeURIComponent(path)}`, {
      headers: { ...(token ? { Authorization: `Bearer ${token}` } : {}) },
    });
    if (!res.ok) {
      body.innerHTML =
        res.status === 401
          ? `<p class="md-error">401 — token manquant ou invalide. Ouvre le lien depuis le Kiosk (il porte le <code>?token=</code>).</p>`
          : `<p class="md-error">${escapeHtml(String(res.status))} — document illisible.</p>`;
      return;
    }
    body.innerHTML = renderMarkdown(await res.text());
  } catch (err) {
    body.innerHTML = `<p class="md-error">erreur réseau : ${escapeHtml(err && err.message)}</p>`;
  }
}

load();
