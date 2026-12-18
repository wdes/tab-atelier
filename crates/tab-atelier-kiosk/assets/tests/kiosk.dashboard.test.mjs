// Self-check for the Dashboard view: the tabs that are working right now sit in
// the "En cours" section on top, with the first line of their last prompt
// (`context`) as their task; every tab is one compact row in a multi-column
// grid — led, name, agent kind, cwd, label, actions — so a few dozen fit on a
// screen. The five card fields (spécialité, orchestrateur, objectif,
// conventions, tâche) are gone: nothing writes them.
//
// Run: node assets/kiosk.dashboard.test.mjs
import assert from "node:assert/strict";
import { dashboardHtml, taskOf, shortCwd, assignmentLabel } from "../kiosk.js";

/** A fleet model with one server holding the given tabs. */
const model = (tabs) => ({ servers: [{ id: "local", label: "local", tabs }] });

// ============== "En cours": working tabs on top, with their current task ============
{
  const html = dashboardHtml(
    model([
      {
        id: "busy",
        name: "Neo",
        agent_kind: "claude",
        cwd: "/home/mox2/Dev/kalpin-back",
        led: "working",
        context: "Relis le diff de la PR 67.\nPuis résume.",
      },
      { id: "idle", name: "Argus", agent_kind: "claude", cwd: "/home/mox2/Dev", led: "idle" },
    ]),
  );
  const active = html.slice(html.indexOf("En cours"), html.indexOf("tabs-grid"));
  assert.match(active, /En cours <span[^>]*>1<\/span>/, "the active section counts one tab");
  assert.match(active, /data-tab="busy"/, "the working tab is in the active section");
  assert.match(active, /Relis le diff de la PR 67\./, "with the first line of its context");
  assert.doesNotMatch(active, /data-tab="idle"/, "an idle tab is not in the active section");
  // The row carries led, name, agent kind and cwd.
  assert.match(active, /led-working/, "the working led");
  assert.match(active, /Neo/, "the name");
  assert.match(active, /claude/, "the agent kind");
  assert.match(active, /~\/Dev\/kalpin-back/, "the cwd, home shortened to ~");
}

// ===================== no working tab: no "En cours" section =======================
{
  const html = dashboardHtml(model([{ id: "a", name: "a", led: "idle" }]));
  assert.doesNotMatch(html, /En cours/, "no section when nobody is working");
}

// ===================== every tab is one compact row (led, name, cwd) ===============
{
  const html = dashboardHtml(
    model([
      { id: "a", name: "Alpha", agent_kind: "claude", cwd: "/home/mox2/Dev", led: "error", meta: { assignment: "compta:cloture" } },
      { id: "b", name: "Beta", agent_kind: "codex", cwd: "/home/mox2/Dev/kalpin-front", led: "unreviewed" },
      { id: "c", name: "Gamma", led: "working", context: "x" },
    ]),
  );
  const grid = html.slice(html.indexOf("tabs-grid"));
  for (const id of ["a", "b", "c"]) assert.match(grid, new RegExp(`data-tab="${id}"`), `${id} is in the grid`);
  assert.match(grid, /compta:cloture/, "the old meta.assignment still shows as a tag");
  assert.match(grid, /agent-card tab-row/, "the row is the compact variant");
  // Order: working first, then error, unreviewed, idle.
  const at = (id) => grid.indexOf(`data-tab="${id}"`);
  assert.ok(at("c") < at("a"), "working before error");
  assert.ok(at("a") < at("b"), "error before unreviewed");
  // The five card fields and the "Identifier les agents" broadcast are gone.
  assert.doesNotMatch(html, /card-field/, "no card-field markup");
  assert.doesNotMatch(html, /Identifier les agents/, "no broadcast button");
  assert.doesNotMatch(html, /data-phase=/, "no phase lanes");
}

// ===================== typed assignment wins over the old meta label ===============
{
  assert.equal(assignmentLabel({ assignment: { phase: "build", role: "api" } }), "build/api");
  assert.equal(assignmentLabel({ assignment: { phase: "build", role: "api", over: "kalpin" } }), "kalpin:build/api");
  assert.equal(assignmentLabel({ meta: { assignment: "compta:cloture" } }), "compta:cloture");
  assert.equal(assignmentLabel({}), "");
}

// ===================== the helpers are null-safe and clipped ======================
{
  assert.equal(taskOf({ context: "\n  hello   world\nsecond" }), "hello world");
  assert.equal(taskOf({}), "");
  assert.ok(taskOf({ context: "x".repeat(400) }).length <= 121, "context is clipped");
  assert.equal(shortCwd("/home/mox2/Dev/x"), "~/Dev/x");
  assert.equal(shortCwd("/srv/data"), "/srv/data");
  assert.equal(shortCwd(undefined), "");
}

// ===================== an empty fleet says so, and does not throw ==================
{
  const empty = dashboardHtml({ servers: [] });
  assert.match(empty, /Aucun serveur/, "no server explains itself");
  const noTabs = dashboardHtml(model([]));
  assert.match(noTabs, /Aucun onglet/, "a server with no tab explains itself");
  // An unreachable server is reported, and does not break the board.
  const withError = dashboardHtml({ servers: [{ id: "x", label: "x", error: "unreachable" }] });
  assert.match(withError, /injoignable/, "an unreachable server is named");
  assert.match(withError, /Aucun onglet/, "and the board is still empty, not broken");
}

console.log("ok - kiosk dashboard (actifs + grille compacte)");
