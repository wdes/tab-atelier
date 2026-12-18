// Self-check for the PURE logic of the Rapports "ranger" and "à la une", modelled on the
// catalogue engine. Run: node crates/tab-atelier-kiosk/assets/tests/kiosk.reports-organize.test.mjs
//   reportFacets(report)          -> derived {repo, task, day, mtime} from the flat {name,path,mtime};
//   reportGroups(readModel, mode) -> ordered [{label,count,reports}] for repo/task/date;
//   reportsFeatured(readModel, n) -> the top-N by mtime desc (the distinct "à la une").
import assert from "node:assert/strict";
import { reportFacets, reportGroups, reportsFeatured, reportsHtml, reportsWindow, REPORTS_SORT_MODES, REPORTS_WINDOWS } from "../kiosk.js";

const D = 86400;
const at = (name, mtime) => ({ name, path: `outbox/${name}`, mtime });
// A varied outbox: distinct repos/tasks/dates + two runs of one task, one clearly-oldest report.
const REPORTS = [
  at("app-back-review-01.md", 100 * D + 9), // repo app / task app-back-review
  at("app-front-audit-02.md", 100 * D + 8), // repo app / task app-front-audit
  at("app-back-review-03.md", 100 * D + 7), // repo app / task app-back-review (2nd run)
  at("zeta-deploy-99.md", 100 * D + 6),    // repo zeta / task zeta-deploy
  at("atelier-notes.md", 100 * D + 5),         // repo atelier / task atelier-notes (no trailing digit)
  at("misc-oneoff-77.md", 2 * D),              // repo misc / task misc-oneoff — clearly OLDEST
];
const rm = { reports: REPORTS };

// ---- reportFacets: honest filename derivation (repo=leading token, task=stem minus digit-token) --
{
  const f = reportFacets(at("app-back-review-01.md", 100 * D));
  assert.equal(f.repo, "app", "repo = leading name token");
  assert.equal(f.task, "app-back-review", "task = stem minus a trailing digit-bearing token (-01)");
  assert.equal(f.day, new Date(100 * D * 1000).toISOString().slice(0, 10), "day = mtime's ISO date");
  // a pure-alpha trailing token is KEPT (not mistaken for a version/nonce).
  assert.equal(reportFacets(at("atelier-notes.md", D)).task, "atelier-notes", "alpha trailing token kept");
  // a nonce (digit-bearing, 6+) is stripped.
  assert.equal(reportFacets(at("rapport-ab12cd.md", D)).task, "rapport", "digit-bearing nonce stripped");
  // a real path subdir wins as repo (upgrade path: outbox/<repo>/…).
  assert.equal(reportFacets({ name: "x.md", path: "outbox/app-front/x.md", mtime: 1 }).repo, "app-front", "dir segment wins as repo");
  // null-safe.
  assert.equal(reportFacets(null).repo, "divers", "null -> divers, no throw");
}

// ---- reportGroups repo: biggest cluster first, ties alpha; newest-first within a group ----------
{
  const g = reportGroups(rm, "repo");
  assert.deepEqual(g.map((x) => x.label), ["app", "atelier", "misc", "zeta"], "app(3) first, then singletons alpha");
  assert.deepEqual(g.map((x) => x.count), [3, 1, 1, 1], "app holds its 3 reports");
  assert.deepEqual(g[0].reports.map((r) => r.name),
    ["app-back-review-01.md", "app-front-audit-02.md", "app-back-review-03.md"], "within group = newest mtime first");
}

// ---- reportGroups task: same reports, DIFFERENT partition (proves repo≠task axis) --------------
{
  const g = reportGroups(rm, "task");
  assert.deepEqual(g.map((x) => x.label),
    ["app-back-review", "app-front-audit", "atelier-notes", "misc-oneoff", "zeta-deploy"],
    "app-back-review(2) first, then singletons alpha");
  assert.deepEqual(g.map((x) => x.count), [2, 1, 1, 1, 1]);
  // repo gives 4 groups, task gives 5 -> the two axes genuinely differ.
  assert.notEqual(reportGroups(rm, "repo").length, g.length, "repo (4) and task (5) partition differently");
}

// ---- reportGroups date: one group per ISO day, NEWEST day first --------------------------------
{
  const g = reportGroups(rm, "date");
  const days = g.map((x) => x.label);
  assert.deepEqual(days, days.slice().sort((a, b) => b.localeCompare(a)), "date groups newest-day-first");
  assert.equal(g[g.length - 1].reports[0].name, "misc-oneoff-77.md", "the oldest report is in the last (oldest) day group");
}

// ---- reportsFeatured: the 5 most recent by mtime desc, DISTINCT from the grouping ---------------
{
  const feat = reportsFeatured(rm, 5);
  assert.equal(feat.length, 5, "capped at 5 even with 6 reports");
  assert.equal(feat[0].name, "app-back-review-01.md", "most recent first");
  assert.ok(!feat.some((r) => r.name === "misc-oneoff-77.md"), "the oldest report is NOT à la une");
  // but it IS still present in the ranged list below (à la une doesn't archive it away).
  assert.ok(reportGroups(rm, "repo").some((g) => g.reports.some((r) => r.name === "misc-oneoff-77.md")),
    "the excluded report still shows in the grouped list");
  assert.deepEqual(reportsFeatured(null, 5), [], "null -> [], no throw");
}

// ---- the ranging modes are registered for the selector -----------------------------------------
assert.deepEqual(REPORTS_SORT_MODES.map((m) => m.value), ["date", "repo", "task"], "ranging modes wired for the selector");
assert.ok(REPORTS_SORT_MODES.some((m) => m.label === "tâche"), "task mode is labelled 'tâche'");

// ---- the recent window: 7 days by default, "all" opens it --------------------------
{
  const NOW = (100 * D + 10) * 1000; // just after the newest fixture (mtime is in seconds)
  const recent = reportsWindow(rm, "7", NOW);
  assert.ok(recent.some((r) => r.name === "app-back-review-01.md"), "a fresh report is in the 7-day window");
  assert.ok(!recent.some((r) => r.name === "misc-oneoff-77.md"), "the old report is out of the 7-day window");
  assert.equal(reportsWindow(rm, "all", NOW).length, REPORTS.length, "'all' keeps everything");
  assert.deepEqual(reportsWindow(null, "7", NOW), [], "null -> [], no throw");
  assert.deepEqual(REPORTS_WINDOWS.map((w) => w.value), ["7", "30", "all"], "the selector offers 7 / 30 / all");

  // The rendered panel carries the selector; an empty window explains itself instead of
  // showing the old reports.
  const html = reportsHtml(rm, false, "date", "7");
  assert.match(html, /class="kk-reports-window"/, "the window selector is rendered");
  assert.match(html, /<option value="7" selected>/, "7 days is the default option");
  assert.doesNotMatch(html, /misc-oneoff-77\.md/, "the old report is not in the 7-day list");
  const empty = reportsHtml({ reports: [at("old.md", 1)] }, false, "date", "7");
  assert.match(empty, /Aucun rapport sur cette fenêtre/, "an empty window says so");
  assert.match(empty, /class="kk-reports-window"/, "and still offers to widen the window");
  const open = reportsHtml(rm, false, "date", "all");
  assert.match(open, /misc-oneoff-77\.md/, "'all' brings the old report back");
}

console.log("kiosk.reports-organize.test.mjs: OK");
