// Self-check for the PURE remote-link logic: a LOCAL report viewer link is COMPOSED into a
// shareable ABSOLUTE url on the host the deployment configures, so a report can be opened
// from outside the local network. The tunnel and its authentication are that deployment's
// infrastructure, not this module's, and no host is assumed here.
// Run: node crates/tab-atelier-kiosk/assets/tests/kiosk.remote-link.test.mjs
import assert from "node:assert/strict";

// No DOM in node → the configured base stays empty, which is exactly the unconfigured
// case below. The configured case passes its host explicitly rather than standing up a
// fake document, so nothing here has to know how the <meta> is read.
const { toRemoteLink, reportItemHtml, REMOTE_BASE } = await import("../kiosk.js");

// A neutral example host: the real one belongs to whoever deploys this, not to the repo.
const HOST = "https://kiosk.example.net";

// ============================ unconfigured by default ============================
{
  assert.equal(REMOTE_BASE, "", "no host is baked in; a deployment supplies one");
}

// ============================ toRemoteLink — join host + server-built signed path ============================
{
  const signed = "/decisions/view?path=outbox%2Frapport.md&sig=abc";
  const u = toRemoteLink(signed, HOST);
  assert.equal(u, HOST + signed, "host + server-built signed path");
  assert.equal(toRemoteLink(signed, HOST + "/"), HOST + signed, "trailing slash on host is normalized");
  assert.equal(toRemoteLink(signed, ""), "", "empty host -> empty");
  assert.equal(toRemoteLink(signed, "   "), "", "blank host -> empty");
  assert.equal(toRemoteLink(signed, null), "", "null host -> empty, no throw");
  assert.equal(toRemoteLink("", HOST), "", "empty path -> empty");
  assert.equal(toRemoteLink(null, HOST), "", "null path -> empty, no throw");
}

// ============================ reportItemHtml — uses the API-built URLs ============================
{
  const signed = "/decisions/view?path=outbox%2Frapport-x.md&sig=abc";
  const item = reportItemHtml({ name: "rapport-x.md", path: "outbox/rapport-x.md", url: signed }, true, HOST);
  assert.ok(item.includes(`href="${signed.replaceAll("&", "&amp;")}"`), "local link is the API's signed URL");
  assert.match(item, /data-local-path="outbox\/rapport-x.md"/, "the local-path seam is preserved");
  assert.ok(item.includes(`class="kk-remote-link" href="${HOST}${signed.replaceAll("&", "&amp;")}"`), "remote link is host + server-built path");
  assert.match(item, /rel="noopener noreferrer"/, "no-referrer on the remote link");

  const ro = reportItemHtml({ name: "y.md", path: "outbox/y.md", url: signed }, false, HOST);
  assert.ok(!/kk-remote-link/.test(ro), "no remote link when read-only");
  assert.match(ro, /<a class="kk-file"/, "the local link still renders read-only");

  const unconfigured = reportItemHtml({ name: "z.md", path: "outbox/z.md", url: signed }, true, "");
  assert.match(unconfigured, /<a class="kk-file"/, "the local link renders without a host");
  assert.ok(!/kk-remote-link/.test(unconfigured), "no remote link when no host is configured");
}
