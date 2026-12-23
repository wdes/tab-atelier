// SPDX-License-Identifier: MPL-2.0

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::{Arc, LazyLock, Mutex};

use serde::Serialize;
use tab_atelier_api::schemars;
use tab_atelier_api::schemars::JsonSchema;

use log::{debug, error, info};

mod agent_only;
mod assets;
mod blackboard_route;
#[cfg(feature = "catbus")]
mod catbus;
mod claims_route;
// The decision journal, appended to from here and read by the Kiosk — the same crate,
// so the two cannot drift on the format or on what a re-post is allowed to change.
mod decisions_route;
mod env;
mod files;
mod fleet_route;
mod input;
mod limits;
mod lock;
mod meta;
mod net;
mod outbox;
mod output;
mod relay;
mod rename;
mod resize;
mod schedule;
mod spec;
mod ssh_agent;
mod status;
mod tab_props;
mod tabs;
mod tokens;
mod usage;
mod view;

const VIEWER_HTML: &str = include_str!("../assets/web-viewer.html");

/// Vendored xterm.js + xterm.css at a pinned version. Embedded into
/// the binary so the share viewer renders in fully offline
/// deployments (firecracker VMs, air-gapped hosts, anywhere CDN
/// fetches to `unpkg.com` would fail). Served at version-pinned
/// `/assets/xterm-X.Y.Z.{js,css}` URLs that bypass token auth.
const VENDOR_XTERM_JS: &str = include_str!("../assets/vendor/xterm-6.0.0/xterm.js");
const VENDOR_XTERM_CSS: &str = include_str!("../assets/vendor/xterm-6.0.0/xterm.css");
/// Vendored Unicode 11 width provider (self-contained port of
/// `@xterm/addon-unicode11` at the xterm 6.0.0 tag). Loaded by the viewer so
/// emoji count as 2 cells like the desktop terminal — without it xterm's
/// default Unicode 6 tables clip every emoji to half a cell (columns desync).
const VENDOR_XTERM_UNICODE11_JS: &str = include_str!("../assets/vendor/xterm-6.0.0/addon-unicode11.js");

/// `xterm.js` ends with a `//# sourceMappingURL=xterm.js.map` pointer,
/// but we don't ship the `.map` (and it isn't on the no-auth asset
/// allowlist). Browsers' devtools source-map loader then fetches that
/// URL and logs a 401 / "request failed" error. Serve the file with
/// the dead pointer trimmed so devtools stays quiet — done at runtime
/// so the vendored copy stays byte-identical to upstream.
static VENDOR_XTERM_JS_SERVED: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    VENDOR_XTERM_JS
        .rfind("//# sourceMappingURL=")
        .map_or_else(|| VENDOR_XTERM_JS.to_string(), |idx| VENDOR_XTERM_JS[..idx].to_string())
});

/// Subset of `FreeMono` (GNU `FreeFont`) carrying just the Misc-
/// Technical, Box-Drawing, Block Elements, Geometric Shapes, Misc
/// Symbols, Dingbats and Misc Symbols and Arrows ranges. ~50 KB
/// WOFF2.
///
/// Linked via `unicode-range` in main.css so the browser only loads
/// it when rendering a glyph that the system mono doesn't have.
/// User-visible fix: the `⏵⏵` play triangle (U+23F5) Claude Code
/// puts in its mode footer renders as a clean mono glyph instead of
/// the blurry symbols-font fallback Android picks for that codepoint.
const VENDOR_TERM_SYMBOLS_WOFF2: &[u8] = include_bytes!("../assets/vendor/term-symbols.woff2");

/// Our own viewer CSS + JS, extracted from web-viewer.html so they
/// can be cached aggressively by the browser. The HTML references
/// them as `/assets/main.{css,js}?version=<BUILD_HASH>`; the query
/// string acts as the cache buster — a new deb publishes new
/// content under a new URL, and the browser fetches it on the very
/// next page load with no user intervention.
const MAIN_CSS: &str = include_str!("../assets/main.css");
const MAIN_JS: &str = include_str!("../assets/main.js");
// Site icons + metadata served at the origin root (`/favicon.ico`, …). The
// `.svg` reuses the app icon; the raster set is rendered from it. `robots.txt`
// mirrors the `X-Robots-Tag: noindex` stance for crawlers that check it first.
const FAVICON_ICO: &[u8] = include_bytes!("../assets/icons/favicon.ico");
const FAVICON_PNG_16: &[u8] = include_bytes!("../assets/icons/favicon-16x16.png");
const FAVICON_PNG_32: &[u8] = include_bytes!("../assets/icons/favicon-32x32.png");
const APPLE_TOUCH_ICON: &[u8] = include_bytes!("../assets/icons/apple-touch-icon.png");
const ICON_PNG_192: &[u8] = include_bytes!("../assets/icons/icon-192.png");
const ICON_PNG_512: &[u8] = include_bytes!("../assets/icons/icon-512.png");
const FAVICON_SVG: &str = include_str!("../assets/tab-atelier.svg");
const SITE_WEBMANIFEST: &str = include_str!("../assets/site.webmanifest");
const ROBOTS_TXT: &str = include_str!("../assets/robots.txt");
/// The generated document's committed snapshot (`version: 0.0.0`).
///
/// It is the input the package build renames to the versioned docs file, and
/// the tests compare it with what [`spec`] renders so the snapshot cannot rot
/// silently. Regenerate with `UPDATE_OPENAPI=1 cargo test openapi_yaml` after
/// changing a route.
#[cfg(test)]
const OPENAPI_YAML: &str = include_str!("../assets/openapi.yaml");

/// The `OpenAPI` spec served at `GET /openapi.yaml`.
///
/// Rendered from the route declarations in [`spec`] at the running build's
/// version, so the served copy and the shipped docs are one document and no
/// installed file has to be found at runtime.
fn openapi_spec() -> String {
    spec::yaml(env!("CARGO_PKG_VERSION"))
}

/// Short git commit hash baked in at build time by `build.rs`.
/// Embedded into the `/view` HTML as `__BUILD_HASH__` and echoed on
/// every `/stream` response as `X-Build-Hash`. The viewer compares
/// the two; a mismatch means the binary serving this poll was built
/// from a different commit than the binary that served the HTML —
/// i.e. someone ran `apt upgrade tab-atelier-headless` since the
/// page loaded. Show a quiet "↻ update available" chip.
///
/// Compile-time string (not boot-time random) so a plain
/// `systemctl restart` of the same binary is a silent no-op.
/// Falls back to `"unknown"` when built outside a git repo (e.g.
/// from a source tarball); the viewer treats that the same as
/// empty and skips the comparison.
pub const BUILD_HASH: &str = env!("BUILD_HASH");

/// Parse the tab segment between `/tabs/` and a suffix into either
/// a numeric index or a UUID. Returns `(idx, key_for_html)` after
/// Is this request one a sidecar peer may make with the remote token?
///
/// The sidecar mirrors tabs and drives them: list, read output, type input,
/// move files through the sandboxed inbox/outbox, and the tab-level commands
/// its protocol exposes (activate / rename / close). Everything else — token
/// rotation, relay config, env, limits, ssh-agent, the log ring — stays
/// master-only, so a peer link can't quietly become full control.
///
/// Typing into a tab is already arbitrary code execution there, so allowing
/// close/rename alongside it is no escalation; reading this instance's secrets
/// or re-pointing its relay would be.
fn sidecar_route(method: &str, path: &str) -> bool {
    if path == "/tabs" {
        return method == "GET" || method == "POST";
    }
    // Gossip: a peer daemon reads our blackboard and offers us its own. Both
    // directions are safe to expose because the log is a grow-only set —
    // merging is a union, so a peer can add entries but can never remove,
    // rewrite or reorder ours. Claims are deliberately NOT here: a lease is
    // host-local mutual exclusion, and honouring a remote host's claim would
    // mean trusting its clock.
    if path == "/blackboard" {
        return method == "GET" || method == "POST";
    }
    // Decisions: a sidecar peer may *read* the journal — that is how one machine
    // shows what another is waiting on — but not append to it.
    //
    // The difference from the blackboard is the merge rule. A blackboard merge is
    // a set union: a peer can add, and nothing of ours is lost or rewritten. An
    // append with an id we already hold can *replace* an open decision and, by
    // design, refuses to touch a ruled one — so a peer that could append would be
    // editing our queue. Reading is enough for the use that exists; a fleet that
    // needs peer-authored decisions should say so, and the rule can change then
    // with the reason written down.
    if path == "/decisions" {
        return method == "GET";
    }
    let Some(rest) = path.strip_prefix("/tabs/") else {
        return false;
    };
    // `/tabs/<idx>` on its own — close.
    if !rest.contains('/') {
        return method == "DELETE";
    }
    // A download is `/tabs/<id>/outbox/<name>`, so check the section before
    // falling back to the trailing segment.
    if rest.contains("/outbox/") || rest.contains("/inbox/") {
        return method == "GET";
    }
    match rest.rsplit('/').next().unwrap_or("") {
        "output" | "stream" | "outbox" | "inbox" => method == "GET",
        "input" | "files" | "activate" | "rename" => method == "POST",
        _ => false,
    }
}

/// resolution against the snapshot: the index is what every internal
/// path uses; the key is the string the share URL carries (numeric
/// or `by-id/UUID`) so the HTML viewer rewrites every subrequest with
/// the same form.
fn parse_tab_key<'a>(path: &'a str, suffix: &str) -> Option<(&'a str, bool)> {
    let inner = path.strip_prefix("/tabs/")?.strip_suffix(suffix)?;
    Some(inner.strip_prefix("by-id/").map_or((inner, false), |uuid| (uuid, true)))
}

fn resolve_tab_idx(state: &TabSnapshot, key_raw: &str, is_uuid: bool) -> Option<usize> {
    if is_uuid {
        state.tabs.iter().position(|t| &*t.id == key_raw)
    } else {
        let idx: usize = key_raw.parse().ok()?;
        state.tabs.get(idx).map(|_| idx)
    }
}

#[derive(Serialize, JsonSchema)]
struct TabInfo {
    index: usize,
    /// Stable per-tab UUID. Exposed so any client polling /tabs can
    /// correlate the row with `_TAB_ID` shells / set-status calls /
    /// auto-resume state.
    id: String,
    name: String,
    cwd: Option<String>,
    active: bool,
    /// Effective lock state — true if either the user toggled the
    /// padlock OR the schedule's current window is closed. Mirrors
    /// `LockState::effective_locked`; CLI listers should source
    /// from this field, not from the raw `locked` bit which only
    /// reflects the manual toggle.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    locked: bool,
    /// "manual" / "schedule" / null. Only populated when locked.
    #[serde(skip_serializing_if = "Option::is_none")]
    lock_reason: Option<&'static str>,
    /// OSM `opening_hours` rule on the tab, if a schedule is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    schedule_rule: Option<String>,
    /// IANA timezone of the schedule rule.
    #[serde(skip_serializing_if = "Option::is_none")]
    schedule_tz: Option<String>,
    /// Last non-empty line of the cached output buffer — used by remote clients
    /// to preview what's happening without fetching the full output.
    #[serde(skip_serializing_if = "String::is_empty")]
    preview: String,
    /// Cumulative time the tab has spent in the "active" state on the
    /// desktop. Lets the mobile remote show the same per-tab counter
    /// without needing its own activity tracker.
    uptime_secs: f64,
    #[cfg(feature = "energy")]
    cpu_percent: f64,
    #[cfg(feature = "energy")]
    #[serde(skip_serializing_if = "Option::is_none")]
    watts: Option<f64>,
    /// Transient agent indicator state ("thinking" / "waiting" /
    /// "error"). Omitted when no agent is attached, so existing
    /// consumers don't see a new field unless they look.
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_state: Option<&'static str>,
    /// Durable agent kind ("catbus" / "claude" / …) when a session
    /// is attached, even if no transient state is current.
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_kind: Option<String>,
    /// Fully-derived per-tab LED, matching the desktop tab-strip dot:
    /// `"dead"` (dim red) / `"error"` / `"working"` (green) / `"unreviewed"`
    /// (blue) / `"idle"` (grey). Computed server-side by
    /// [`crate::compute_tab_led`] so the mobile remote and CLI viewer render
    /// the identical indicator. Omitted when no dot should show.
    #[serde(skip_serializing_if = "Option::is_none")]
    led: Option<&'static str>,
    /// Unix-millis of the last time this tab was used (input / activate /
    /// viewer open). Clients sort the list by this descending to show the
    /// most-recently-used tabs first. Omitted for never-used tabs.
    #[serde(skip_serializing_if = "Option::is_none")]
    last_used_at: Option<u64>,
    /// Durable agent session UUID — set by `set-status --session
    /// <id>` from inside the agent's PTY. The brain uses this to
    /// confirm a Claude (or other agent) is actually mid-task before
    /// auto-injecting `continue`; a tab whose `agent_kind` happens to
    /// be `claude` but with no live session attached is not a brain
    /// target.
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_session_id: Option<String>,
    /// Free-text context the in-tab agent set via `set-context` — the
    /// PR/task it's on. Omitted when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<String>,
    /// What this tab is assigned to do (`set-assignment`): `{over?, phase, role}`.
    ///
    /// Typed rather than derived from `meta` so the dashboard's bands are a group-by on a real
    /// field, and so `"review/pr"` cannot be confused with a label someone happened to call
    /// `assignment`. Omitted when nothing is assigned — the dashboard reads that as `unassigned`.
    #[serde(skip_serializing_if = "Option::is_none")]
    assignment: Option<crate::assignment::Assignment>,
    /// Free-form durable labels the tab set for itself via `set-meta`. We
    /// assign no meaning to the keys — an orchestration layer carries its own
    /// vocabulary here (role, phase, whatever) without us growing a field per
    /// idea. Omitted when empty.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    meta: std::collections::BTreeMap<String, String>,
    /// Short tag drawn on the tab (per-tab override or the folder rule for its
    /// cwd). Omitted when the tab has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    badge: Option<String>,
    /// Number of WS viewers (browser share-link / `remote attach`)
    /// currently watching this tab. Omitted when zero.
    #[serde(skip_serializing_if = "is_zero")]
    viewers: usize,
    /// Whether the tab has no internet (its shell runs inside a
    /// bubblewrap network-isolated sandbox). Omitted when false so
    /// existing consumers don't see a new field unless net is off.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    net_disabled: bool,
    /// Active outbound connections (metering). Omitted when zero.
    #[serde(skip_serializing_if = "is_zero")]
    connections: usize,
    /// Egress bytes a confined (allowlist) tab tried to send. Omitted when 0.
    #[serde(skip_serializing_if = "is_zero_u64")]
    tx_bytes: u64,
    /// Of those, bytes the allowlist dropped. Omitted when 0.
    #[serde(skip_serializing_if = "is_zero_u64")]
    tx_denied_bytes: u64,
    /// Current allowlist (when in allowlist mode). Omitted when empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    net_allow_presets: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    net_allow_domains: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    net_allow_cidrs: Vec<String>,
    /// Per-tab resolver DNS log (domain-allowlist tabs). Omitted when empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    dns: Vec<DnsEntryInfo>,
    /// Resident memory (bytes) of the tab's process subtree. Omitted until
    /// the first `/proc` sample lands (or when the walk fails).
    #[serde(skip_serializing_if = "Option::is_none")]
    resident_memory_bytes: Option<u64>,
    /// Cumulative agent token usage (`{input, output}`). Omitted for
    /// non-agent tabs so existing consumers don't see a new field.
    #[serde(skip_serializing_if = "Option::is_none")]
    tokens: Option<crate::TokenUsage>,
    /// CRC-32 of the tab's current output — the same value `/output` returns
    /// as `X-Output-Crc`. Lets a poller learn in ONE request which tabs moved:
    /// `brain` watches every Claude tab for a frozen screen and otherwise
    /// re-fetches each tab's whole grid every tick just to discover that
    /// nothing changed. Compare with the previous listing; fetch `/output`
    /// only where it differs.
    output_crc: u32,
    /// Byte length behind `output_crc`. Pairs with it for the conditional
    /// `/output?since=&crc=` form, and separates "empty" from "unchanged".
    output_len: u64,
}

/// One DNS-entries-view row for the `/tabs` response.
#[derive(Serialize, JsonSchema)]
struct DnsEntryInfo {
    domain: String,
    allowed: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    ips: Vec<String>,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// Host-wide stats reported alongside the per-tab list. Keeps the
/// mobile remote from having to guess these values (it used to read
/// the *phone's* own battery, which made no sense — the user wants
/// the workstation's stats).
#[derive(Serialize, Default, JsonSchema)]
struct HostInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    battery_percent: Option<u8>,
    /// Total instantaneous power draw across every tab's tracked
    /// processes, in watts. Omitted when RAPL is unavailable.
    #[serde(skip_serializing_if = "Option::is_none")]
    watts: Option<f64>,
}

#[derive(Serialize, JsonSchema)]
struct ApiResponse {
    app: &'static str,
    host: HostInfo,
    tabs: Vec<TabInfo>,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: String,
}

#[derive(Clone)]
pub struct SnapshotTab {
    /// Stable per-tab UUID, mirrored from `TabState.id`. Used to route
    /// `POST /tabs/by-id/{id}/status` to the right tab independent of
    /// its position in the list (renames don't change it).
    /// The small per-tab strings are `Arc<str>` for the same reason the
    /// two big dumps below are: the snapshot is rebuilt per tab on
    /// every refresh, and under attended streaming that's ~10x/s — as
    /// owned `String`s each rebuild re-allocated every tab's id, name,
    /// tokens, cwd, … for content that almost never changes. The
    /// headless tab state holds the same `Arc`s, so a rebuild clone is
    /// a refcount bump. (Consumers that need owned text — the /tabs
    /// JSON, WS meta — pay one copy on their own, rarer, cadence.)
    pub id: std::sync::Arc<str>,
    pub name: std::sync::Arc<str>,
    pub cwd: Option<std::sync::Arc<str>>,
    /// `Arc<str>` (shared with the per-tab `GridSnapshotCache`): the
    /// snapshot is rebuilt per tab on every refresh tick, and these two
    /// dumps are by far its heaviest fields — sharing makes the rebuild
    /// a refcount bump instead of a multi-hundred-KB copy per tab.
    pub output: std::sync::Arc<str>,
    /// Row-by-row dump for the xterm.js viewer — server grid rows
    /// emitted as separate `\n`-terminated lines (NO WRAPLINE join),
    /// so the browser-side terminal at the same cols reproduces the
    /// server's layout cell-for-cell. The mobile remote and CLI
    /// viewer keep using `output` (logical lines, easier to word-wrap
    /// on a phone).
    pub raw_output: std::sync::Arc<str>,
    /// CRC32 of `output` / `raw_output`, stamped when the grid dump was
    /// (re)built (`GridSnapshotCache::new`) so `GET /output` doesn't
    /// re-hash the whole payload on every poll.
    pub output_crc: u32,
    pub raw_output_crc: u32,
    /// Cursor (`row_in_raw_output`, col) — coordinates inside
    /// `raw_output` so the xterm.js viewer can issue a
    /// cursor-position escape after each write and the blinking
    /// cursor lands where the user is actually typing. Distinct
    /// from `cursor` which is in `output` (joined-line) coords.
    pub raw_cursor: Option<(usize, usize)>,
    pub uptime_secs: f64,
    /// Cursor (logical-row, logical-column) within `output` — after
    /// alacritty's WRAPLINE rows have been joined into single lines.
    /// None when the cursor is outside the emitted lines (e.g. in
    /// scrollback beyond the cached window).
    pub cursor: Option<(usize, usize)>,
    /// Current PTY dimensions (cols, rows). Surfaced on /output as
    /// `X-Output-Cols` / `X-Output-Rows` so the xterm.js viewer can
    /// resize its grid to match the server, avoiding wrap mismatch.
    pub cols: u16,
    pub rows: u16,
    /// Per-tab random tokens for tab access (`?token=` on viewer/terminal
    /// routes). Empty until a share link is minted; `ro` is refused on writes.
    pub share_token_rw: std::sync::Arc<str>,
    pub share_token_ro: std::sync::Arc<str>,
    /// Per-tab HMAC secret signing each outbox file link individually; the
    /// secret itself never leaves the server.
    pub link_secret: std::sync::Arc<str>,
    /// Manual lock — user-toggled via right-click / `POST /lock`.
    ///
    /// **Gate authors:** read [`crate::schedule::LockState::effective_locked`]
    /// instead of this raw field. The effective state factors in the
    /// off-hours [`Self::schedule`] auto-lock so a new gate can't
    /// accidentally honour only the manual flag.
    pub locked: bool,
    /// Off-hours auto-lock. Mirrored from `TabState.schedule`. When
    /// the rule's current state is closed,
    /// [`crate::schedule::LockState::effective_locked`] reports
    /// `true` even if [`Self::locked`] is false. Carries the tz so
    /// the viewer can show "locked until Mo 09:00 Europe/Paris" in
    /// headers (`X-Tab-Schedule-Tz`, `X-Tab-Schedule-Next`) without
    /// parsing the rule.
    pub schedule: Option<crate::schedule::TabSchedule>,
    /// Effective background color for this tab's viewer (per-tab
    /// override or global default; never `None`). Shipped to the
    /// viewer via `X-Tab-Bg` on /output + `__TAB_BG__` template
    /// substitution on /view.
    pub bg_color: std::sync::Arc<str>,
    /// Effective badge (per-tab override or folder rule; `None` ⇒ none), the
    /// short tag the desktop draws on the tab. Surfaced on `/tabs` so the
    /// mobile remote and the CLI list render the same identity.
    pub badge: Option<std::sync::Arc<str>>,
    /// Free-text context an in-tab agent set for itself via
    /// `tab-atelier set-context "…"` — e.g. the PR/issue it's working
    /// on. Surfaced on `/tabs` and as a hover tooltip on the GUI tab
    /// name. `None` ⇒ no context set.
    pub context: Option<std::sync::Arc<str>>,
    /// What this tab is assigned to do (`set-assignment`), typed.
    ///
    /// Separate from [`Self::context`] because the two answer different questions: context is the
    /// note that changes every few minutes, an assignment is the band the tab belongs to and it
    /// changes when the work does. Only this one is safe to group a dashboard by.
    pub assignment: Option<crate::assignment::Assignment>,
    /// PID of the tab's shell. The /catbus endpoints walk its
    /// descendant processes to find a catbus-agent (or fallback
    /// `claude` TUI) and resolve the session's transcript file.
    #[cfg_attr(not(feature = "catbus"), allow(dead_code))]
    pub shell_pid: u32,
    /// Transient agent state, mirrored from the in-RAM Tab. Surfaced
    /// in the `/tabs` response (so the CLI viewer can render the LED
    /// without a per-tab probe) and as the `X-Agent-State` header
    /// on `/stream` for the share-link viewer's title badge.
    pub agent_state: Option<crate::AgentStateSnapshot>,
    /// Durable agent session UUID, mirrored from the in-RAM Tab.
    /// Populated by `set-status --session …`; today no API consumer
    /// reads it, but the field is persisted into tabs.json so
    /// auto-resume after a daemon restart can reconstruct the
    /// agent's session.
    #[allow(dead_code)]
    pub agent_session_id: Option<std::sync::Arc<str>>,
    /// Durable agent CLI kind (`catbus` / `claude` / …). Same
    /// "session attached" semantic the desktop LED uses to render a
    /// steady grey dot when there's no transient state.
    pub agent_kind: Option<std::sync::Arc<str>>,
    /// The fully-derived per-tab agent LED, computed once at snapshot-build
    /// time (GUI and headless) by [`crate::compute_tab_led`] so the `/tabs`
    /// `led` field, the CLI viewer and the mobile remote all render the exact
    /// dot the desktop draws — without each consumer re-deriving it (they lack
    /// the raw liveness / last-output / unreviewed signals). `None` ⇒ no dot.
    pub agent_led: Option<crate::TabLed>,
    /// Unix-millis of the last time this tab was used (input / activate /
    /// viewer open). Mirrored from the runtime tab and serialized on `/tabs`
    /// so clients order the list most-recently-used-first server-side.
    pub last_used_at: Option<u64>,
    /// How many WS viewers (browser share-link / `remote attach`) are
    /// currently watching this tab. Surfaced on `/tabs` so `tabs`-list
    /// consumers can see who's being watched; also the GUI's "tab is
    /// being tended" signal that suppresses the dormant LED.
    pub viewers: usize,
    /// Per-tab raw PTY byte ring captured BEFORE alacritty's parser.
    /// `GET /tabs/by-id/{id}/stream[?since=N]` reads from this; the
    /// xterm.js share-link viewer uses it to populate scrollback,
    /// because alacritty's grid history is wiped by `\x1b[3J` and
    /// doesn't grow when TUIs (Claude, htop, less) redraw in-place.
    /// `None` for tabs that pre-date PTY-tap wiring — endpoint
    /// responds 404 in that case.
    pub pty_ring: Option<std::sync::Arc<std::sync::Mutex<crate::pty_ring::PtyRing>>>,
    /// Whether the tab's shell runs with no internet (bubblewrap
    /// network-isolated). Mirrored from the runtime tab so `/tabs` and
    /// the net toggle endpoint can report it. Desktop GUI toggles it via
    /// the right-click menu; headless via `net-off`/`net-on`.
    pub net_disabled: bool,
    /// Active outbound connection count (metering), refreshed on a timer
    /// from `/proc` (see `net_meter`). 0 when not yet sampled / none.
    pub connections: usize,
    /// Egress bytes (allowlist tabs only, from nftables counters): total the
    /// tab tried to send, and bytes the allowlist dropped. 0 otherwise.
    pub tx_bytes: u64,
    pub tx_denied_bytes: u64,
    /// The tab's current allowlist config, mirrored from the runtime tab so
    /// `/tabs` reports it and the `net-allow --add/--remove` CLI can merge
    /// against it. Empty ⇒ not in allowlist mode.
    pub net_allow: crate::net_policy::AllowConfig,
    /// DNS-entries view for a domain-allowlist tab: `(domain, allowed, ips)`
    /// from the per-tab resolver — including DENIED queries (what the tab
    /// tried to reach and couldn't). Empty when no resolver.
    pub dns_entries: Vec<(String, bool, Vec<String>)>,
    /// Resident set size (bytes) of the tab's shell-process subtree,
    /// sampled from `/proc` at the 2 s snapshot cadence (`agent_probe::sample_tree`).
    /// `None` until the first sample, or when the subtree walk fails.
    /// Surfaced on `/tabs` + `/tabs/usage` as `resident_memory_bytes`.
    pub resident_memory_bytes: Option<u64>,
    /// Cumulative agent token usage, mirrored from the runtime tab's
    /// catbus-agent `tokens.json` sidecar. `None` for non-agent tabs (or
    /// builds without `catbus`). Surfaced as `tokens: {input, output}`.
    pub tokens: Option<crate::TokenUsage>,
    /// Per-tab env overrides (`env set --tab <id>`), mirrored from the runtime
    /// tab so `GET /tabs/<id>/env` (the CLI `env list --tab`) can report them
    /// without reading tabs.json off disk. Empty ⇒ no per-tab overrides.
    pub tab_env: std::collections::BTreeMap<String, String>,
    /// Free-form durable labels (`set-meta`), mirrored from the runtime tab so
    /// `/tabs` can serve them. Empty ⇒ none set.
    pub meta: std::collections::BTreeMap<String, String>,
}

impl crate::schedule::LockState for SnapshotTab {
    fn manual_locked(&self) -> bool {
        self.locked
    }
    fn schedule(&self) -> Option<&crate::schedule::TabSchedule> {
        self.schedule.as_ref()
    }
}

/// The `label` that means "forget this tab's agent attachment", not
/// "display this text": Claude Code's `SessionEnd` hook sends it so the
/// grey *session attached* dot doesn't outlive the session. Kept as a
/// wire value (rather than a fourth `state`) so that hooks written
/// against older builds keep working, and used only by callers that
/// mean it — a bare `state: "idle"` just parks the indicator.
pub const WIPE_LABEL: &str = "__clear__";

/// A status update queued by `POST /tabs/by-id/{id}/status` — drained
/// by the main loop, which writes both the transient `agent_state`
/// snapshot and the durable `agent_session_id` / `agent_kind` /
/// `agent_plan_mode` fields onto the matching tab.
#[derive(Clone, Debug)]
pub struct PendingStatusUpdate {
    pub tab_id: String,
    /// `None` = take the indicator down (the wire's `"idle"`). The
    /// metadata fields below are applied either way, so an update that
    /// names its session can park the indicator *and* stay resumable.
    pub state: Option<crate::AgentState>,
    pub label: Option<String>,
    pub session_id: Option<String>,
    pub agent_kind: Option<String>,
    pub plan_mode: Option<bool>,
    /// `--daemon`: this tab is a session-less daemon to relaunch on restart.
    pub daemon: Option<bool>,
    /// Drop the durable attachment as well (see [`WIPE_LABEL`]). The
    /// metadata fields above are ignored when this is set.
    pub wipe_attachment: bool,
}

/// A queued relay-config change (the CLI `relay via <ep>` / `relay egress`).
/// `endpoint: Some("box")` sets `relay_endpoint_id` (resolved against
/// `remote_endpoints`); `Some("")` clears it. `egress: Some(bool)` sets the
/// egress role. Applied + persisted + re-installed live by the drain.
#[derive(Clone, Debug, Default)]
pub struct RelayConfigChange {
    pub endpoint: Option<String>,
    pub egress: Option<bool>,
}

/// A queued env-var change (the CLI `env set/unset`). `tab: None` targets the
/// global map; `Some(uuid)` a single tab. `set` upserts, `unset` removes. Takes
/// effect on the tab's next (re)spawn.
#[derive(Clone, Debug)]
pub struct EnvChange {
    pub tab: Option<String>,
    pub set: std::collections::BTreeMap<String, String>,
    pub unset: Vec<String>,
}

/// One `POST /tabs/by-id/{id}/meta` change, drained by the main loop onto the
/// tab's [`crate::TabState::meta`]. `value: None` removes the key.
#[derive(Clone, Debug)]
pub struct MetaChange {
    pub tab_id: String,
    pub key: String,
    pub value: Option<String>,
}

/// One queued `POST /tabs` creation, in FIFO order.
///
/// One entry per creation, ALWAYS — the cwd and the labels belong to *this*
/// request and travel on it, rather than being paired by position with a
/// separate counter. A counter plus a queue of hints can drift (an entry-less
/// creation shifting every later hint onto the wrong tab); a single queue
/// cannot.
pub struct PendingNewTab {
    /// `Some(p)` when the body asked for that directory — the drains still
    /// `is_dir()`-filter it and fall back to the active tab's cwd. `None` means
    /// "inherit, as before".
    pub cwd: Option<std::path::PathBuf>,
    /// Labels from the body, already normalised by [`crate::sanitize_meta`] and
    /// checked against [`crate::META_MAX_KEYS`]. Seeded onto the tab AT CREATION,
    /// never routed through `pending_meta_changes` — which applies by uuid, and
    /// the uuid does not exist until the drain mints it.
    pub meta: std::collections::BTreeMap<String, String>,
    /// The channel the creating request is parked on. Every `POST /tabs`
    /// waits for its own reply; dropping the receiver is how an abandoned
    /// client is handled — the send then fails, which the drain ignores (the
    /// tab exists either way).
    pub reply: NewTabReply,
}

/// The owner's answer to a `POST /tabs`: the uuid it minted, and the
/// directory the tab was actually rooted at (which can differ from the
/// request's `cwd` — a hint that is not a directory is dropped, and the tab
/// inherits).
#[derive(Debug)]
pub struct NewTabCreated {
    pub id: String,
    pub cwd: Option<std::path::PathBuf>,
}

/// The channel a `POST /tabs` parks on. `Err` carries a human-readable reason
/// for a 500 (a failed PTY spawn).
pub type NewTabReply = std::sync::mpsc::Sender<Result<NewTabCreated, String>>;

pub struct TabSnapshot {
    pub tabs: Vec<SnapshotTab>,
    /// The live master API token the auth gate validates against.
    /// Sourced here (not a per-connection clone) so `POST
    /// /master-token/reset` can hot-swap it without a daemon restart —
    /// old links carrying the previous token 401 immediately, the new
    /// token is persisted to `api.token`, and `tab-atelier token`
    /// re-reads the file. Initialised at server start.
    pub master_token: String,
    pub active: usize,
    #[cfg(feature = "energy")]
    pub power: Vec<crate::power::TabPower>,
    /// Battery percentage of the workstation, sampled by the desktop's
    /// power monitor. None when no discharging battery is present (e.g.
    /// plugged-in desktop tower).
    #[cfg(feature = "energy")]
    pub battery_percent: Option<u8>,
    pub pending_closes: Vec<usize>,
    pub pending_activate: Option<usize>,
    pub pending_input: Vec<(usize, Vec<u8>)>,
    /// (`tab_id`, locked) flips queued by the new
    /// `POST /tabs/by-id/{id}/lock` endpoint — drained by the main
    /// loop on the next tick so the runtime Tab / `HeadlessTab` gets
    /// the new lock state too (snapshot mutation alone would be lost
    /// on the next persist tick).
    pub pending_lock_changes: Vec<(String, bool)>,
    /// (`tab_id`, `net_disabled`) flips queued by
    /// `POST /tabs/by-id/{id}/net` — drained by the main loop, which sets
    /// the flag on the runtime tab / `HeadlessTab` and respawns the PTY so
    /// the bubblewrap netns jail takes effect. Same drain shape as
    /// `pending_lock_changes`.
    pub pending_net_changes: Vec<(String, bool)>,
    /// (`tab_id`, allow-config) queued by `POST /tabs/by-id/{id}/net-allow`.
    /// Drained by the headless main loop, which puts the tab into allowlist
    /// mode (install per-tab nftables + DNS pre-resolver) and respawns. An
    /// empty config clears allowlist mode (tab returns to unrestricted). A
    /// non-empty config also clears `net_disabled` (mutually exclusive).
    /// Headless-only: the GUI can't enforce nftables, so its net-allow route
    /// returns 501 and never pushes here — hence unread in the `gui` build.
    #[cfg_attr(feature = "gui", allow(dead_code))]
    pub pending_net_allow_changes: Vec<(String, crate::net_policy::AllowConfig)>,
    /// (`tab_id`, ssh-agent-config-or-None) queued by
    /// `POST /tabs/by-id/{id}/ssh-agent`. Drained by the headless main loop,
    /// which sets the config on the `HeadlessTab` and respawns the PTY so the
    /// new `SSH_AUTH_SOCK` (or its absence) takes effect; `None` reaps the
    /// agent. Headless-only — the GUI spawn path isn't wired, so its route
    /// returns 501 and never pushes here (unread in the `gui` build).
    #[cfg_attr(feature = "gui", allow(dead_code))]
    pub pending_ssh_agent_changes: Vec<(String, Option<crate::SshAgentConfig>)>,
    /// (`tab_id`, color-or-None) queued by `POST /tabs/by-id/{id}/bg-color`.
    /// `None` clears the per-tab override → tab falls back to the
    /// global default. Same drain shape as `pending_lock_changes`.
    pub pending_bg_color_changes: Vec<(String, Option<String>)>,
    /// (`tab_id`, context-or-None) queued by `POST /tabs/by-id/{id}/context`.
    /// `None` clears the tab's context. Same drain shape as
    /// `pending_bg_color_changes`.
    pub pending_context_changes: Vec<(String, Option<String>)>,
    /// (`tab_id`, assignment-or-None) queued by `POST /tabs/by-id/{id}/assignment`.
    ///
    /// A typed queue rather than a `meta` entry: `meta` is capped by `META_MAX_KEYS` and every key
    /// passes `sanitize_meta`, so an assignment stored there would compete with an agent's own
    /// labels for room and be flattened to a plain string — losing exactly the structure the
    /// dashboard groups by. `None` clears it.
    pub pending_assignment_changes: Vec<(String, Option<crate::assignment::Assignment>)>,
    /// `(tab_id, new_secret)` pairs queued by `POST /tabs/rotate-tokens`.
    /// The owner loop clears the tab's share tokens and replaces its per-file
    /// HMAC secret, revoking every outstanding viewer and outbox link for that
    /// tab (they 401); fresh tokens are minted on the next share request.
    /// Drained like `pending_bg_color_changes`.
    pub pending_token_rotations: Vec<(String, String)>,
    /// (`tab_id`, rw token, ro token) queued by `POST /tabs/by-id/{id}/share`
    /// when it mints fresh per-tab tokens; the owner loop persists them into
    /// the runtime tab and its tabs.json.
    pub pending_share_mints: Vec<(String, String, String)>,
    /// (`tab_id`, schedule-or-None) queued by
    /// `POST /tabs/by-id/{id}/schedule`. `None` clears the schedule
    /// (tab returns to 24/7 unless still manually locked). Same drain
    /// shape as `pending_bg_color_changes`.
    pub pending_schedule_changes: Vec<(String, Option<crate::schedule::TabSchedule>)>,
    /// Creations queued by `POST /tabs`, drained by the GUI render pass
    /// (`app.rs`) and the headless tick (`headless.rs`). The queue length IS the
    /// pending count — there is no separate counter to keep in step — and each
    /// entry carries everything its own creation needs: the cwd hint, the meta
    /// labels, and (for `"sync": true`) the reply channel the handler is parked on.
    pub pending_new_tabs: std::collections::VecDeque<PendingNewTab>,
    /// Per-tab resource-limit changes queued by `POST /tabs/<id>/limits`,
    /// drained by the owner (GUI render loop / headless tick): `(tab uuid,
    /// override, clear)`. `clear == true` lifts every axis; otherwise the
    /// override's `Some` axes merge into the tab's current limits. The owner
    /// persists the new limits to `tabs.json` and re-applies them to the live
    /// cgroup — same handling in both binaries.
    pub pending_limit_changes: Vec<(String, crate::TabResourceLimits, bool)>,
    /// Global default resource-limit change queued by `POST /limits/default`
    /// (the CLI `limit --all`): `(override, clear)`. The owner updates its live
    /// `default_tab_limits`, persists it to `preferences.json`, and re-applies
    /// the cgroup to every tab — so tabs without their own override AND all
    /// future tabs pick it up immediately, no restart. `None` = nothing queued.
    pub pending_default_limits: Option<(crate::TabResourceLimits, bool)>,
    /// Per-tab fixed-grid-size changes queued by `POST /tabs/<id>/resize` (the
    /// CLI `resize`): `(tab uuid, Some((cols, rows)))` pins the tab to that size,
    /// `(uuid, None)` un-pins it (back to window-driven). Drained by the owner,
    /// which resizes the PTY + grid and persists the pin — so a web viewer of a
    /// tab on a large desktop window can be capped to a phone-friendly size.
    pub pending_resizes: Vec<(String, Option<(u16, u16)>)>,
    /// Forced agent-only mode switch queued by `POST /agent-only` (the CLI
    /// `agent-only claude|catbus|off`). `Some(change)` sets the mode live;
    /// the owner mirrors it onto
    /// [`crate::set_agent_only`] + its struct field and persists.
    pub pending_agent_only: Option<crate::AgentOnlyChange>,
    /// Relay-mode toggle queued by `POST /relay-mode` (the CLI `relay on|off`).
    /// The owner mirrors it onto [`crate::RELAY_MODE`] + its struct field.
    pub pending_relay_mode: Option<bool>,
    /// Env-var changes queued by `POST /env` (global, `tab: None`) or
    /// `POST /tabs/by-id/<id>/env` (per-tab). Drained by the owner, which merges
    /// them into the global/per-tab map, persists, and respawns if asked.
    pub pending_env_changes: Vec<EnvChange>,
    /// Meta-label changes queued by `POST /tabs/by-id/<id>/meta`, drained onto
    /// the tab's durable `meta` map by the owner.
    pub pending_meta_changes: Vec<MetaChange>,
    /// (tab id, badge) queued by `POST /tabs/by-id/<id>/badge`; `None` clears
    /// the per-tab override so the tab falls back to its folder rule.
    pub pending_badge_changes: Vec<(String, Option<String>)>,
    /// Relay endpoint/egress change queued by `POST /relay-config`.
    pub pending_relay_config: Option<RelayConfigChange>,
    /// (tab index, new name) pairs queued by `POST /tabs/by-id/{id}/rename`.
    pub pending_renames: Vec<(usize, String)>,
    /// Queued agent-status updates from `POST /tabs/by-id/{id}/status`.
    /// Drained by the main loop, which writes both the transient
    /// LED state and the durable session/kind/plan fields onto the
    /// matching tab.
    pub pending_status_updates: Vec<PendingStatusUpdate>,
    /// Cached serialized `/tabs` JSON body. Built lazily on the first GET
    /// after invalidation; cleared by `persist()` whenever the snapshot
    /// changes. Avoids rebuilding the whole response (`strip_ansi` per tab,
    /// pretty-printed JSON) on every mobile-remote poll. `Bytes` so a cache
    /// hit hands the body out with a refcount bump — the full-body `String`
    /// copy used to happen while holding this snapshot's mutex — and so the
    /// reply carries it out without a second copy.
    pub cached_response: Option<bytes::Bytes>,
    /// Lock-free "someone is talking to the daemon" signal. Bumped (via
    /// [`Self::touch`]) by every handled HTTP request and every WS `in`
    /// frame. The GUI's input-drain tick and the headless main loop read
    /// it WITHOUT taking this snapshot's mutex, so their idle polls cost
    /// one atomic load — and both back off their wake-up rate when it
    /// hasn't moved for a while and no WS viewer is attached, instead of
    /// spinning at 60 Hz forever on a machine where the terminal is
    /// hidden and nobody remote is connected.
    pub activity: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Companion to `activity` for the headless main loop: `touch()`
    /// nudges this condvar so the drain loop wakes the moment input
    /// arrives instead of discovering it on its next timed tick — which
    /// is what lets that loop idle slowly even while viewers are
    /// connected. The mutex carries no data; the wake predicate is the
    /// `activity` counter.
    pub activity_waker: std::sync::Arc<(std::sync::Mutex<()>, std::sync::Condvar)>,
    /// Monotonic generation of tab-visible state: bumped by every
    /// snapshot rewrite and every direct tab mutation (the same places
    /// that drop `cached_response`). WS meta ticks compare it lock-free
    /// and skip rebuilding a meta frame nothing could have changed.
    pub generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl TabSnapshot {
    /// Record API/WS activity (see the `activity` field). Relaxed is
    /// enough: consumers only compare against the last value they saw.
    pub fn touch(&self) {
        self.activity.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Wake the headless drain loop. Take-and-drop the pairing mutex
        // first so a loop that just re-checked the counter and is about
        // to park cannot miss this notification.
        drop(self.activity_waker.0.lock());
        self.activity_waker.1.notify_all();
    }

    /// Drop the cached `/tabs` body and bump the meta generation. Call
    /// after ANY mutation of `tabs` or per-tab fields so both cached
    /// consumers (the /tabs body, per-connection WS meta) notice.
    pub fn invalidate_tabs(&mut self) {
        self.cached_response = None;
        self.generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

pub fn generate_token() -> String {
    use std::fmt::Write;
    let mut buf = [0u8; 16];
    crate::platform::random_bytes(&mut buf);
    let mut s = String::with_capacity(buf.len() * 2);
    for b in buf {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Write `bytes` to `path` as an owner-only (0600) file so secrets
/// (TLS private key, tokens) never sit on disk world-readable.
///
/// On unix the create goes through `O_EXCL` + mode 0600, after first
/// unlinking any pre-existing file — that both guarantees the fresh
/// file's perms and drops a pre-planted symlink/file at the path
/// (anti-symlink-overwrite). On non-unix it degrades to a plain write.
fn write_private_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::remove_file(path);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)
    }
}

/// Write `bytes` to `path`, creating a fresh file and refusing to
/// follow a symlink at the final component. Any pre-existing entry
/// (including a planted symlink) is unlinked first so the `create_new`
/// (`O_EXCL`) open lands on a brand-new inode — `O_CREAT | O_EXCL`
/// fails rather than following a symlink, closing the
/// write-through-symlink hole on the file-upload path.
fn write_new_file_no_symlink(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    f.write_all(bytes)
}

/// Load the API token from disk, generating + persisting a fresh one
/// when none exists yet. Stored next to the TLS cert under
/// `{state_base}/tab-atelier/api.token` with mode 600. Persisting the
/// token means already-paired mobile clients keep working across
/// desktop restarts instead of falling out to 401 every time.
/// Record the loopback URL this instance actually bound, next to its
/// `api.token`, so CLI verbs can find a daemon that isn't on the default port.
///
/// Discovery used to assume `127.0.0.1:7890`. Move `api_addr` and every verb
/// then sends a valid token to whatever else is on 7890 — answered by a 401
/// that looks like a credential problem and isn't. The bound port is the
/// daemon's to publish, and it's the *real* one (post-fallback), which is why
/// this is written from the listener rather than from the configured spec.
pub fn record_bound_url(port: u16) {
    let dir = crate::platform::state_base_dir().join(crate::APP_DIR);
    if std::fs::create_dir_all(&dir).is_ok() {
        // Best-effort, like the token write: a read-only home must not stop
        // the server from serving.
        let _ = std::fs::write(dir.join("api.url"), format!("http://127.0.0.1:{port}"));
    }
}

pub fn load_or_generate_token() -> String {
    let dir = crate::platform::state_base_dir().join(crate::APP_DIR);
    let path = dir.join("api.token");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let trimmed = existing.trim();
        // 32 hex chars = 16-byte token. Reject anything shorter or
        // containing non-hex; a truncated file means we'd rather
        // regenerate than serve with a half-token attackers could
        // brute-force.
        if trimmed.len() == 32 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
            return trimmed.to_string();
        }
    }
    let token = generate_token();
    if std::fs::create_dir_all(&dir).is_ok() {
        // Through `write_private_file`, not `write` + `set_permissions`.
        //
        // The old form created the file with the process umask (0644 on a default
        // box) and chmod'd it afterwards, so the master token was briefly
        // world-readable on every regeneration — and *permanently* so when the
        // chmod failed, because that result was discarded along with the write's.
        //
        // `write_private_file` opens with `O_EXCL` and `mode(0o600)`, so there is no
        // window and nothing to ignore. A read-only home still must not stop the
        // server from starting, so the failure is logged rather than returned: the
        // in-memory token works either way, and a warning that names the path is
        // what lets an operator fix it.
        if let Err(e) = write_private_file(&path, token.as_bytes()) {
            log::warn!(
                "api: could not persist the master token to {}: {e} — it is live for this run only",
                path.display()
            );
        }
    }
    token
}

pub fn local_ip() -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("8.8.8.8:80")?;
            s.local_addr()
        })
        .map_or_else(|_| "127.0.0.1".into(), |a| a.ip().to_string())
}

/// Enumerate every non-loopback IPv4 address bound to a local
/// interface. Used by the QR modal so the user can see all the
/// possible LAN IPs the phone might reach the desktop on — handy on
/// machines with VPN, Docker bridges, or multi-homed Wi-Fi/Ethernet
/// where `local_ip()` only returns the default-route source.
///
/// Implementation note: shelling out to `ip -4 -o addr show scope
/// global` keeps us inside Rust's safe code — `getifaddrs` would
/// require an `unsafe` FFI block and the crate denies that globally.
#[cfg(feature = "gui")]
pub fn local_ips_all() -> Vec<String> {
    let output = std::process::Command::new("ip")
        .args(["-4", "-o", "addr", "show", "scope", "global"])
        .output();
    let Ok(out) = output else { return vec![local_ip()] };
    if !out.status.success() {
        return vec![local_ip()];
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut ips: Vec<String> = text
        .lines()
        .filter_map(|line| {
            // `ip` output format: `<idx>: <iface> inet <addr>/<mask> ...`
            let inet_pos = line.find(" inet ")?;
            let rest = &line[inet_pos + 6..];
            let addr = rest.split('/').next()?.trim();
            if addr.is_empty() || addr == "127.0.0.1" {
                None
            } else {
                Some(addr.to_string())
            }
        })
        .collect();
    if ips.is_empty() {
        ips.push(local_ip());
    }
    ips
}

/// Hex-encoded CRC32 of `bytes`, used as our `ETag` value. Cheap to
/// compute and matches the per-tab persist hash so cached responses
/// align with cache-skip logic.
fn etag_for(bytes: &[u8]) -> String {
    format!("{:08x}", crate::crc32(bytes))
}

/// Gzip `bytes` if the client supports it and the body is big enough
/// for compression to be worthwhile (under ~4 KB the headers + CPU
/// don't pay back). Returns `None` for "send the body uncompressed".
/// Percent-decode a query value. Tolerant — unknown escapes pass
/// through verbatim. Used by `?name=…` / `?path=…` on the file
/// transport routes; the basename sanitiser handles the actual
/// safety check separately.
fn url_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Ok(hi), Ok(lo)) = (
                u8::from_str_radix(&raw[i + 1..i + 2], 16),
                u8::from_str_radix(&raw[i + 2..i + 3], 16),
            )
        {
            out.push(hi * 16 + lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Strip any path separators / parent-dir refs from a candidate
/// filename. Returns `None` for inputs that collapse to empty or
/// contain nothing safe to use.
fn sanitize_basename(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }
    let last = std::path::Path::new(trimmed).file_name()?.to_str()?;
    if last.is_empty() || last == "." || last == ".." {
        return None;
    }
    Some(last.to_string())
}

/// File-transport sandbox: every path served by the file routes
/// MUST be inside one of these subdirectories of the tab's cwd.
///
/// Anything else (the user's source tree, `~/.ssh/`, `/etc/passwd`,
/// …) is off-limits — the file routes are explicitly the "drop a
/// payload, pick up a result" surface, not a general file server.
/// If a future feature needs broader access, add a separate route
/// with its own consent model.
const FILE_SANDBOX_DIRS: &[&str] = &["inbox", "outbox"];

/// Hard cap on `POST /files` body size. Mostly a foot-gun guard —
/// the viewer's drag-drop is meant for documents and config files,
/// not multi-GB tarballs.
const UPLOAD_MAX_BYTES_MIB: usize = 100;
const UPLOAD_MAX_BYTES: usize = UPLOAD_MAX_BYTES_MIB * 1024 * 1024;

/// Body cap for every non-upload route. Status updates, keystrokes,
/// prompts, lock/schedule/bg-color POSTs all carry tiny JSON bodies, so
/// 4 MiB is generous headroom. Keeping the cap low here stops a client
/// from forcing a 100 MiB `vec![0u8; content_length]` pre-allocation on
/// a route that the per-token upload-slot limiter doesn't cover.
const NON_UPLOAD_MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// How long a client may take to send its complete request headers
/// before hyper drops the connection. Slow-loris mitigation; generous
/// enough for any legitimate client (including the WS upgrade) on a
/// slow LAN/VPN link.
const HEADER_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Max concurrent in-flight uploads per share token. A coordinated
/// attacker holding an RW share token could otherwise queue dozens
/// of 100 MiB uploads in parallel and amplify memory pressure /
/// disk churn well past what one user should be able to do.
/// Tracked process-wide via [`UPLOAD_INFLIGHT`]; counter is
/// incremented on POST entry and decremented when the route arm
/// returns (success or error).
const UPLOAD_MAX_INFLIGHT_PER_TOKEN: usize = 3;

/// Token → in-flight upload count. Bare `Mutex<HashMap>` is fine —
/// the critical section is two integer ops per request, dwarfed by
/// the actual file I/O the upload does.
static UPLOAD_INFLIGHT: LazyLock<Mutex<std::collections::HashMap<String, usize>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// RAII guard. Increments on `try_acquire`, decrements in `Drop`.
/// The decrement happens automatically even on panics / early
/// returns, so we can't leak slots.
struct UploadSlot {
    token: String,
}

impl UploadSlot {
    /// Returns `Ok(slot)` when there was room under the per-token
    /// cap; `Err(in_flight)` otherwise (caller turns it into 429).
    fn try_acquire(token: &str) -> Result<Self, usize> {
        let mut map = UPLOAD_INFLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = map.entry(token.to_string()).or_insert(0);
        if *entry >= UPLOAD_MAX_INFLIGHT_PER_TOKEN {
            let n = *entry;
            drop(map);
            return Err(n);
        }
        *entry += 1;
        let slot = Self {
            token: token.to_string(),
        };
        drop(map);
        Ok(slot)
    }
}

impl Drop for UploadSlot {
    fn drop(&mut self) {
        if let Ok(mut map) = UPLOAD_INFLIGHT.lock()
            && let Some(n) = map.get_mut(&self.token)
        {
            *n = n.saturating_sub(1);
            if *n == 0 {
                map.remove(&self.token);
            }
        }
    }
}

/// Resolve a relative path against `cwd` and confirm it lands inside
/// one of `FILE_SANDBOX_DIRS`. Performs syntactic rejection (`..`,
/// absolute paths, NUL bytes) BEFORE touching the filesystem, then a
/// canonicalised-prefix check as belt-and-suspenders against
/// symlinks that point out of the sandbox.
///
/// Returns the absolute resolved path on success; the error string
/// is suitable for surfacing in an `error_json` 4xx body.
fn resolve_sandbox_path(cwd: &str, raw: &str) -> Result<std::path::PathBuf, (u16, String)> {
    use std::path::{Component, Path, PathBuf};

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err((400, "empty path".into()));
    }
    if trimmed.contains('\0') {
        return Err((400, "path contains NUL".into()));
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        return Err((400, "absolute paths rejected".into()));
    }
    // Reject `..` / drive-prefix / `\\?\` components syntactically.
    let mut components = p.components();
    let first = match components.next() {
        Some(Component::Normal(c)) => c.to_str().unwrap_or(""),
        Some(_) | None => return Err((400, "path must start with inbox/ or outbox/".into())),
    };
    if !FILE_SANDBOX_DIRS.contains(&first) {
        return Err((
            400,
            format!(
                "path must start with {} — got {trimmed:?}",
                FILE_SANDBOX_DIRS
                    .iter()
                    .map(|d| format!("{d}/"))
                    .collect::<Vec<_>>()
                    .join(" or ")
            ),
        ));
    }
    for c in components {
        if !matches!(c, Component::Normal(_)) {
            return Err((400, format!("path contains {c:?}; only normal components allowed")));
        }
    }

    // Belt + suspenders: canonicalise and confirm prefix. If the cwd
    // or the candidate doesn't exist on disk yet, canonicalise the
    // parent we know exists and accept the relative remainder.
    let candidate = PathBuf::from(cwd).join(p);
    // Generic messages — never echo the server's absolute paths or OS
    // error strings to a remote share-link holder (they'd disclose the
    // directory layout / usernames).
    let cwd_canonical = Path::new(cwd)
        .canonicalize()
        .map_err(|_| (404, "cwd unreadable".into()))?;
    match candidate.canonicalize() {
        Ok(canonical) => {
            if !canonical.starts_with(&cwd_canonical) {
                return Err((403, "symlink escapes the tab's cwd".into()));
            }
            // Re-verify the sandbox segment survives the symlink resolution.
            let rel = canonical
                .strip_prefix(&cwd_canonical)
                .map_err(|_| (403, "path strip failed".into()))?;
            let resolved_first = rel
                .components()
                .next()
                .and_then(|c| match c {
                    Component::Normal(n) => n.to_str(),
                    _ => None,
                })
                .unwrap_or_default();
            if !FILE_SANDBOX_DIRS.contains(&resolved_first) {
                return Err((403, "symlink escapes the sandbox dirs".into()));
            }
            Ok(canonical)
        }
        Err(_) => Err((404, "file not found".into())),
    }
}

/// Max directory depth walked when listing `inbox/` or `outbox/`. Bounds
/// the walk (and the response) against a pathologically deep tree; files
/// below it aren't listed but remain downloadable by explicit `?path=`.
const FILE_LIST_MAX_DEPTH: usize = 8;
/// Hard cap on the number of files an `inbox/`/`outbox/` listing returns,
/// so a directory with tens of thousands of entries can't blow up the
/// JSON body or the viewer's tree.
const FILE_LIST_MAX_ENTRIES: usize = 2000;

/// Recursively collect regular files under `dir`, appending one JSON
/// object per file. Each carries `path` (relative to the listing root,
/// POSIX `/`-separated — the viewer builds its folder tree from this, and
/// the download route accepts `<dir>/<path>`), `name` (the basename, used
/// for display and the browser `download` attr), `size`, and `mtime`.
/// The depth + entry caps above bound the walk and the response.
///
/// Symlinks are neither listed nor descended into: a symlinked directory
/// could form a cycle or point outside the sandbox, and a symlinked file
/// would 403 on download anyway ([`resolve_sandbox_path`] canonicalises
/// and rejects escapes), so surfacing it would only leak the target's
/// size/mtime. Each path component must pass [`sanitize_basename`] or the
/// entry (and, for a directory, its whole subtree) is skipped — the same
/// filter the flat listing used.
fn collect_files_tree(dir: &std::path::Path, rel_prefix: &str, depth: usize, out: &mut Vec<outbox::FileEntry>) {
    if depth > FILE_LIST_MAX_DEPTH || out.len() >= FILE_LIST_MAX_ENTRIES {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        if out.len() >= FILE_LIST_MAX_ENTRIES {
            break;
        }
        let Some(name) = entry.file_name().to_str().and_then(sanitize_basename) else {
            continue;
        };
        // `file_type()` does NOT follow symlinks, so a symlink is neither
        // `is_dir()` nor `is_file()` here → it falls through, unlisted.
        let Ok(ft) = entry.file_type() else { continue };
        let rel = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{rel_prefix}/{name}")
        };
        if ft.is_dir() {
            collect_files_tree(&entry.path(), &rel, depth + 1, out);
        } else if ft.is_file() {
            let Ok(meta) = entry.metadata() else { continue };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0u64, |d| d.as_secs());
            out.push(outbox::FileEntry {
                name,
                path: rel,
                size: meta.len(),
                mtime,
                url: String::new(),
                view_url: None,
                inline: false,
            });
        }
    }
}

/// Count regular files under `dir`, recursively — the badge-count equivalent
/// of [`collect_files_tree`]. Same traversal (skips symlinks via `file_type`,
/// honours [`sanitize_basename`] and the depth/entry caps), so the number
/// matches the tree the `/outbox`|`/inbox` listing renders even when
/// subfolders are used. The previous badge used a shallow `read_dir` that
/// counted only top-level files, undercounting anything nested in a subfolder.
pub fn count_files_tree(dir: &std::path::Path) -> usize {
    fn walk(dir: &std::path::Path, depth: usize, n: &mut usize) {
        if depth > FILE_LIST_MAX_DEPTH || *n >= FILE_LIST_MAX_ENTRIES {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for entry in rd.flatten() {
            if *n >= FILE_LIST_MAX_ENTRIES {
                break;
            }
            if entry.file_name().to_str().and_then(sanitize_basename).is_none() {
                continue;
            }
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                walk(&entry.path(), depth + 1, n);
            } else if ft.is_file() {
                *n += 1;
            }
        }
    }
    let mut n = 0;
    walk(dir, 0, &mut n);
    n
}

/// Constant-time byte-slice equality.
///
/// False on a length mismatch, folded byte-by-byte on equal lengths, so a
/// remote attacker cannot shave bits off a 128-bit token by timing how quickly
/// different guesses are rejected. Used for **every** token comparison in this
/// module — the master token, the relay token, the remote token and both share
/// tokens — which is why it lives here rather than beside any one of them.
// `pub` is restricted by the surrounding `pub(crate) mod api;` in lib.rs, so
// this is effectively crate-visible; clippy's `pub_with_shorthand` complained
// about `pub(crate)` inside a non-public module, hence the shape.
/// HMAC tag for server-built decision document links. The journal is not
/// tab-scoped, so the daemon's master token keys it; only this tag is placed
/// in the link, never the token itself.
pub fn decisions_link_sig(master_token: &str) -> String {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    use std::fmt::Write as _;
    if master_token.is_empty() {
        return String::new();
    }
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(master_token.as_bytes()) else {
        return String::new();
    };
    mac.update(b"decisions-link:v1");
    let bytes = mac.finalize().into_bytes();
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn decisions_link_sig_for(state: &Arc<Mutex<TabSnapshot>>) -> String {
    let snap = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    decisions_link_sig(&snap.master_token)
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// The `X-Robots-Tag` every response carries.
///
/// A deployed daemon sits behind share links and reverse proxies; a search
/// engine that crawls one must not index a terminal, a file listing or an
/// `/openapi.yaml`.
const ROBOTS_TAG: &str = "X-Robots-Tag: noindex, nofollow, noarchive\r\n";

/// The largest download the viewer will compress.
///
/// Above this the transfer is left alone: a big binary is already in flight for
/// seconds, and re-running it through the encoder under a share token simply
/// burns CPU and memory the box may not have.
const DOWNLOAD_GZIP_MAX: usize = 4 * 1024 * 1024;

/// Whether a value is a `#RRGGBB` colour.
///
/// Checked before anything is echoed into a response **header**, which is a
/// different threat from the HTML/CSS check: `X-Tab-Bg` is a header line, so a
/// CR or LF in the value would end it and start one of the caller's choosing.
/// Six hex digits cannot contain either.
fn is_safe_hex_color(s: &str) -> bool {
    s.len() == 7 && s.starts_with('#') && s[1..].chars().all(|c| c.is_ascii_hexdigit())
}

/// The reason phrase for a status code.
///
/// One table for both writers below, so a status the API can produce never
/// reaches the wire as the bare `"Error"` a `match` with a catch-all arm used to
/// fall back to. Anything unlisted still renders — a reason phrase is
/// decorative, and a missing one must not change the status.
const fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        423 => "Locked",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}

fn respond_json<W: Write>(stream: &mut W, status: u16, body: &str) {
    write!(
        stream,
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\n{ROBOTS_TAG}Content-Length: {}\r\n\r\n{}",
        reason_phrase(status),
        body.len(),
        body
    )
    .ok();
}

/// Let a `file://` page read this reply, when the request came from loopback.
///
/// `/fleet` only. A local dashboard is a `file://` page, whose origin is `null`,
/// so a browser will not let it read a same-origin-less response unless the
/// reply says so — and it must only say so to a caller already on this machine.
/// Applied to the `Reply` rather than kept as a second writer, so the route
/// still answers one typed resource.
fn allow_local_page(reply: tab_atelier_api::Reply, from_loopback: bool) -> tab_atelier_api::Reply {
    if from_loopback {
        reply.with_header("access-control-allow-origin", "*".to_owned())
    } else {
        reply
    }
}

/// Render a [`tab_atelier_api::Reply`] onto the raw writer.
///
/// The bridge the migration is built on. A module that has moved to `-api`
/// returns a `Reply`, and this writes it in the exact shape the daemon's own
/// writers produced — status line, the reply's headers, the robots tag, an
/// explicit `Content-Length` — so a migrated route and an unmigrated one are
/// indistinguishable to a client. That is what lets the modules move one at a
/// time instead of in a single unbuildable commit.
///
/// A `304` is written without a `Content-Length` and without a body: the status
/// forbids a body, and sending `Content-Length: 0` invites a client to look for
/// one. A *streamed* body is refused rather than buffered — this edge writes
/// synchronously, and the routes that stream keep their own writers until the
/// listener itself moves. A 500 with the reason in the log beats half-writing an
/// event stream.
fn write_reply<W: Write>(stream: &mut W, reply: tab_atelier_api::Reply) {
    let tab_atelier_api::ReplyBody::Bytes(body) = reply.body else {
        error!(
            "api: a migrated route answered with a streamed body; this edge writes synchronously, so the route keeps its own writer"
        );
        let msg = "this route cannot stream on the legacy edge";
        let _ = write!(
            stream,
            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain; charset=utf-8\r\n{ROBOTS_TAG}Content-Length: {}\r\n\r\n{msg}",
            msg.len()
        );
        return;
    };
    let mut head = format!("HTTP/1.1 {} {}\r\n", reply.status, reason_phrase(reply.status));
    let mut typed = false;
    for (name, value) in &reply.headers {
        if name.eq_ignore_ascii_case("content-type") {
            typed = true;
        }
        // The reply layer builds every name and value itself — no client input
        // reaches this — so the only failure is an allocation, and there is
        // nothing to do but let the write below fail too.
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    if !typed {
        head.push_str("Content-Type: application/json\r\n");
    }
    head.push_str(ROBOTS_TAG);
    if reply.status == 304 {
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        return;
    }
    // `write!` into the head rather than `format!` into a temporary: the
    // latter allocates a second string per response on a hot path.
    let _ = write!(head, "Content-Length: {}\r\n\r\n", body.len());
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
}

/// Like [`respond_json`], plus `Access-Control-Allow-Origin: *` — gone.
///
/// `/fleet` was its only caller, and that route now answers a typed resource
/// whose loopback-only CORS header is added to the `Reply` by
/// [`allow_local_page`]. One writer fewer, and the rule ("a `file://` page on
/// this machine may read it") is stated once instead of being implied by a
/// second copy of the status line.
use crate::strip_ansi;

fn error_json<W: Write>(stream: &mut W, status: u16, msg: &str) {
    let body = serde_json::to_string(&ErrorResponse { error: msg.to_string() }).unwrap_or_default();
    respond_json(stream, status, &body);
}

/// Send an error as either a self-contained HTML page (browsers — an
/// `Accept: text/html` request) or JSON (curl / API / xterm.js viewer).
/// Used for the auth gate so a revoked share link opened in a browser
/// gets a friendly page instead of a raw `{"error":…}` blob.
fn error_negotiated<W: Write>(stream: &mut W, status: u16, msg: &str, wants_html: bool) {
    if wants_html {
        let reason = match status {
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            _ => "Error",
        };
        let page = error_html_page(status, reason, msg);
        let _ = write!(
            stream,
            "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\n{ROBOTS_TAG}Content-Length: {}\r\n\r\n{page}",
            page.len(),
        );
    } else {
        error_json(stream, status, msg);
    }
}

/// A self-contained (no external resources, inline CSS + SVG) error
/// page. Tailored hint for 401 (the revoked / expired share-link case).
fn error_html_page(status: u16, reason: &str, msg: &str) -> String {
    let hint = if status == 401 || status == 403 {
        "This share link may have been revoked or expired. Ask the owner for a fresh link."
    } else {
        ""
    };
    let hint_html = if hint.is_empty() {
        String::new()
    } else {
        format!(r#"<p class="hint">{hint}</p>"#)
    };
    let esc_msg = html_escape(msg);
    format!(
        r#"<!DOCTYPE html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{status} {reason} — tab-atelier</title>
<style>
:root{{color-scheme:dark}}
*{{box-sizing:border-box}}
body{{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;
background:#0d1b2e;color:#e6edf3;
font:16px/1.5 system-ui,-apple-system,Segoe UI,Roboto,sans-serif}}
main{{max-width:30rem;padding:2.5rem;text-align:center}}
.lock{{width:54px;height:54px;margin:0 auto 1rem;color:#5c99ff;opacity:.95}}
.code{{font-weight:700;letter-spacing:.05em;font-size:.8rem;color:#5c99ff;text-transform:uppercase}}
h1{{font-size:1.5rem;margin:.25rem 0 .75rem}}
p{{margin:.5rem 0;color:#9fb0c3}}
.hint{{margin-top:1.25rem;font-size:.9rem;color:#6b7d92}}
footer{{margin-top:2rem;font-size:.8rem;color:#46566a}}
</style></head>
<body><main>
<svg class="lock" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7"
stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
<rect x="4" y="11" width="16" height="9" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/></svg>
<div class="code">{status} · {reason}</div>
<h1>This link isn’t valid</h1>
<p>{esc_msg}</p>
{hint_html}
<footer>tab-atelier</footer>
</main></body></html>"#,
    )
}

/// Minimal HTML-escape for the error message interpolated into the page.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn handle_connection<S: Read + Write>(
    stream: &mut S,
    state: &Arc<Mutex<TabSnapshot>>,
    _token: &str,
    read_only: bool,
    from_loopback: bool,
) {
    // Owned BufReader around the stream itself — `try_clone` was only used
    // to dodge the read/write borrow on TcpStream, but it doesn't exist on
    // rustls::Stream. Buffering on `&mut S` works for both, and the read
    // side is dropped before any write below.
    let mut reader = BufReader::new(&mut *stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }

    let mut auth_token = None;
    let mut content_length: usize = 0;
    let mut accept_gzip = false;
    // Whether the client prefers an HTML response (a browser opening a
    // share link) vs JSON (curl / API / xterm.js viewer). Drives the
    // content-negotiated error pages — a revoked link gets a friendly
    // 401 page in the browser, machine-readable JSON everywhere else.
    let mut wants_html = false;
    let mut if_none_match: Option<String> = None;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        // RFC 9110 §5.1: header field names are case-insensitive. ureq
        // (and most HTTP/2 clients) send `authorization` lowercase, so
        // match against the lowercased copy instead of the original
        // line.
        if let Some(val) = lower.strip_prefix("authorization: bearer ") {
            auth_token = Some(val.trim().to_string());
        }
        if let Some(val) = lower.strip_prefix("content-length: ") {
            content_length = val.trim().parse().unwrap_or(0);
        }
        if let Some(val) = lower.strip_prefix("accept-encoding: ")
            && val.split(',').any(|tok| tok.trim().eq_ignore_ascii_case("gzip"))
        {
            accept_gzip = true;
        }
        if let Some(val) = lower.strip_prefix("if-none-match: ") {
            if_none_match = Some(val.trim().trim_matches('"').to_string());
        }
        if let Some(val) = lower.strip_prefix("accept: ") {
            // Browsers lead with `text/html`; treat its presence as
            // "wants HTML". curl's `*/*` and API clients' JSON stay JSON.
            wants_html = val.contains("text/html");
        }
    }

    let trimmed = request_line.trim().to_string();
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    // Treat HEAD as GET for routing. Cloudflare Tunnel health checks
    // (and curl -I) hit endpoints with HEAD; we don't want them to
    // 405. Response writers honour the convention by including a
    // body — fine for HEAD since clients are expected to discard it.
    let method = if parts[0].eq_ignore_ascii_case("HEAD") {
        "GET".to_string()
    } else {
        parts[0].to_string()
    };
    let raw_path = parts[1].to_string();

    // The raw query string, kept whole for `tab_atelier_api::Request` while the
    // named values below are pulled out of it. Both views are needed: the
    // migration's handlers read `query_value("name")`, and the unmigrated ones
    // take the already-parsed `usize`s. Owned, not borrowed from `raw_path`,
    // which `path` below replaces by value.
    let mut query_raw = String::new();
    let (path, query_token, query_lines) = if let Some((p, q)) = raw_path.split_once('?') {
        q.clone_into(&mut query_raw);
        let qt = q
            .split('&')
            .find_map(|pair| pair.strip_prefix("token="))
            .map(std::string::ToString::to_string);
        let ql = q
            .split('&')
            .find_map(|pair| pair.strip_prefix("lines="))
            .and_then(|s| s.parse::<usize>().ok());
        // `token` reaches the auth gate below; `sig` is read from the raw query
        // for per-outbox-file HMAC links so it can be verified without parsing
        // the query twice.
        let _ = q;
        // `since`, `crc`, `name` and `path` are no longer pulled out here: the
        // routes that read them are migrated, and they read the raw query
        // through `tab_atelier_api::Request`. One parser, and the parameters a
        // route understands are declared in the route rather than asserted to
        // be one of seven the dispatcher happens to know about.
        (p.to_string(), qt, ql)
    } else {
        (raw_path, None, None)
    };
    // Strip a trailing slash so a path like `/tabs/.../view/` (added
    // by some reverse proxies / Cloudflare Tunnel normalisation)
    // still matches the `ends_with("/view")` route arms below.
    // `/` itself is preserved so the root keeps working.
    // Remembered, not just stripped: the browser resolves the page's relative
    // asset URLs against the path IT requested, so `/tabs/0/view/` sits one
    // directory deeper than `/tabs/0/view` and needs one more `../`. Matching
    // the route without carrying this made every asset 404 behind a proxy that
    // normalises trailing slashes.
    let had_trailing_slash = path.len() > 1 && path.ends_with('/');
    let path = if had_trailing_slash {
        path.trim_end_matches('/').to_string()
    } else {
        path
    };

    // Reject oversized bodies BEFORE allocating / reading the body —
    // refuses with 413 on the headers alone, so a hostile client can't
    // force a large `vec![0u8; content_length]` allocation by lying
    // about size or streaming a TB. Only the file-upload route is
    // allowed the full `UPLOAD_MAX_BYTES`; every other route (status
    // updates, input, prompts, …) has tiny bodies, so they're capped
    // far lower to stop body pre-allocation from being a memory-
    // amplification lever on routes the per-token upload-slot cap
    // doesn't gate.
    let is_upload_route = method == "POST" && path.ends_with("/files");
    let body_cap = if is_upload_route {
        UPLOAD_MAX_BYTES
    } else {
        NON_UPLOAD_MAX_BODY_BYTES
    };
    if content_length > body_cap {
        drop(reader);
        let limit_mib = body_cap / (1024 * 1024);
        error_json(stream, 413, &format!("request body exceeds {limit_mib} MiB limit"));
        return;
    }

    // Read the body (if any) before dropping the reader so we can write the
    // response back through `stream` without a borrow conflict.
    let body_bytes: Vec<u8> = if content_length > 0 {
        let mut buf = vec![0u8; content_length];
        if reader.read_exact(&mut buf).is_err() {
            drop(reader);
            error_json(stream, 400, "could not read body");
            return;
        }
        buf
    } else {
        Vec::new()
    };
    drop(reader);
    // As a `Bytes` from here on — zero-copy from the `Vec` — because
    // `tab_atelier_api::Request` and every `Validated` body take one, and a
    // migrated handler must be able to read the body without a second buffer.
    // The one handler that *owns* the bytes (the keystroke queue) copies them
    // back out; every other one only reads.
    let body_bytes = bytes::Bytes::from(body_bytes);

    // Public vendor-asset routes bypass auth entirely. They serve
    // a fixed pinned copy of xterm.js + xterm.css that the share
    // viewer needs to render — no secrets in either file. Bypass
    // here so a recipient who opens the share link in a fresh
    // browser (without the token in their session cookies) can
    // still load the JS that fetches /stream with the token from
    // the URL.
    // Public static assets (spec, catalog, viewer JS/CSS/font, icons) are
    // served before the auth gate — a favicon / spec fetch never needs a token.
    if let Some(reply) = assets::serve(
        method.as_str(),
        path.as_str(),
        tab_atelier_api::Conditional {
            accept_gzip,
            if_none_match: if_none_match.as_deref(),
        },
    ) {
        write_reply(stream, reply);
        return;
    }

    // Tab viewer/terminal links authenticate with the per-tab random share
    // token in `?token=` (or a bearer credential); the master token never
    // appears in a tab link. Each outbox/inbox file link instead carries its
    // own path-bound `?sig=` HMAC, accepted only for that exact file's GET.
    let tab_share_path = path.strip_prefix("/tabs/by-id/").and_then(|rest| {
        let (uuid, suffix) = rest.split_once('/')?;
        let action = suffix.split('/').next().unwrap_or("");
        matches!(
            action,
            "view" | "output" | "stream" | "input" | "files" | "outbox" | "inbox"
        )
        .then_some((uuid, action, suffix))
    });
    let decisions_doc_path = matches!(path.as_str(), "/decisions/file" | "/decisions/view" | "/decisions/pdf");
    let query_sig = query_raw
        .split('&')
        .find_map(|pair| pair.strip_prefix("sig="))
        .map(ToOwned::to_owned);
    // Credentials are accepted from the Authorization header, or for per-tab
    // share tokens from `?token=` (browser navigation). The master token is
    // header-only; per-outbox-file links carry their own `?sig=`.
    let provided_token = auth_token.clone();
    // Permission gate, in order:
    //
    // 1. Master token (`api.token`) — full access to every route, no scoping.
    // 2. Per-tab share token (`?token=` or Authorization Bearer) recognised
    //    only on `/tabs/by-id/{uuid}/...` share actions. The `ro` token is
    //    refused on `/input`, `/inbox` and uploads with 403.
    // 3. Per-file HMAC `?sig=` recognised only on a GET of that exact
    //    outbox/inbox file; it never authorizes another path, the viewer,
    //    the listing or terminal actions.
    //
    // Auth happens before route dispatch, so the inner match arms don't need
    // to re-check; if execution reaches them, this gate has already accepted
    // the request at the right level.
    let is_master = {
        let snap = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let ok = !snap.master_token.is_empty()
            && constant_time_eq(
                provided_token.as_deref().unwrap_or("").as_bytes(),
                snap.master_token.as_bytes(),
            );
        if ok {
            snap.touch();
        }
        ok
    };
    // A sidecar peer (`remote attach` / `put` / `get` from another machine)
    // authenticates with THIS instance's remote token, scoped to the tab
    // operations it performs (see `sidecar_route`). It deliberately cannot
    // rotate credentials, read the log ring, reconfigure the relay or dump the
    // env — handing a peer the master token would grant all of that, for as
    // long as it holds it.
    let is_remote_peer = !is_master
        && provided_token
            .as_deref()
            .is_some_and(|p| constant_time_eq(p.as_bytes(), crate::remote_token().as_bytes()))
        && sidecar_route(&method, &path);
    if is_remote_peer {
        state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).touch();
    }
    // The per-tab viewer token that authorized this request (if any), so the
    // viewer page embeds the same token in its server-built URLs.
    let mut granted_token: Option<String> = None;
    if !is_master && !is_remote_peer {
        let presented_token = query_token.as_deref().or(auth_token.as_deref());
        let presented_sig = query_sig.as_deref().or(auth_token.as_deref());
        let allowed = if let Some((uuid, action, suffix)) = tab_share_path {
            // Exact sandbox-relative path a per-file HMAC link may name: only
            // GET downloads of that one file, never the listing/viewer/terminal.
            let requested_file = if method == "GET" {
                if action == "files" {
                    query_raw
                        .split('&')
                        .find_map(|pair| pair.strip_prefix("path="))
                        .map(url_decode)
                } else if action == "outbox" {
                    suffix
                        .strip_prefix("outbox/")
                        .map(|rest| format!("outbox/{}", url_decode(rest)))
                } else {
                    None
                }
            } else {
                None
            };
            let state_g = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut matched_token: Option<String> = None;
            let verdict = state_g.tabs.iter().find(|t| &*t.id == uuid).and_then(|t| {
                let needs_rw = matches!(action, "input" | "inbox") || (action == "files" && method == "POST");
                if let Some(p) = presented_token {
                    let rw_match =
                        !t.share_token_rw.is_empty() && constant_time_eq(t.share_token_rw.as_bytes(), p.as_bytes());
                    let ro_match =
                        !t.share_token_ro.is_empty() && constant_time_eq(t.share_token_ro.as_bytes(), p.as_bytes());
                    if rw_match {
                        matched_token = Some(p.to_owned());
                        return Some(true);
                    }
                    if ro_match {
                        if needs_rw {
                            return Some(false);
                        }
                        matched_token = Some(p.to_owned());
                        return Some(true);
                    }
                }
                if needs_rw {
                    return None;
                }
                let relative = requested_file.as_deref()?;
                if !(relative.starts_with("outbox/") || relative.starts_with("inbox/")) {
                    return None;
                }
                let sig = presented_sig?;
                let expected = crate::tab_file_sig(&t.link_secret, &t.id, relative);
                (!expected.is_empty() && constant_time_eq(expected.as_bytes(), sig.as_bytes())).then_some(true)
            });
            if verdict == Some(true) {
                state_g.touch();
                granted_token = matched_token;
            }
            drop(state_g);
            verdict
        } else if decisions_doc_path && let Some(p) = presented_sig {
            let state_g = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let expected = decisions_link_sig(&state_g.master_token);
            let ok = !expected.is_empty() && constant_time_eq(p.as_bytes(), expected.as_bytes());
            if ok {
                state_g.touch();
            }
            drop(state_g);
            ok.then_some(true)
        } else {
            None
        };
        match allowed {
            Some(true) => {}
            Some(false) => {
                error_negotiated(stream, 403, "share link is read-only", wants_html);
                return;
            }
            None => {
                debug!("API: 401 unauthorized request to {path}");
                error_negotiated(stream, 401, "invalid or missing token", wants_html);
                return;
            }
        }
    }

    // The activity-signal bump ("a real client is talking to us" — keeps
    // the GUI input drain / headless main loop on their fast tick) now
    // happens inside the auth locks above; unauthenticated probes and
    // public asset fetches still don't count.
    debug!("API: {method} {path}");

    // Block every mutating verb when the process was launched with
    // --read-only. The flag is meant to advertise "this instance never
    // changes anything", so an open-ended HTTP API that closes tabs or
    // sends keystrokes would violate that contract from the outside.
    let is_mutating = matches!(method.as_str(), "DELETE" | "POST" | "PUT" | "PATCH");
    if is_mutating && read_only {
        error_json(stream, 403, "tab-atelier is running in --read-only mode");
        return;
    }

    // The envelope a migrated handler is given. Borrows the parsed request, so
    // building it costs nothing and the dispatch below stays allocation-free
    // until a route is actually reached. `if_none_match` was stripped of its
    // quotes while the headers were read, which is the form `Conditional` wants.
    let envelope = tab_atelier_api::Request {
        method: method.as_str(),
        path: path.as_str(),
        query: query_raw.as_str(),
        body: &body_bytes,
        conditional: tab_atelier_api::Conditional {
            accept_gzip,
            if_none_match: if_none_match.as_deref(),
        },
    };

    // Path first, then method. A path the API serves, reached with the wrong
    // verb, is a 405 — the routing produces that answer itself, rather than a
    // second list of paths kept by hand in step with a method-first match, which
    // drifts the first time a route is added and no one thinks to add it twice.
    // An unknown path falls to the last arm and is a 404.
    match path.as_str() {
        // ---- fixed paths ----
        "/" | "/tabs" => match method.as_str() {
            "GET" => write_reply(
                stream,
                tabs::list(
                    state,
                    tab_atelier_api::Conditional {
                        accept_gzip,
                        if_none_match: if_none_match.as_deref(),
                    },
                ),
            ),
            "POST" if path == "/tabs" => write_reply(stream, tabs::create(&envelope, state).into()),
            _ => method_not_allowed(stream),
        },
        // Lean per-tab consumption projection for a dashboard poller — the
        // same live numbers as `/tabs` but WITHOUT the heavy `output` /
        // `raw_output` scrollback dumps, so it's cheap to poll ~1 s. Same
        // auth gate as `/tabs` (checked upstream of this match).
        "/tabs/usage" => match method.as_str() {
            "GET" => {
                let usage = usage::run(state);
                write_reply(
                    stream,
                    usage::reply(
                        &usage,
                        tab_atelier_api::Conditional {
                            accept_gzip,
                            if_none_match: if_none_match.as_deref(),
                        },
                    ),
                );
            }
            _ => method_not_allowed(stream),
        },
        "/tabs/rotate-tokens" => match method.as_str() {
            "POST" => write_reply(stream, tokens::rotate(state).into()),
            _ => method_not_allowed(stream),
        },
        "/master-token/reset" => match method.as_str() {
            "POST" => write_reply(stream, tokens::reset_master(state).into()),
            _ => method_not_allowed(stream),
        },
        "/limits/default" => match method.as_str() {
            "POST" => write_reply(stream, limits::set_default(&envelope, state).into()),
            _ => method_not_allowed(stream),
        },
        "/agent-only" => match method.as_str() {
            "POST" => write_reply(stream, agent_only::set(&envelope, state).into()),
            _ => method_not_allowed(stream),
        },
        "/relay-mode" => match method.as_str() {
            "POST" => write_reply(stream, relay::mode(&envelope, state).into()),
            _ => method_not_allowed(stream),
        },
        "/relay-config" => match method.as_str() {
            "GET" => write_reply(stream, relay::config_get().into()),
            "POST" => write_reply(stream, relay::config_set(&envelope, state).into()),
            _ => method_not_allowed(stream),
        },
        "/logs" => match method.as_str() {
            "GET" => {
                // Loopback only. The ring holds whatever the daemon logged — tab
                // names, cwds, endpoint labels, error strings — and the API binds
                // 0.0.0.0 in the default config, so holding the master token from
                // another host must not be enough to read it. The peer address is
                // the gate; `X-Forwarded-For` is deliberately NOT consulted, since
                // a proxy on this host would then let anyone forge it.
                if !from_loopback {
                    error_json(stream, 403, "logs are readable from 127.0.0.1 only");
                    return;
                }
                let n = query_lines.unwrap_or(200).min(crate::log_ring::CAPACITY);
                let body = serde_json::json!({ "lines": crate::log_ring::tail(n) }).to_string();
                respond_json(stream, 200, &body);
            }
            _ => method_not_allowed(stream),
        },
        "/claims" => match method.as_str() {
            "GET" => {
                let now = crate::unix_millis();
                let claims = crate::claims::with_registry(|r| r.active(now));
                let body = serde_json::json!({ "claims": claims, "now_ms": now }).to_string();
                respond_json(stream, 200, &body);
            }
            "POST" => write_reply(stream, claims_route::grant(&envelope).into()),
            _ => method_not_allowed(stream),
        },
        "/claims/release" => match method.as_str() {
            "POST" => write_reply(stream, claims_route::release(&envelope).into()),
            _ => method_not_allowed(stream),
        },
        "/fleet" => match method.as_str() {
            "GET" => write_reply(
                stream,
                allow_local_page(fleet_route::get(&envelope, state).into(), from_loopback),
            ),
            _ => method_not_allowed(stream),
        },
        "/blackboard" => match method.as_str() {
            "GET" => write_reply(stream, blackboard_route::list(&envelope).into()),
            "POST" => write_reply(stream, blackboard_route::merge(&envelope).into()),
            _ => method_not_allowed(stream),
        },
        // The decision journal: a project puts a question in front of a person without needing the
        // Kiosk UI, and reads back what is waiting. Appending is idempotent by id, so a re-running
        // producer is safe — see `Appended` for what a repeat is allowed to change.
        "/decisions" => match method.as_str() {
            "GET" => write_reply(stream, decisions_route::list(&envelope).into()),
            "POST" => write_reply(stream, decisions_route::append(&envelope).into()),
            _ => method_not_allowed(stream),
        },
        "/decisions/file" => match method.as_str() {
            "GET" => write_reply(stream, decisions_route::file(&envelope)),
            _ => method_not_allowed(stream),
        },
        "/decisions/view" => match method.as_str() {
            "GET" => {
                let sig = decisions_link_sig_for(state);
                write_reply(stream, decisions_route::view(&envelope, &sig));
            }
            _ => method_not_allowed(stream),
        },
        "/decisions/pdf" => match method.as_str() {
            "GET" => write_reply(stream, decisions_route::pdf(&envelope)),
            _ => method_not_allowed(stream),
        },
        "/env" => match method.as_str() {
            "GET" => write_reply(stream, env::list_global().into()),
            "POST" => write_reply(stream, env::set_global(&envelope, state).into()),
            _ => method_not_allowed(stream),
        },
        // ---- tab-scoped: `/tabs/<key>/<segment>` and `/tabs/by-id/<uuid>/…` ----
        // The key is opaque here — the guards key off the trailing segment — so
        // these are one arm. A tab path matching no segment is a 405 like the
        // fixed paths, not a 404: the path exists, the segment does not.
        p if p.starts_with("/tabs/") => match method.as_str() {
            #[cfg(feature = "catbus")]
            "GET" if p.ends_with("/catbus") => write_reply(stream, catbus::session_request(&envelope, state).into()),
            #[cfg(feature = "catbus")]
            "POST" if p.ends_with("/catbus/message") => {
                write_reply(stream, catbus::message(&envelope, state).into());
            }
            #[cfg(feature = "catbus")]
            "GET" if p.ends_with("/catbus/messages") => {
                write_reply(stream, catbus::messages_request(&envelope, state).into());
            }
            "GET" if p.ends_with("/view") => {
                write_reply(
                    stream,
                    view::run(&envelope, state, had_trailing_slash, granted_token.as_deref()).into(),
                );
            }
            "GET" if p.ends_with("/output") => {
                write_reply(stream, output::run(&envelope, state).into());
            }
            "GET" if p.ends_with("/env") => write_reply(stream, env::list_tab(&envelope, state).into()),
            "POST" if p.ends_with("/env") => write_reply(stream, env::set_tab(&envelope, state).into()),
            "DELETE" if !p[6..].contains('/') || (p[6..].starts_with("by-id/") && p[6..].matches('/').count() == 1) => {
                write_reply(stream, tabs::close(&envelope, state).into());
            }
            "POST" if p.ends_with("/meta") => write_reply(stream, meta::set(&envelope, state)),
            // Mint (or return) this tab's RW share token, so a caller that is
            // not the GUI — the Kiosk — can build a terminal link without ever
            // holding the master token. The share token authorises one tab.
            "POST" if p.starts_with("/tabs/by-id/") && p.ends_with("/share") => {
                write_reply(stream, tokens::mint_share(&envelope, state).into());
            }
            "POST" if p.ends_with("/resize") => write_reply(stream, resize::run(&envelope, state).into()),
            "POST" if p.ends_with("/limits") => write_reply(stream, limits::set_tab(&envelope, state).into()),
            "POST" if p.ends_with("/rename") => write_reply(stream, rename::run(&envelope, state).into()),
            // (Old `POST /tabs/<idx>/activate` route removed — that was
            // the Android ta-remote app's "tap a tab in the list to make
            // it the desktop's active one" gesture. The WS frame
            // `TAG_ACTIVATE` covers the same intent for the web viewer
            // and no CLI subcommand depends on it.)
            "POST" if p.starts_with("/tabs/by-id/") && p.ends_with("/status") => {
                write_reply(stream, status::run(&envelope, state).into());
            }
            "POST" if p.ends_with("/files") => {
                write_reply(
                    stream,
                    files::upload(
                        &envelope,
                        state,
                        provided_token.as_deref().or_else(|| envelope.query_value("token")),
                    )
                    .into(),
                );
            }
            "GET" if p.ends_with("/files") => {
                write_reply(stream, files::download(&envelope, state).into());
            }
            // A named download: `/tabs/<key>/outbox/<name>`. The name is in the
            // path so the browser's fallback filename is already correct when an
            // `<a download>` is ignored (it is, cross-origin).
            "GET" if p.contains("/outbox/") => {
                write_reply(stream, files::download_by_path(&envelope, state).into());
            }
            // List `outbox/` or `inbox/` contents so the viewer can
            // render the download / sent-files panels. The panel header
            // shows `dir` (absolute path) so the user can paste it into
            // Claude / their agent ("read inbox/foo.txt"). RO + RW
            // share-tokens both allowed, master token always allowed.
            "GET" if p.ends_with("/outbox") || p.ends_with("/inbox") => {
                write_reply(stream, outbox::list(&envelope, state).into());
            }
            "POST" if p.starts_with("/tabs/by-id/") && p.ends_with("/lock") => {
                write_reply(stream, lock::run(&envelope, state).into());
            }
            "POST" if p.starts_with("/tabs/by-id/") && p.ends_with("/net") => {
                write_reply(stream, net::set(&envelope, state).into());
            }
            "POST" if p.starts_with("/tabs/by-id/") && p.ends_with("/net-allow") => {
                write_reply(stream, net::allow(&envelope, state).into());
            }
            "POST" if p.starts_with("/tabs/by-id/") && p.ends_with("/ssh-agent") => {
                write_reply(stream, ssh_agent::set(&envelope, state).into());
            }
            "POST" if p.starts_with("/tabs/by-id/") && p.ends_with("/schedule") => {
                write_reply(stream, schedule::run(&envelope, state).into());
            }
            "POST" if p.starts_with("/tabs/by-id/") && p.ends_with("/bg-color") => {
                write_reply(stream, tab_props::bg_color(&envelope, state).into());
            }
            "POST" if p.starts_with("/tabs/by-id/") && p.ends_with("/badge") => {
                write_reply(stream, tab_props::badge(&envelope, state).into());
            }
            "POST" if p.starts_with("/tabs/by-id/") && p.ends_with("/context") => {
                write_reply(stream, tab_props::context(&envelope, state).into());
            }
            "POST" if p.starts_with("/tabs/by-id/") && p.ends_with("/assignment") => {
                write_reply(stream, tab_props::assignment(&envelope, state).into());
            }
            "POST" if p.ends_with("/input") => write_reply(stream, input::run(&envelope, state).into()),
            _ => method_not_allowed(stream),
        },
        _ => error_json(stream, 404, "not found"),
    }
}

/// The uniform 405 for a path the API serves, reached with the wrong verb.
fn method_not_allowed<W: Write>(stream: &mut W) {
    error_json(stream, 405, "method not allowed");
}

// Async I/O — hyper drives connection setup, ALPN negotiation
// (h2/http/1.1) and keep-alive; the sync `handle_connection`
// handler runs unmodified per request via spawn_blocking against a
// `MemAdapter` (Cursor reader + Vec writer). Each persistent
// connection thus amortises TCP+TLS setup across every keystroke
// POST and every output poll — the change the user could feel.

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};

/// Unified response body for the hyper service: most routes buffer a
/// `Full<Bytes>`, but the relay route streams SSE — both erase to this boxed
/// body (error type `Infallible`; an upstream read error just ends the stream).
type RespBody = BoxBody<Bytes, std::convert::Infallible>;
use hyper::server::conn::http1 as h1_conn;
use hyper::server::conn::http2 as h2_conn;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use std::convert::Infallible;
use tokio::net::TcpListener as TokioListener;

/// In-memory adapter that lets the existing sync handler read a
/// pre-formatted HTTP/1.1 request and write its response into a
/// `Vec<u8>` we can hand back to hyper. The input is the header block
/// CHAINED with hyper's collected body `Bytes` — the body used to be
/// appended into the header buffer, which duplicated every upload
/// (100 MiB cap, 3 in flight per token ⇒ hundreds of MiB of transient
/// RSS for data hyper already held).
struct MemAdapter {
    input: std::io::Chain<std::io::Cursor<Vec<u8>>, std::io::Cursor<Bytes>>,
    output: Vec<u8>,
}
impl Read for MemAdapter {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.input.read(buf)
    }
}
impl Write for MemAdapter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.output.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Format a hyper `Request` (already-collected body) as raw HTTP/1.1
/// bytes the existing handler can parse. The handler reads method +
/// path from the request line, headers (Authorization, Content-Length,
/// Accept-Encoding, If-None-Match), and then a body of `Content-Length`
/// bytes — everything else hyper sent is dropped.
fn format_h1_request(method: &str, uri: &str, headers: &hyper::HeaderMap, body_len: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(512);
    let _ = write!(&mut buf, "{method} {uri} HTTP/1.1\r\n");
    for (name, value) in headers {
        if name == hyper::header::CONTENT_LENGTH {
            // Force a length consistent with the actual body we ship.
            continue;
        }
        if let Ok(v) = value.to_str() {
            let _ = write!(&mut buf, "{}: {}\r\n", name.as_str(), v);
        }
    }
    let _ = write!(&mut buf, "Content-Length: {body_len}\r\n\r\n");
    buf
}

/// Parse the bytes emitted by `handle_connection` and return a hyper response.
///
/// The handler always emits `HTTP/1.1 STATUS REASON` + headers + body.
/// We ignore the reason phrase (hyper rebuilds it) and pass headers +
/// body through.
fn parse_h1_response(bytes: Vec<u8>) -> Response<Full<Bytes>> {
    let (status, headers, body_bytes) = parse_h1_parts(bytes);
    let mut builder = Response::builder().status(status);
    for (name, value) in &headers {
        builder = builder.header(name, value);
    }
    builder
        .body(Full::new(body_bytes))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
}

/// Pure core of [`parse_h1_response`]: (status, headers, body) parsed
/// out of the handler's raw bytes, with the body sliced zero-copy and
/// clamped to `Content-Length` when present.
fn parse_h1_parts(bytes: Vec<u8>) -> (u16, Vec<(String, String)>, Bytes) {
    // Find header/body split.
    let split = bytes.windows(4).position(|w| w == b"\r\n\r\n");
    // Move the handler's Vec into `Bytes` and slice the body out of it —
    // zero-copy, where this used to `copy_from_slice` the whole body
    // (up to a full file download) once more per request.
    let all = Bytes::from(bytes);
    let (head, body) = split.map_or_else(|| (all.clone(), Bytes::new()), |i| (all.slice(..i), all.slice(i + 4..)));
    let head_text = std::str::from_utf8(&head).unwrap_or("");
    let mut lines = head_text.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| {
            let mut parts = l.split_whitespace();
            parts.next(); // HTTP/1.1
            parts.next()
        })
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(500);
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut content_length: Option<usize> = None;
    for line in lines {
        if let Some(colon) = line.find(':') {
            let name = line[..colon].trim();
            let value = line[colon + 1..].trim();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().ok();
            }
            headers.push((name.to_string(), value.to_string()));
        }
    }
    let body_bytes = content_length.map_or_else(|| body.clone(), |n| body.slice(..n.min(body.len())));
    (status, headers, body_bytes)
}

/// hyper service: collects the body, hands the request to the sync
/// handler on the blocking pool, parses the response back.
async fn handle_hyper_request(
    req: Request<Incoming>,
    state: Arc<Mutex<TabSnapshot>>,
    token: String,
    read_only: bool,
    from_loopback: bool,
) -> Result<Response<RespBody>, Infallible> {
    let path = req.uri().path().to_string();
    // Intercept WS upgrade BEFORE we collect the body into the sync
    // adapter — the WS handshake needs the original Request so it
    // can return a 101 Switching Protocols + park the connection.
    if let Some((key, is_uuid)) = crate::api_ws::parse_ws_path(&path) {
        let key = key.to_string();
        return Ok(crate::api_ws::handle_upgrade(req, state, read_only, key, is_uuid).map(BodyExt::boxed));
    }
    // Anthropic API relay (streaming SSE) — also handled natively so the
    // response body can stream, escaping the buffered `Full<Bytes>` path (like
    // the WS upgrade above). Everything else falls through to the sync handler.
    if path.starts_with("/relay/anthropic/") {
        return Ok(handle_relay(req, &token).await);
    }
    let method = req.method().to_string();
    let uri = req
        .uri()
        .path_and_query()
        .map_or_else(|| req.uri().to_string(), std::string::ToString::to_string);
    // Split the request instead of cloning the whole HeaderMap just
    // because `into_body()` would consume it.
    let (parts, body) = req.into_parts();
    let headers = parts.headers;
    let body = match body.collect().await {
        Ok(c) => c.to_bytes(),
        Err(_) => {
            return Ok(Response::builder()
                .status(400)
                .body(Full::new(Bytes::from("bad body")).boxed())
                .unwrap_or_else(|_| Response::new(Full::new(Bytes::new()).boxed())));
        }
    };
    let head = format_h1_request(&method, &uri, &headers, body.len());
    let resp = tokio::task::spawn_blocking(move || {
        let mut adapter = MemAdapter {
            // Chain the header block with hyper's body `Bytes` instead of
            // concatenating — no second copy of the (up to 100 MiB) body.
            input: std::io::Read::chain(std::io::Cursor::new(head), std::io::Cursor::new(body)),
            output: Vec::with_capacity(1024),
        };
        handle_connection(&mut adapter, &state, &token, read_only, from_loopback);
        adapter.output
    })
    .await
    .unwrap_or_default();
    Ok(parse_h1_response(resp).map(BodyExt::boxed))
}

/// A small buffered relay response (errors / 401s), boxed to match [`RespBody`].
/// Claude Code's reachability probe: `HEAD`/`GET {base}/api/hello`, sent with
/// NO credential at all — it runs before the client has one to present. A 401
/// there reads as "this endpoint is broken" and the whole relay looks dead,
/// even though the real `/v1/messages` calls would authenticate fine.
///
/// Answered locally and unauthenticated: no upstream call, no token touched,
/// and it discloses nothing that completing the TCP handshake hasn't already.
/// Deliberately an exact path match — an unauthenticated branch is security
/// surface, so it stays one probe wide.
fn relay_hello(head_only: bool) -> Response<RespBody> {
    let body = if head_only { "" } else { "{}" };
    Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body)).boxed())
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new()).boxed()))
}

fn relay_status(code: u16, msg: &str) -> Response<RespBody> {
    Response::builder()
        .status(code)
        .header("content-type", "text/plain; charset=utf-8")
        .body(Full::new(Bytes::from(msg.to_owned())).boxed())
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new()).boxed()))
}

/// Streaming Anthropic API relay (`/relay/anthropic/*`).
///
/// A native async handler so the SSE response streams end-to-end (the buffered
/// sync path can't). Role is config-driven: the **egress** instance forwards to
/// `api.anthropic.com` injecting the remote's Claude OAuth token (see
/// [`crate::relay`]); otherwise the **local** instance forwards to the
/// configured remote's `/relay/anthropic/*`. Auth: this instance's relay token
/// in either `x-api-key` (what a claude client sends) or `Authorization:
/// Bearer` (what our forwarding hop sends) — the role doesn't change which
/// header is accepted.
async fn handle_relay(req: Request<Incoming>, master_token: &str) -> Response<RespBody> {
    let method = req.method().clone();
    let full = req.uri().path();
    let sub = full.strip_prefix("/relay/anthropic").unwrap_or("").to_string();
    let sub_pq = req.uri().query().map_or_else(|| sub.clone(), |q| format!("{sub}?{q}"));
    let egress = crate::relay_egress();

    // Reachability probe first: it carries no credential by design, so it has
    // to be answered before the auth gate or the client concludes the relay is
    // unusable and never gets as far as an authenticated call.
    if sub == "/api/hello" && matches!(method, hyper::Method::HEAD | hyper::Method::GET) {
        return relay_hello(method == hyper::Method::HEAD);
    }

    // Auth against this instance's relay token (constant-time), from EITHER
    // header, whatever the role.
    //
    // These used to be role-dependent — Bearer on an egress instance, x-api-key
    // on a local hop — because a claude client speaks x-api-key and our own
    // forwarding hop speaks Bearer. That made the header a second, undocumented
    // thing to get right: a claude pointed straight at an egress box, or an
    // operator running the README's smoke test there, sends x-api-key, gets an
    // empty credential and a 401 that says nothing about the real problem. The
    // token is the same secret either way, so which envelope carries it buys
    // nothing.
    // Captured before the body is consumed: whatever the client opted into
    // travels with the request, on both hops.
    let client_beta = req
        .headers()
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let provided = req
        .headers()
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .or_else(|| {
            req.headers()
                .get(hyper::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(str::to_owned)
        })
        .unwrap_or_default();
    // The relay token is the ONLY credential for this route. It authenticates
    // the relay and nothing else, so the value sitting in a claude tab's
    // ANTHROPIC_API_KEY cannot administer the instance if it leaks — which is
    // the entire point, and is why the master token is not a second way in.
    if !constant_time_eq(provided.as_bytes(), crate::relay_token().as_bytes()) {
        // A bare "unauthorized" leaves the operator guessing which hop, which
        // route and which credential was wrong — the whole point of the relay
        // is that two machines and three tokens are involved. Say what we can
        // without printing anyone's secret: the hop, the path, the header the
        // client used, and whether what it sent was the master token (the most
        // common mistake, since that IS what older builds wanted here).
        let looks_like_master =
            !master_token.is_empty() && constant_time_eq(provided.as_bytes(), master_token.as_bytes());
        let hop = if egress { "egress" } else { "local" };
        let diagnosis = if provided.is_empty() {
            "no credential presented"
        } else if looks_like_master {
            "presented the MASTER token — the relay takes `tab-atelier relay token` only"
        } else {
            "credential did not match this instance's relay token"
        };
        log::warn!(
            "relay: 401 on {method} /relay/anthropic{sub} ({hop} hop, {len} chars presented): {diagnosis}",
            len = provided.chars().count(),
        );
        return relay_status(401, &format!("relay: unauthorized ({hop} hop: {diagnosis})"));
    }

    let content_type = req
        .headers()
        .get(hyper::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_owned();
    let is_post = method == hyper::Method::POST;
    let (_parts, body) = req.into_parts();
    let body = match body.collect().await {
        Ok(c) => c.to_bytes(),
        Err(_) => return relay_status(400, "relay: bad request body"),
    };
    let target = crate::relay_target();

    // Bridge ureq's blocking response reader → an async hyper stream. The
    // blocking task sends the (status, content-type) meta over a oneshot, then
    // pumps body chunks over an mpsc; the async side builds a StreamBody.
    let (meta_tx, meta_rx) = tokio::sync::oneshot::channel::<Result<(u16, Option<String>), String>>();
    let (body_tx, body_rx) = tokio::sync::mpsc::channel::<Bytes>(16);
    tokio::task::spawn_blocking(move || {
        let agent = crate::relay::relay_agent();
        let (url, bearer, cf) = if egress {
            // The egress role moved out to the `tab-atelier-proxy` package.
            //
            // It authenticated an entire fleet with ONE shared token, which
            // cannot say who spent the quota and cannot be taken away from one
            // machine without re-keying every other. The replacement has an
            // account per person and a key each. It is also a server, and this
            // is a terminal emulator — running it here meant installing X11 and
            // gpui on a box that wanted neither.
            //
            // Refused loudly rather than quietly forwarding: a relay that keeps
            // half-working after its credential model changed is worse than one
            // that says what to install.
            let _ = meta_tx.send(Err(
                "the egress role is now the `tab-atelier-proxy` package — install it there, \
                 add the account and its key in the proxy's web interface, then point this \
                 instance at it with `relay via`. See docs/proxy.md"
                    .to_owned(),
            ));
            return;
        } else if let Some(t) = target {
            // Without a relay token for the peer there is nothing to present,
            // and forwarding an empty Bearer just turns a local misconfig into
            // a 401 from the other machine — the hardest kind to diagnose.
            if t.token.is_empty() {
                let _ = meta_tx.send(Err(format!(
                    "no relay token for {} — run `tab-atelier relay token` there, then                      `remote add … --relay-token <it>` here",
                    t.url
                )));
                return;
            }
            let cf = (!t.cf_access_client_id.is_empty())
                .then(|| (t.cf_access_client_id.clone(), t.cf_access_client_secret.clone()));
            (format!("{}/relay/anthropic{sub_pq}", t.url), t.token, cf)
        } else {
            let _ = meta_tx.send(Err("relay not configured (set relay_endpoint_id)".to_owned()));
            return;
        };

        // Build the header list once (ureq's POST/GET builders are distinct
        // typestates, so apply them inside each branch).
        let mut hdrs: Vec<(&str, String)> = vec![
            ("Content-Type", content_type),
            ("Authorization", format!("Bearer {bearer}")),
        ];
        if egress {
            hdrs.push(("anthropic-version", crate::relay::ANTHROPIC_VERSION.to_owned()));
            hdrs.push((
                "anthropic-beta",
                crate::relay::merge_beta(client_beta.as_deref(), crate::relay::ANTHROPIC_BETA),
            ));
        } else {
            hdrs.push(("Accept", "application/json".to_owned()));
            // The local hop is a pipe: the egress needs the client's flags to
            // merge, and it can't see them if we drop them here.
            if let Some(beta) = client_beta.clone() {
                hdrs.push(("anthropic-beta", beta));
            }
            if let Some((id, sec)) = cf {
                hdrs.push(("CF-Access-Client-Id", id));
                hdrs.push(("CF-Access-Client-Secret", sec));
            }
        }
        let sent = if is_post {
            let mut rb = agent.post(&url);
            for (k, v) in &hdrs {
                rb = rb.header(*k, v);
            }
            rb.send(&body[..])
        } else {
            let mut rb = agent.get(&url);
            for (k, v) in &hdrs {
                rb = rb.header(*k, v);
            }
            rb.call()
        };
        let mut resp = match sent {
            Ok(r) => r,
            Err(e) => {
                let _ = meta_tx.send(Err(format!("upstream: {e}")));
                return;
            }
        };
        let status = resp.status().as_u16();
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        if meta_tx.send(Ok((status, ctype))).is_err() {
            return;
        }
        let mut reader = resp.body_mut().as_reader();
        let mut buf = [0u8; 8192];
        loop {
            match std::io::Read::read(&mut reader, &mut buf) {
                Ok(0) | Err(_) => break, // EOF or upstream read error → end stream
                Ok(n) => {
                    if body_tx.blocking_send(Bytes::copy_from_slice(&buf[..n])).is_err() {
                        break; // client hung up
                    }
                }
            }
        }
    });

    let meta = match meta_rx.await {
        Ok(Ok(m)) => m,
        Ok(Err(e)) => return relay_status(502, &format!("relay: {e}")),
        Err(_) => return relay_status(502, "relay: forward task died"),
    };
    let stream = futures_util::stream::unfold(body_rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|b| (Ok::<_, std::convert::Infallible>(Frame::data(b)), rx))
    });
    let mut builder = Response::builder().status(meta.0);
    if let Some(ct) = meta.1 {
        builder = builder.header("content-type", ct);
    }
    builder
        .body(StreamBody::new(stream).boxed())
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new()).boxed()))
}

/// Pick the right hyper connection driver for the negotiated ALPN.
/// Called from both the plain (no ALPN, default to h1) and TLS
/// (ALPN-negotiated) listener paths.
async fn serve_connection<I>(
    io: I,
    h2: bool,
    state: Arc<Mutex<TabSnapshot>>,
    token: String,
    read_only: bool,
    from_loopback: bool,
) where
    I: hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
{
    let svc = service_fn(move |req| handle_hyper_request(req, state.clone(), token.clone(), read_only, from_loopback));
    if h2 {
        let _ = h2_conn::Builder::new(TokioExecutor::new())
            .serve_connection(io, svc)
            .await;
    } else {
        // `.with_upgrades()` is what makes hyper relinquish the
        // socket to whatever awaits `hyper::upgrade::on(req)` (us,
        // for the WS handshake in api_ws). Without it, hyper closes
        // the connection the instant the 101 response is written
        // — handshake succeeds at the HTTP layer, then the socket
        // dies before the WS frame loop can take over. The client
        // sees `close 1006 <empty>` right after `open`.
        let _ = h1_conn::Builder::new()
            .keep_alive(true)
            // Slow-loris guard: bound how long a client may take to
            // dribble in its request headers. Without it a connection
            // that sends one byte every few seconds ties up a task
            // indefinitely, and the accept loop spawns an unbounded
            // task per connection. WS upgrades complete their headers
            // well within this window before handing off the socket.
            // `header_read_timeout` requires a timer to be installed,
            // else hyper panics when it arms the deadline.
            .timer(TokioTimer::new())
            .header_read_timeout(HEADER_READ_TIMEOUT)
            .serve_connection(io, svc)
            .with_upgrades()
            .await;
    }
}

/// Poll the global `SHUTDOWN_REQUESTED` and trigger the supplied
/// `Notify` when it flips. Used by both listeners to break out of
/// their accept loops on SIGTERM so the runtime can return, the
/// listening socket can be dropped, and the next daemon instance
/// can rebind without "Address already in use".
async fn shutdown_watcher(notify: Arc<tokio::sync::Notify>) {
    use std::sync::atomic::Ordering;
    loop {
        if crate::SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
            notify.notify_waiters();
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

pub fn start_api_server(state: Arc<Mutex<TabSnapshot>>, token: String, read_only: bool, bind: String) {
    // Publish the master token onto the shared snapshot the auth gate
    // reads, BEFORE any connection is served, so it's live-swappable via
    // POST /master-token/reset without a restart.
    if let Ok(mut s) = state.lock() {
        s.master_token.clone_from(&token);
    }
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                error!("API: tokio runtime build failed: {e}");
                return;
            }
        };
        rt.block_on(async move {
            let listener = match TokioListener::bind(&bind).await {
                Ok(l) => {
                    info!("API: listening on {bind} (HTTP/1.1)");
                    if let Ok(addr) = l.local_addr() {
                        record_bound_url(addr.port());
                    }
                    l
                }
                Err(e) => {
                    error!("API: failed to bind {bind}: {e}");
                    return;
                }
            };
            let shutdown = Arc::new(tokio::sync::Notify::new());
            tokio::spawn(shutdown_watcher(shutdown.clone()));
            loop {
                tokio::select! {
                    res = listener.accept() => {
                        let Ok((stream, peer)) = res else { continue };
                        let loopback = peer.ip().is_loopback();
                        let state = state.clone();
                        let token = token.clone();
                        tokio::spawn(async move {
                            // Plain HTTP: no ALPN, HTTP/1.1 with
                            // keep-alive. HTTP/2 only over TLS.
                            serve_connection(TokioIo::new(stream), false, state, token, read_only, loopback).await;
                        });
                    }
                    () = shutdown.notified() => {
                        info!("API: SIGTERM received, closing :{bind} listener");
                        break;
                    }
                }
            }
            // Listener drops here, freeing the port for the next
            // process. In-flight connections finish on their own
            // tokio::spawn'd tasks before the runtime shuts down.
        });
    });
}

/// TLS listener — ALPN advertises `h2` and `http/1.1`, so modern
/// browsers negotiate HTTP/2 and we get multiplexing + persistent
/// connection for free over the share-link viewer.
///
/// `external_cert` is `Some((cert_path, key_path))` to serve a user-
/// supplied PEM cert + key (Cloudflare Origin, Let's Encrypt copy,
/// etc.) instead of the self-signed `tls.crt` in the state dir. Both
/// paths must be set; a half-configured pair is rejected at the call
/// site (in headless.rs / app.rs).
// `external_cert` + `client_ca` take owned `PathBuf`s rather than refs
// so the caller can fire-and-forget (this function spawns its own
// thread).
#[allow(clippy::needless_pass_by_value)]
pub fn start_api_server_tls(
    state: Arc<Mutex<TabSnapshot>>,
    token: String,
    read_only: bool,
    bind: String,
    external_cert: Option<(std::path::PathBuf, std::path::PathBuf)>,
    client_ca: Option<std::path::PathBuf>,
) {
    use rustls::ServerConfig;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use rustls::server::WebPkiClientVerifier;

    // Same as start_api_server: publish the master token onto the shared
    // snapshot before serving, so it's live-swappable.
    if let Ok(mut s) = state.lock() {
        s.master_token.clone_from(&token);
    }

    let ext_refs: Option<(&std::path::Path, &std::path::Path)> =
        external_cert.as_ref().map(|(c, k)| (c.as_path(), k.as_path()));
    let (cert_chain_der, key_der) = match load_or_generate_cert(ext_refs) {
        Ok(pair) => pair,
        Err(e) => {
            error!("API/TLS: cert provisioning failed: {e}");
            return;
        }
    };

    let cert_chain: Vec<CertificateDer<'static>> = cert_chain_der.into_iter().map(CertificateDer::from).collect();

    // Optional mutual-TLS: require a client cert chained to a PEM
    // bundle of trusted CAs. Used to lock the TLS endpoint behind
    // Cloudflare's Authenticated Origin Pull cert, so the origin
    // only accepts traffic that arrived via CF.
    let client_verifier = match &client_ca {
        Some(path) => match load_client_ca(path) {
            Ok(roots) => match WebPkiClientVerifier::builder(Arc::new(roots)).build() {
                Ok(v) => Some(v),
                Err(e) => {
                    error!("API/TLS: client-CA verifier build failed: {e}");
                    return;
                }
            },
            Err(e) => {
                error!("API/TLS: load client CA {}: {e}", path.display());
                return;
            }
        },
        None => None,
    };
    let builder = ServerConfig::builder();
    let builder = if let Some(v) = client_verifier {
        builder.with_client_cert_verifier(v)
    } else {
        builder.with_no_client_auth()
    };
    let key = match PrivateKeyDer::try_from(key_der) {
        Ok(k) => k,
        Err(e) => {
            error!("API/TLS: private key conversion failed: {e}");
            return;
        }
    };
    let mut cfg = match builder.with_single_cert(cert_chain, key) {
        Ok(c) => c,
        Err(e) => {
            error!("API/TLS: rustls config build failed: {e}");
            return;
        }
    };
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let cfg = Arc::new(cfg);

    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(rt) => rt,
            Err(e) => {
                error!("API/TLS: tokio runtime build failed: {e}");
                return;
            }
        };
        rt.block_on(async move {
            let listener = match TokioListener::bind(&bind).await {
                Ok(l) => {
                    info!("API: TLS listening on {bind} (HTTP/2 + HTTP/1.1 via ALPN)");
                    l
                }
                Err(e) => {
                    error!("API: failed to bind {bind}: {e}");
                    return;
                }
            };
            let acceptor = tokio_rustls::TlsAcceptor::from(cfg);
            let shutdown = Arc::new(tokio::sync::Notify::new());
            tokio::spawn(shutdown_watcher(shutdown.clone()));
            loop {
                tokio::select! {
                    res = listener.accept() => {
                        let Ok((stream, peer)) = res else { continue };
                        let loopback = peer.ip().is_loopback();
                        let acceptor = acceptor.clone();
                        let state = state.clone();
                        let token = token.clone();
                        tokio::spawn(async move {
                            let tls = match acceptor.accept(stream).await {
                                Ok(t) => t,
                                Err(e) => {
                                    debug!("API/TLS: handshake failed: {e}");
                                    return;
                                }
                            };
                            // After ALPN: pick h2 or h1 from the negotiated
                            // protocol so hyper uses the right framing.
                            let alpn = tls.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);
                            let is_h2 = alpn.as_deref() == Some(b"h2");
                            serve_connection(TokioIo::new(tls), is_h2, state, token, read_only, loopback).await;
                        });
                    }
                    () = shutdown.notified() => {
                        info!("API/TLS: SIGTERM received, closing :{bind} listener");
                        break;
                    }
                }
            }
        });
    });
}

/// Self-signed cert validity, kept under Chrome's 398-day cap for
/// publicly-trusted certs so cert hygiene matches current browser
/// expectations even though we're not a public CA.
const CERT_VALIDITY_DAYS: i64 = 365;
/// Regenerate when the cert's `not_after` is closer than this many
/// days from now. Gives any device that pinned the previous cert
/// (mobile, browser trust store) a 30-day window to re-pin before
/// the relay starts serving a different cert.
const CERT_RENEW_BEFORE_EXPIRY_DAYS: i64 = 30;

/// Check that we can write `path`. If the file exists, opens it
/// for writing without truncating (so a successful check leaves
/// the file alone). If the file doesn't exist, attempts to create
/// and immediately remove a sibling temp file to probe the parent
/// directory's write permission. Any failure bubbles up so we
/// surface "the cert is on a read-only mount" instead of letting
/// the relay run on a stale cert.
fn ensure_writable(path: &std::path::Path) -> std::io::Result<()> {
    if path.exists() {
        std::fs::OpenOptions::new().write(true).open(path)?;
        return Ok(());
    }
    let Some(parent) = path.parent() else {
        return Err(std::io::Error::other(format!(
            "no parent directory for {}",
            path.display()
        )));
    };
    let probe = parent.join(".write-probe");
    std::fs::write(&probe, b"")?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

/// Parse the cert's actual `not_after` and decide whether we're
/// within the renewal window. Source of truth is what the cert
/// itself says — not the file's mtime — so importing a cert from
/// another host works correctly. Returns true on any parse error
/// so a malformed cert gets replaced rather than silently kept.
fn cert_needs_renewal(crt_path: &std::path::Path) -> bool {
    let renewal_window = time::Duration::days(CERT_RENEW_BEFORE_EXPIRY_DAYS);
    let Ok(pem_bytes) = std::fs::read(crt_path) else {
        return true;
    };
    // rcgen 0.14 dropped `CertificateParams::from_ca_cert_pem`; use
    // x509-parser directly. Any failure to parse → renew (the file
    // is broken, regen will replace it).
    let Ok((_, pem)) = x509_parser::pem::parse_x509_pem(&pem_bytes) else {
        return true;
    };
    let Ok(cert) = pem.parse_x509() else {
        return true;
    };
    let Ok(not_after) = time::OffsetDateTime::from_unix_timestamp(cert.validity().not_after.timestamp()) else {
        return true;
    };
    let now = time::OffsetDateTime::now_utc();
    not_after - now < renewal_window
}

/// Parse a PEM bundle of CA certificates into a `RootCertStore` for
/// client-cert verification (mTLS / Cloudflare Authenticated Origin
/// Pulls). Each `-----BEGIN CERTIFICATE-----` block in the file is
/// added as a trust anchor.
fn load_client_ca(path: &std::path::Path) -> std::io::Result<rustls::RootCertStore> {
    let bytes = std::fs::read(path)?;
    let mut roots = rustls::RootCertStore::empty();
    let mut added = 0usize;
    for der in rustls_pemfile::certs(&mut bytes.as_slice()).filter_map(Result::ok) {
        if roots.add(der).is_ok() {
            added += 1;
        }
    }
    if added == 0 {
        return Err(std::io::Error::other(format!(
            "no CA cert added from {} (file empty or all certs rejected)",
            path.display()
        )));
    }
    info!("API/TLS: loaded {added} client-CA root(s) from {}", path.display());
    Ok(roots)
}

/// Load a user-supplied PEM cert + key pair (e.g. a Cloudflare
/// Origin certificate). Multi-cert PEM files are loaded as a chain
/// (leaf first, then intermediate(s)) so clients without the issuing
/// CA in their trust store can still build a path. Renewal is the
/// operator's responsibility — we never modify these files.
fn load_external_cert(
    crt_path: &std::path::Path,
    key_path: &std::path::Path,
) -> std::io::Result<(Vec<Vec<u8>>, Vec<u8>)> {
    let crt_pem = std::fs::read(crt_path)
        .map_err(|e| std::io::Error::other(format!("read TLS cert {}: {e}", crt_path.display())))?;
    let key_pem = std::fs::read(key_path)
        .map_err(|e| std::io::Error::other(format!("read TLS key {}: {e}", key_path.display())))?;
    let chain: Vec<Vec<u8>> = rustls_pemfile::certs(&mut crt_pem.as_slice())
        .filter_map(Result::ok)
        .map(|c| c.to_vec())
        .collect();
    if chain.is_empty() {
        return Err(std::io::Error::other(format!(
            "no PEM CERTIFICATE block in {}",
            crt_path.display()
        )));
    }
    let key_der = rustls_pemfile::private_key(&mut key_pem.as_slice())
        .map_err(|e| std::io::Error::other(format!("parse TLS key {}: {e}", key_path.display())))?
        .ok_or_else(|| std::io::Error::other(format!("no PEM PRIVATE KEY block in {}", key_path.display())))?
        .secret_der()
        .to_vec();
    Ok((chain, key_der))
}

/// Returns the chain (leaf first) + key. Falls back to a self-signed
/// cert in the state dir when `external` is `None`.
fn load_or_generate_cert(
    external: Option<(&std::path::Path, &std::path::Path)>,
) -> std::io::Result<(Vec<Vec<u8>>, Vec<u8>)> {
    if let Some((crt, key)) = external {
        info!(
            "API/TLS: loading user-supplied cert {} + key {}",
            crt.display(),
            key.display()
        );
        return load_external_cert(crt, key);
    }
    let dir = crate::platform::state_base_dir().join(crate::APP_DIR);
    std::fs::create_dir_all(&dir)?;
    let crt_path = dir.join("tls.crt");
    let key_path = dir.join("tls.key");

    if crt_path.exists() && key_path.exists() && !cert_needs_renewal(&crt_path) {
        let crt_pem = std::fs::read(&crt_path)?;
        let key_pem = std::fs::read(&key_path)?;
        let cert_der = rustls_pemfile::certs(&mut crt_pem.as_slice())
            .next()
            .and_then(Result::ok)
            .ok_or_else(|| std::io::Error::other("no cert in tls.crt"))?
            .to_vec();
        let key_der = rustls_pemfile::private_key(&mut key_pem.as_slice())?
            .ok_or_else(|| std::io::Error::other("no key in tls.key"))?
            .secret_der()
            .to_vec();
        return Ok((vec![cert_der], key_der));
    }
    if crt_path.exists() {
        info!(
            "API/TLS: cert within {CERT_RENEW_BEFORE_EXPIRY_DAYS} days of expiry (or unparseable), regenerating at {}",
            dir.display()
        );
    } else {
        info!("API/TLS: generating self-signed certificate at {}", dir.display());
    }

    // Bail loudly if we can't actually write the target files. A
    // half-finished regeneration would leave the relay either using
    // a stale cert (silently) or no cert at all (silently). Better
    // to fail fast so the user sees the permission problem and
    // decides what to do with the existing files.
    ensure_writable(&crt_path)?;
    ensure_writable(&key_path)?;

    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string(), local_ip()])
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.distinguished_name.push(rcgen::DnType::CommonName, "tab-atelier");
    // rcgen's defaults are `not_before = 1975-01-01` and
    // `not_after = 4096-01-01`. That's syntactically valid but
    // unusual — pin the window to (now, now + 365d), under Chrome's
    // 398-day cap. Renewal is handled at the call site above by
    // checking file mtime on each startup.
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now;
    params.not_after = now + time::Duration::days(CERT_VALIDITY_DAYS);
    let key_pair = rcgen::KeyPair::generate().map_err(|e| std::io::Error::other(e.to_string()))?;
    let cert = params
        .self_signed(&key_pair)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let crt_pem = cert.pem();
    let key_pem = key_pair.serialize_pem();
    std::fs::write(&crt_path, &crt_pem)?;
    // The TLS private key must never be world-readable — a local user
    // who reads it can impersonate / MITM the API's TLS listener. Match
    // the 0600 handling used for api.token. Create with O_EXCL + mode so
    // the key never exists on disk with looser perms, even briefly;
    // fall back to write+chmod if the file already exists.
    write_private_file(&key_path, key_pem.as_bytes())?;
    let cert_der = cert.der().to_vec();
    let key_der = key_pair.serialize_der();
    Ok((vec![cert_der], key_der))
}

/// Test-only fixture builders, shared with `api_ws`'s tests (hence
/// `pub(crate)` rather than living inside `mod tests`).
#[cfg(test)]
pub fn test_snapshot_tab(id: &str, name: &str) -> SnapshotTab {
    SnapshotTab {
        id: id.into(),
        name: name.into(),
        cwd: None,
        output: "".into(),
        output_crc: crate::crc32(b""),
        raw_output_crc: crate::crc32(b""),
        uptime_secs: 0.0,
        cursor: None,
        cols: 80,
        rows: 24,
        raw_output: "".into(),
        raw_cursor: None,
        share_token_rw: "".into(),
        share_token_ro: "".into(),
        link_secret: "test-link-secret".into(),
        locked: false,
        schedule: None,
        bg_color: "".into(),
        context: None,
        assignment: None,
        shell_pid: 0,
        agent_state: None,
        agent_session_id: None,
        agent_kind: None,
        agent_led: None,
        last_used_at: None,
        viewers: 0,
        pty_ring: None,
        net_disabled: false,
        connections: 0,
        tx_bytes: 0,
        tx_denied_bytes: 0,
        net_allow: crate::net_policy::AllowConfig::default(),
        dns_entries: Vec::new(),
        resident_memory_bytes: None,
        tokens: None,
        tab_env: std::collections::BTreeMap::new(),
        meta: std::collections::BTreeMap::new(),
        badge: None,
    }
}

/// Spawn the real API server on an ephemeral port over `state`, returning the
/// port once it is accepting. Test-only: it lets the CLI verb tests drive the
/// actual HTTP paths (`share_link`, `remote`, …) instead of mocking them.
#[cfg(test)]
pub fn spawn_test_server(state: &std::sync::Arc<std::sync::Mutex<TabSnapshot>>, read_only: bool) -> u16 {
    // Hand a pre-bound std listener to a fresh tokio runtime so the caller
    // knows the port without racing a rebind; the channel makes "accepting"
    // observable so a request can't beat the loop.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("addr").port();
    let token = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .master_token
        .clone();
    let s = state.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("from_std");
            let _ = ready_tx.send(());
            loop {
                let Ok((stream, peer)) = listener.accept().await else {
                    continue;
                };
                let loopback = peer.ip().is_loopback();
                let state = s.clone();
                let token = token.clone();
                tokio::spawn(async move {
                    serve_connection(TokioIo::new(stream), false, state, token, read_only, loopback).await;
                });
            }
        });
    });
    ready_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("server ready");
    port
}

#[cfg(test)]
pub fn test_snapshot(tabs: Vec<SnapshotTab>) -> TabSnapshot {
    TabSnapshot {
        tabs,
        active: 0,
        #[cfg(feature = "energy")]
        power: vec![],
        #[cfg(feature = "energy")]
        battery_percent: None,
        pending_closes: vec![],
        pending_activate: None,
        pending_input: vec![],
        pending_lock_changes: vec![],
        pending_net_changes: vec![],
        pending_net_allow_changes: vec![],
        pending_ssh_agent_changes: vec![],
        pending_bg_color_changes: vec![],
        pending_context_changes: vec![],
        pending_assignment_changes: vec![],
        pending_token_rotations: vec![],
        pending_share_mints: vec![],
        pending_schedule_changes: vec![],
        pending_new_tabs: std::collections::VecDeque::new(),
        pending_limit_changes: Vec::new(),
        pending_default_limits: None,
        pending_resizes: Vec::new(),
        pending_agent_only: None,
        pending_relay_mode: None,
        pending_env_changes: Vec::new(),
        pending_meta_changes: Vec::new(),
        pending_badge_changes: Vec::new(),
        pending_relay_config: None,
        pending_renames: vec![],
        pending_status_updates: vec![],
        cached_response: None,
        activity: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        activity_waker: std::sync::Arc::new((std::sync::Mutex::new(()), std::sync::Condvar::new())),
        generation: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        master_token: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpStream;

    /// The viewer's paste handler must leave TEXT paste alone.
    ///
    /// Pasting an image into the web viewer did nothing, because a clipboard
    /// screenshot carries no text for xterm's hidden textarea to receive.
    /// Uploading it to `inbox/` fixes that — but the tempting shape of the fix,
    /// handling every paste, would take text paste away from xterm and break
    /// the common case to fix the rare one. The early return on "no files" is
    /// the whole safety property, so it is what this pins.
    #[test]
    fn the_viewer_only_intercepts_a_paste_that_carries_files() {
        let js = MAIN_JS;
        let at = js
            .find("addEventListener(\"paste\"")
            .expect("the viewer no longer handles paste at all");
        let handler = &js[at..(at + 400).min(js.len())];
        assert!(
            handler.contains("clipboardData?.files"),
            "the paste handler must look at clipboardData.files"
        );
        // The bail-out has to come BEFORE preventDefault, or a text paste is
        // swallowed on its way to xterm.
        let bail = handler.find("if (!files.length) return");
        let prevent = handler.find("preventDefault");
        assert!(
            matches!((bail, prevent), (Some(b), Some(p)) if b < p),
            "a paste with no files must return before preventDefault, or plain text paste stops working:\n{handler}"
        );
    }

    /// Two pasted screenshots must not collide.
    ///
    /// Every clipboard image arrives called `image.png`, and `inbox/` is keyed
    /// by name, so uploading them verbatim means each paste overwrites the one
    /// before it — silently, since the upload itself succeeds.
    #[test]
    fn pasted_clipboard_images_get_a_unique_name() {
        assert!(
            MAIN_JS.contains("function pastedName"),
            "the generic-name rename is gone; pasted images will overwrite each other in inbox/"
        );
        assert!(
            MAIN_JS.contains("uploadFiles(files, { rename: true })"),
            "paste must ask for the rename — drag-drop deliberately does not"
        );
    }

    /// A `TabInfo` with every field at its empty/default so a test can
    /// override just the two consumption fields (issue #28, S1/S2).
    fn tab_info_fixture() -> TabInfo {
        TabInfo {
            index: 0,
            id: "t".into(),
            name: "n".into(),
            cwd: None,
            active: false,
            locked: false,
            lock_reason: None,
            schedule_rule: None,
            schedule_tz: None,
            preview: String::new(),
            uptime_secs: 0.0,
            #[cfg(feature = "energy")]
            cpu_percent: 0.0,
            #[cfg(feature = "energy")]
            watts: None,
            agent_state: None,
            agent_kind: None,
            led: None,
            last_used_at: None,
            agent_session_id: None,
            context: None,
            assignment: None,
            meta: std::collections::BTreeMap::new(),
            badge: None,
            output_crc: 0,
            output_len: 0,
            viewers: 0,
            net_disabled: false,
            connections: 0,
            tx_bytes: 0,
            tx_denied_bytes: 0,
            net_allow_presets: vec![],
            net_allow_domains: vec![],
            net_allow_cidrs: vec![],
            dns: vec![],
            resident_memory_bytes: None,
            tokens: None,
        }
    }

    #[test]
    fn tabinfo_omits_usage_fields_when_none() {
        let json = serde_json::to_string(&tab_info_fixture()).unwrap();
        assert!(!json.contains("resident_memory_bytes"), "{json}");
        assert!(!json.contains("\"tokens\""), "{json}");
    }

    #[test]
    fn tabinfo_emits_usage_fields_when_set() {
        let t = TabInfo {
            resident_memory_bytes: Some(4096),
            tokens: Some(crate::TokenUsage { input: 100, output: 50 }),
            ..tab_info_fixture()
        };
        let json = serde_json::to_string(&t).unwrap();
        assert!(json.contains("\"resident_memory_bytes\":4096"), "{json}");
        assert!(json.contains("\"tokens\":{\"input\":100,\"output\":50}"), "{json}");
    }

    #[test]
    fn sandbox_path_accepts_inbox_files() {
        let cwd = tempfile::tempdir().unwrap();
        let inbox = cwd.path().join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let file = inbox.join("ok.txt");
        std::fs::write(&file, b"hello").unwrap();
        let resolved = resolve_sandbox_path(cwd.path().to_str().unwrap(), "inbox/ok.txt").unwrap();
        assert_eq!(resolved, file.canonicalize().unwrap());
    }

    #[test]
    fn sandbox_path_accepts_outbox_files() {
        let cwd = tempfile::tempdir().unwrap();
        let outbox = cwd.path().join("outbox");
        std::fs::create_dir_all(&outbox).unwrap();
        std::fs::write(outbox.join("r.txt"), b"x").unwrap();
        assert!(resolve_sandbox_path(cwd.path().to_str().unwrap(), "outbox/r.txt").is_ok());
    }

    #[test]
    fn sandbox_path_rejects_dotdot_traversal() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join("inbox")).unwrap();
        let (status, _msg) = resolve_sandbox_path(cwd.path().to_str().unwrap(), "inbox/../../etc/passwd").unwrap_err();
        assert_eq!(status, 400);
    }

    #[test]
    fn sandbox_path_rejects_absolute() {
        let cwd = tempfile::tempdir().unwrap();
        let (status, _msg) = resolve_sandbox_path(cwd.path().to_str().unwrap(), "/etc/passwd").unwrap_err();
        assert_eq!(status, 400);
    }

    #[test]
    fn sandbox_path_rejects_non_sandbox_dir() {
        let cwd = tempfile::tempdir().unwrap();
        // Create a sibling dir + file that's INSIDE cwd but not in
        // `inbox/` or `outbox/` — the old code would have served
        // this; the sandbox check now refuses.
        let secrets = cwd.path().join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        std::fs::write(secrets.join("k"), b"top secret").unwrap();
        let (status, _msg) = resolve_sandbox_path(cwd.path().to_str().unwrap(), "secrets/k").unwrap_err();
        assert_eq!(status, 400);
    }

    #[test]
    fn sandbox_path_rejects_symlink_out_of_sandbox() {
        let cwd = tempfile::tempdir().unwrap();
        let inbox = cwd.path().join("inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        let target_outside = tempfile::tempdir().unwrap();
        std::fs::write(target_outside.path().join("secret"), b"nope").unwrap();
        // Symlink inbox/escape -> /tmp/.../secret
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target_outside.path().join("secret"), inbox.join("escape")).unwrap();
            let (status, _msg) = resolve_sandbox_path(cwd.path().to_str().unwrap(), "inbox/escape").unwrap_err();
            assert_eq!(status, 403);
        }
    }

    #[test]
    fn sandbox_path_rejects_empty_and_nul() {
        let cwd = tempfile::tempdir().unwrap();
        let dir = cwd.path().to_str().unwrap();
        assert_eq!(resolve_sandbox_path(dir, "").unwrap_err().0, 400);
        assert_eq!(resolve_sandbox_path(dir, "inbox/foo\0bar").unwrap_err().0, 400);
    }

    #[test]
    fn etag_is_the_crc32_in_hex() {
        assert_eq!(etag_for(b"hello"), format!("{:08x}", crate::crc32(b"hello")));
        assert_eq!(etag_for(b"").len(), 8, "zero-padded to a stable width");
    }

    #[test]
    fn h1_request_forces_a_consistent_content_length() {
        let mut headers = hyper::HeaderMap::new();
        headers.insert(hyper::header::HOST, "localhost".parse().unwrap());
        // A stale client-supplied length must NOT pass through.
        headers.insert(hyper::header::CONTENT_LENGTH, "9999".parse().unwrap());
        let buf = format_h1_request("POST", "/input", &headers, 5);
        let text = String::from_utf8(buf).unwrap();
        assert!(text.starts_with("POST /input HTTP/1.1\r\n"));
        assert!(text.contains("host: localhost\r\n"));
        assert!(text.ends_with("Content-Length: 5\r\n\r\n"));
        assert!(!text.contains("9999"), "client content-length dropped");
    }

    #[test]
    fn h1_response_parts_slice_the_body_by_content_length() {
        let raw = b"HTTP/1.1 201 Created\r\nContent-Type: text/plain\r\nContent-Length: 5\r\n\r\nhelloJUNK".to_vec();
        let (status, headers, body) = parse_h1_parts(raw);
        assert_eq!(status, 201);
        assert!(
            headers
                .iter()
                .any(|(n, v)| n.eq_ignore_ascii_case("content-type") && v == "text/plain")
        );
        assert_eq!(&body[..], b"hello", "clamped to Content-Length");
        // No Content-Length: the whole remainder is the body.
        let raw = b"HTTP/1.1 200 OK\r\nX-A: b\r\n\r\nrest".to_vec();
        let (status, _, body) = parse_h1_parts(raw);
        assert_eq!((status, &body[..]), (200, &b"rest"[..]));
        // Garbage: 500 with an empty body, never a panic.
        let (status, headers, body) = parse_h1_parts(b"not http at all".to_vec());
        assert_eq!(status, 500);
        assert!(headers.is_empty() && body.is_empty());
    }

    #[test]
    fn invalidate_tabs_bumps_generation_and_drops_cache() {
        let state = test_state();
        let mut s = state.lock().unwrap();
        s.cached_response = Some("body".into());
        let g0 = s.generation.load(std::sync::atomic::Ordering::Relaxed);
        s.invalidate_tabs();
        assert!(s.cached_response.is_none(), "/tabs cache dropped");
        let g1 = s.generation.load(std::sync::atomic::Ordering::Relaxed);
        drop(s);
        assert_eq!(g1, g0 + 1, "meta generation bumped");
    }

    /// The headless main loop parks on `activity_waker` with the
    /// `activity` counter as predicate; `touch()` must cut the park
    /// short (this is what lets the loop idle slowly while a viewer
    /// is connected without adding input latency).
    #[test]
    fn touch_wakes_a_parked_waiter() {
        let state = test_state();
        let (activity, waker) = {
            let s = state.lock().unwrap();
            (s.activity.clone(), s.activity_waker.clone())
        };
        let last_seen = activity.load(std::sync::atomic::Ordering::Relaxed);
        let t0 = std::time::Instant::now();
        let waiter = std::thread::spawn(move || {
            let guard = waker.0.lock().unwrap();
            if activity.load(std::sync::atomic::Ordering::Relaxed) == last_seen {
                let _ = waker.1.wait_timeout(guard, std::time::Duration::from_secs(5)).unwrap();
            }
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        state.lock().unwrap().touch();
        waiter.join().unwrap();
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(5),
            "woken by touch(), not by the timeout"
        );
    }

    fn test_state() -> Arc<Mutex<TabSnapshot>> {
        let mut a = super::test_snapshot_tab("tab-a", "shell");
        a.cwd = Some("/home/user".into());
        a.output = "$ ls\nfoo bar baz".into();
        a.output_crc = crate::crc32(b"$ ls\nfoo bar baz");
        let b = super::test_snapshot_tab("tab-b", "build");
        Arc::new(Mutex::new(super::test_snapshot(vec![a, b])))
    }

    fn spawn_server() -> (u16, Arc<Mutex<TabSnapshot>>, String) {
        spawn_server_with_read_only(false)
    }

    fn spawn_server_with_read_only(read_only: bool) -> (u16, Arc<Mutex<TabSnapshot>>, String) {
        let state = test_state();
        let token = "test-secret-token".to_string();
        // Auth validates against the snapshot's master_token (live-swappable).
        state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .master_token = token.clone();
        let port = super::spawn_test_server(&state, read_only);
        (port, state, token)
    }

    /// Pop the next queued creation, waiting for the API handler to enqueue it.
    ///
    /// Used by tests that stand in for the GUI/headless owner: every
    /// `POST /tabs` parks on its reply channel, so the test must take the
    /// entry and send the answer before the HTTP request can return.
    fn take_pending_creation(state: &Arc<Mutex<TabSnapshot>>) -> super::PendingNewTab {
        loop {
            {
                let mut snapshot = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(pending) = snapshot.pending_new_tabs.pop_front() {
                    return pending;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Inject `Connection: close` into a raw HTTP/1.1 request so
    /// hyper closes the socket after the response — otherwise the
    /// keep-alive default leaves `read_to_end` blocked forever.
    fn add_close_header(req: &str) -> String {
        if req.to_ascii_lowercase().contains("connection:") {
            return req.to_string();
        }
        // Insert just before the empty line that ends the headers.
        if let Some(idx) = req.find("\r\n\r\n") {
            let mut out = String::with_capacity(req.len() + 18);
            out.push_str(&req[..idx]);
            out.push_str("\r\nConnection: close");
            out.push_str(&req[idx..]);
            return out;
        }
        req.to_string()
    }

    /// The header block of a response, as text. Safe on a binary body.
    fn head_of(resp: &[u8]) -> String {
        let end = resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map_or(resp.len(), |i| i + 4);
        String::from_utf8_lossy(&resp[..end]).into_owned()
    }

    fn request(port: u16, req: &str) -> String {
        // Send via raw TCP. `Connection: close` in the request makes
        // hyper close after responding — we read until EOF. We
        // deliberately do NOT half-close from the client side
        // (`shutdown(Write)`) because hyper interprets a premature
        // read-side EOF as the client giving up and aborts before
        // writing the response.
        let req = add_close_header(req);
        let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        stream.write_all(req.as_bytes()).unwrap();
        let mut buf = String::new();
        let _ = stream.read_to_string(&mut buf);
        buf
    }

    /// A file that holds a credential must never be readable by anyone else.
    ///
    /// Nothing asserted this before, which is how the master token came to be written
    /// with a plain `write` (umask default, 0644) and chmod'd afterwards with the result
    /// discarded — briefly world-readable on every regeneration, and permanently so when
    /// the chmod failed. `O_EXCL` + `mode(0o600)` means the bytes never exist under any
    /// other mode, so it is the mode *after a write* that is checked here.
    #[cfg(unix)]
    #[test]
    fn a_credential_file_is_never_readable_by_anyone_but_its_owner() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::TempDir::new().expect("temp dir");
        let path = dir.path().join("api.token");
        super::write_private_file(&path, b"a-secret").expect("write");

        let mode = std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the token file is {mode:o}, not 0600");
        // And the content survived — a chmod that truncated the file would pass a
        // permissions check while destroying the token it protects.
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "a-secret");
    }

    /// Re-writing an existing token file must not leave the *old* mode in place.
    ///
    /// `O_EXCL` fails on an existing path, so `write_private_file` has to remove it
    /// first; if that removal were ever dropped, the second write would either fail or
    /// reuse a file whose mode nobody set — which is the same hole in a different shape.
    #[cfg(unix)]
    #[test]
    fn rewriting_a_credential_file_keeps_it_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::TempDir::new().expect("temp dir");
        let path = dir.path().join("api.token");
        std::fs::write(&path, b"old").expect("seed");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("loosen");

        super::write_private_file(&path, b"new-secret").expect("rewrite");

        let mode = std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the rewritten token file is {mode:o}, not 0600");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "new-secret");
    }

    /// POST a JSON body, with the length computed rather than counted.
    ///
    /// Every hand-written `Content-Length` in a test is one more chance to be a byte out, and a
    /// request one byte short does not fail loudly — the server waits for a byte that never comes
    /// and the connection closes with an empty response, which surfaces as an `unwrap` on `None`
    /// far from the cause. That happened twice while writing these tests.
    fn post_json(port: u16, token: &str, path: &str, body: &str) -> String {
        request(
            port,
            &format!(
                "POST {path} HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        )
    }

    /// Share-link paths for a tab, minted through the public API.
    fn share_paths(port: u16, master_token: &str, key: &str) -> (String, String) {
        let response = post_json(port, master_token, &format!("/tabs/by-id/{key}/share"), "{}");
        assert_eq!(status_code(&response), 200, "share endpoint failed: {response}");
        let json: serde_json::Value = serde_json::from_str(body(&response)).expect("share json");
        (
            json["rw_path"].as_str().expect("rw_path").to_owned(),
            json["ro_path"].as_str().expect("ro_path").to_owned(),
        )
    }

    fn query_param(url: &str, name: &str) -> Option<String> {
        let (_, query) = url.split_once('?')?;
        query.split('&').find_map(|pair| {
            pair.split_once('=')
                .filter(|(key, _)| *key == name)
                .map(|(_, value)| value.to_owned())
        })
    }

    fn status_code(response: &str) -> u16 {
        response
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap()
    }

    fn body(response: &str) -> &str {
        response.split("\r\n\r\n").nth(1).unwrap_or("")
    }

    /// Serialize the relay tests — they mutate process-global relay config
    /// (egress flag, target, upstream), so they can't run concurrently.
    static RELAY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Read an HTTP request head (until CRLFCRLF) from a mock-server socket.
    fn read_head(sock: &mut std::net::TcpStream) -> String {
        use std::io::Read;
        sock.set_read_timeout(Some(std::time::Duration::from_secs(2))).ok();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        while let Ok(n) = sock.read(&mut tmp) {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// The egress role is retired here, and says where it went.
    ///
    /// The forwarding it used to do — inject the host's Claude OAuth token and
    /// stream the SSE back — now lives in the `tab-atelier-proxy` crate, whose
    /// `tests/forwarding.rs` covers it end to end against a mock Anthropic,
    /// plus the thing this crate never could: that ONE caller's key can be
    /// revoked without touching anyone else's.
    ///
    /// What is checked here is that the retirement is loud. A relay that
    /// silently stopped injecting a credential would answer 401s from upstream
    /// and look like an Anthropic outage.
    #[test]
    fn the_egress_role_points_at_the_proxy_package_instead_of_half_working() {
        let _guard = RELAY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::set_relay_egress(true);
        let (port, _state, _master) = spawn_server();
        let token = crate::relay_token();
        let payload = "{}";
        let resp = request(
            port,
            &format!(
                "POST /relay/anthropic/v1/messages HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ),
        );
        crate::set_relay_egress(false);

        assert_eq!(status_code(&resp), 502, "resp: {resp}");
        assert!(
            resp.contains("tab-atelier-proxy"),
            "the error must name the package that replaced this role: {resp}"
        );
        assert!(
            resp.contains("docs/proxy.md"),
            "and where to read about the migration: {resp}"
        );
    }

    /// End-to-end: a client POST through the LOCAL relay is forwarded to the
    #[test]
    fn the_relay_route_takes_the_relay_token_not_just_the_master() {
        let _guard = RELAY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (port, _state, master) = spawn_server();
        let relay = crate::relay_token();
        assert_ne!(relay, master, "the relay credential is its own token");

        let payload = r#"{"model":"m","max_tokens":1,"messages":[]}"#;
        let call = |key: &str| {
            request(
                port,
                &format!(
                    "POST /relay/anthropic/v1/messages HTTP/1.1\r\nHost: x\r\nx-api-key: {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                    payload.len(),
                ),
            )
        };
        // A token that is neither is refused — the route is not open.
        assert_eq!(status_code(&call("not-a-token")), 401);
        assert_eq!(status_code(&call("")), 401);
        // The relay token authenticates. No relay target is configured here,
        // so it gets as far as the forward attempt and fails there — what
        // matters is that it is NOT 401.
        assert_ne!(status_code(&call(&relay)), 401, "relay token authenticates");
        // The master token is NOT a second way in: it administers every tab,
        // and the point of the split is that the relay credential can't.
        assert_eq!(status_code(&call(&master)), 401, "master is not a relay credential");
    }

    #[test]
    fn the_tab_listing_carries_the_output_crc() {
        // One request tells a poller which tabs moved. Without it `brain`
        // re-fetched every tab's whole grid each tick just to discover that
        // nothing had — ~1.4 MiB per sweep on a 63-tab fleet.
        let (port, state, token) = spawn_server();
        let resp = request(
            port,
            &format!("GET /tabs HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let listing = body(&resp);
        let parsed: serde_json::Value = serde_json::from_str(listing).expect("json");
        let tab = &parsed["tabs"][0];
        let crc = tab["output_crc"].as_u64().expect("output_crc present");
        let len = tab["output_len"].as_u64().expect("output_len present");
        assert!(len > 0, "the fixture tab has output");
        // It matches what /output reports, so a client can move between the
        // two without re-deriving anything.
        let out = request(
            port,
            &format!("GET /tabs/0/output HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert!(
            out.to_lowercase().contains(&format!("x-output-crc: {crc:08x}")),
            "listing CRC must equal the /output header: {crc:08x}"
        );
        // And it tracks the content: change the output, the CRC changes.
        // Set both forms: the listing mirrors /output, which prefers
        // `raw_output` when the tab has one.
        let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let fresh = "something else entirely";
        s.tabs[0].output = fresh.into();
        s.tabs[0].output_crc = crate::crc32(fresh.as_bytes());
        s.tabs[0].raw_output = fresh.into();
        s.tabs[0].raw_output_crc = crate::crc32(fresh.as_bytes());
        // `/tabs` serves `cached_response` when set; the owner clears it on
        // every snapshot rebuild, so a test mutating the snapshot must too.
        s.cached_response = None;
        drop(s);
        let resp = request(
            port,
            &format!("GET /tabs HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let listing = body(&resp);
        let parsed: serde_json::Value = serde_json::from_str(listing).expect("json");
        assert_ne!(
            parsed["tabs"][0]["output_crc"].as_u64(),
            Some(crc),
            "CRC follows the content"
        );
    }

    #[test]
    fn the_sidecar_token_is_scoped_to_what_a_sidecar_does() {
        // A peer driving tabs here gets a credential for exactly that. Handing
        // it the master token instead would also grant credential rotation,
        // the log ring, relay config and the env — permanently and invisibly.
        let allowed = [
            ("GET", "/tabs"),
            ("POST", "/tabs"),
            ("DELETE", "/tabs/2"),
            ("GET", "/tabs/by-id/tab-a/output"),
            ("GET", "/tabs/2/output"),
            ("POST", "/tabs/by-id/tab-a/input"),
            ("POST", "/tabs/by-id/tab-a/rename"),
            ("POST", "/tabs/2/activate"),
            ("POST", "/tabs/by-id/tab-a/files"),
            ("GET", "/tabs/by-id/tab-a/outbox"),
            ("GET", "/tabs/by-id/tab-a/outbox/report.md"),
            // Gossip: a peer daemon exchanges blackboard entries with us. Safe
            // to expose because the merge is a set union — a peer can add
            // entries but cannot remove, rewrite or reorder ours.
            ("GET", "/blackboard"),
            ("POST", "/blackboard"),
        ];
        for (m, p) in allowed {
            assert!(sidecar_route(m, p), "{m} {p} is part of driving a tab");
        }
        let refused = [
            // Leases are host-local mutual exclusion: honouring a remote's
            // claim would mean trusting its clock, so a sidecar cannot take
            // one out on this host.
            ("GET", "/claims"),
            ("POST", "/claims"),
            ("POST", "/claims/release"),
            ("POST", "/master-token/reset"),
            ("POST", "/tabs/rotate-tokens"),
            ("GET", "/logs"),
            ("GET", "/env"),
            ("POST", "/env"),
            ("GET", "/tabs/by-id/tab-a/env"),
            ("POST", "/relay-mode"),
            ("GET", "/relay-config"),
            ("POST", "/relay-config"),
            ("POST", "/tabs/by-id/tab-a/ssh-agent"),
            ("POST", "/tabs/by-id/tab-a/net-allow"),
            ("POST", "/tabs/by-id/tab-a/limits"),
            ("POST", "/tabs/by-id/tab-a/meta"),
            ("GET", "/preferences"),
            ("DELETE", "/tabs/by-id/tab-a/output"),
            ("POST", "/tabs/by-id/tab-a/output"),
        ];
        for (m, p) in refused {
            assert!(!sidecar_route(m, p), "{m} {p} must stay master-only");
        }
    }

    #[test]
    fn an_assignment_is_parsed_and_reflected_on_the_tab_list() {
        // The whole point of the field: a caller sets `build/api` and the dashboard's next poll
        // reads a band with a role in it, not a string it has to split itself.
        let (port, state, master) = spawn_server();
        let response = post_json(
            port,
            &master,
            "/tabs/by-id/tab-a/assignment",
            r#"{"assignment":"build/api"}"#,
        );
        assert_eq!(status_code(&response), 200);
        let parsed: serde_json::Value = serde_json::from_str(body(&response)).expect("json");
        assert_eq!(parsed["assignment"]["phase"], "build");
        assert_eq!(parsed["assignment"]["role"], "api");
        // Reflected on the snapshot at once, so the next `/tabs` poll already carries it…
        let reflected = {
            let snap = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            snap.tabs[0].assignment.clone()
        };
        assert_eq!(
            reflected.as_ref().map(ToString::to_string).as_deref(),
            Some("build/api")
        );
        // …and the `/tabs` projection renders it as the same object.
        let listed = request(
            port,
            &format!("GET /tabs HTTP/1.1\r\nAuthorization: Bearer {master}\r\n\r\n"),
        );
        let listed: serde_json::Value = serde_json::from_str(body(&listed)).expect("json");
        assert_eq!(listed["tabs"][0]["assignment"]["phase"], "build");
    }

    #[test]
    fn clearing_an_assignment_omits_it_from_the_tabs_list() {
        // `null` on the wire, and absent from the projection — a dashboard groups that as
        // `unassigned`, and an empty string would be a band named "".
        let (port, state, master) = spawn_server();
        post_json(
            port,
            &master,
            "/tabs/by-id/tab-a/assignment",
            r#"{"assignment":"review/pr"}"#,
        );
        // An empty body clears, which is what `set-assignment --clear` sends.
        let cleared = post_json(port, &master, "/tabs/by-id/tab-a/assignment", "");
        assert_eq!(status_code(&cleared), 200);
        assert!(
            cleared.contains("\"assignment\":null"),
            "the answer says it was cleared: {}",
            body(&cleared)
        );
        let reflect = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).tabs[0]
            .assignment
            .clone();
        assert!(reflect.is_none(), "the snapshot forgot it");
    }

    #[test]
    fn a_phase_with_no_role_is_still_a_band() {
        // `build/` is a phase nobody is named in. The dashboard has to show it as build, and the
        // echo must not invent a role.
        let (port, _state, master) = spawn_server();
        let response = post_json(
            port,
            &master,
            "/tabs/by-id/tab-a/assignment",
            r#"{"assignment":"build/"}"#,
        );
        assert_eq!(status_code(&response), 200);
        let parsed: serde_json::Value = serde_json::from_str(body(&response)).expect("json");
        assert_eq!(parsed["assignment"]["phase"], "build");
        assert_eq!(parsed["assignment"]["role"], "");
    }

    #[test]
    fn an_assignment_on_an_unknown_tab_is_a_404_not_a_silent_no_op() {
        let (port, _state, master) = spawn_server();
        let response = post_json(
            port,
            &master,
            "/tabs/by-id/no-such/assignment",
            r#"{"assignment":"build/api"}"#,
        );
        assert_eq!(status_code(&response), 404);
    }

    #[test]
    fn a_sidecar_peer_authenticates_with_the_remote_token() {
        let (port, _state, master) = spawn_server();
        let remote = crate::remote_token();
        assert_ne!(remote, master, "the sidecar credential is its own token");
        let get = |path: &str, token: &str| {
            request(
                port,
                &format!("GET {path} HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
            )
        };
        // In scope: it can mirror the fleet.
        assert_eq!(status_code(&get("/tabs", &remote)), 200);
        assert_eq!(status_code(&get("/tabs/by-id/tab-a/output", &remote)), 200);
        // Out of scope: the same token buys nothing else.
        assert_eq!(status_code(&get("/env", &remote)), 401, "env stays master-only");
        // The master still does everything, and a wrong token still nothing.
        assert_eq!(status_code(&get("/env", &master)), 200);
        assert_eq!(status_code(&get("/tabs", "nope")), 401);
    }

    #[test]
    fn a_migrated_reply_renders_the_same_status_and_body_as_the_legacy_writer() {
        // The whole migration rests on this: a module moved to `-api` must be
        // indistinguishable to a client from one that has not moved yet, or the
        // modules could only move in one unbuildable commit.
        let legacy = {
            let mut out = Vec::new();
            super::respond_json(&mut out, 200, r#"{"queued":"meta"}"#);
            String::from_utf8(out).expect("ascii")
        };
        let migrated = {
            let mut out = Vec::new();
            super::write_reply(&mut out, tab_atelier_api::json(200, r#"{"queued":"meta"}"#));
            String::from_utf8(out).expect("ascii")
        };
        let status_line = |s: &str| s.lines().next().unwrap_or_default().to_owned();
        assert_eq!(status_line(&legacy), status_line(&migrated));
        assert_eq!(body(&legacy), body(&migrated));
        // Header *names* are case-insensitive on the wire, so the strings are not
        // compared; the presence of the type and the length is what a client
        // depends on.
        for head in [&legacy, &migrated] {
            let lower = head.to_ascii_lowercase();
            assert!(lower.contains("content-type: application/json"), "{head}");
            assert!(lower.contains("content-length: 17"), "{head}");
        }
    }

    #[test]
    fn a_migrated_304_carries_no_body_and_no_content_length() {
        // A 304 forbids a body. Sending `Content-Length: 0` invites a client to
        // look for one, and sending a length at all contradicts the status.
        let mut out = Vec::new();
        super::write_reply(&mut out, tab_atelier_api::Reply::empty(304));
        let text = String::from_utf8(out).expect("ascii");
        assert!(status_code(&text) == 304);
        assert_eq!(body(&text), "", "a 304 has no body");
        assert!(
            !text.to_ascii_lowercase().contains("content-length"),
            "a 304 carries no length: {text}"
        );
    }

    #[test]
    fn the_migrated_meta_route_still_answers_what_it_promised() {
        // The route moved from a raw writer to `Request`/`Reply`; the contract
        // it offers a client did not move with it.
        let (port, state, master) = spawn_server();
        let response = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/meta HTTP/1.1\r\nAuthorization: Bearer {master}\r\nContent-Type: application/json\r\nContent-Length: 28\r\n\r\n{{\"key\":\"role\",\"value\":\"rev\"}}"
            ),
        );
        assert_eq!(status_code(&response), 200);
        assert_eq!(body(&response), r#"{"queued":"meta"}"#);
        let queued = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_meta_changes
            .clone();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].key, "role");
        assert_eq!(queued[0].value.as_deref(), Some("rev"));
    }

    #[test]
    fn a_migrated_refusal_keeps_the_problem_shape_and_its_status() {
        // The refusal path moved too: a `Failure` must still look like every
        // other error this API produces — `{"error": …}` — and keep its code.
        let (port, _state, master) = spawn_server();
        let response = request(
            port,
            &format!(
                "POST /tabs/by-id/no-such-tab/meta HTTP/1.1\r\nAuthorization: Bearer {master}\r\nContent-Length: 28\r\n\r\n{{\"key\":\"role\",\"value\":\"rev\"}}"
            ),
        );
        assert_eq!(status_code(&response), 404);
        let parsed: serde_json::Value = serde_json::from_str(body(&response)).expect("json");
        assert_eq!(parsed["error"], "tab not found");
    }

    #[test]
    fn either_header_carries_the_relay_token_in_either_role() {
        // The header used to depend on the role: Bearer on an egress instance,
        // x-api-key on a local hop. A claude pointed straight at an egress box
        // sends x-api-key — its native header — and got a 401 that had nothing
        // to do with its token being right. Same for the README smoke test.
        let _guard = RELAY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (port, _state, _master) = spawn_server();
        let relay = crate::relay_token();
        let payload = "{}";
        let call = |header: String| {
            request(
                port,
                &format!(
                    "POST /relay/anthropic/v1/messages HTTP/1.1\r\nHost: x\r\n{header}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                    payload.len(),
                ),
            )
        };
        for egress in [false, true] {
            crate::set_relay_egress(egress);
            for header in [
                format!("x-api-key: {relay}\r\n"),
                format!("Authorization: Bearer {relay}\r\n"),
            ] {
                let resp = call(header.clone());
                assert_ne!(
                    status_code(&resp),
                    401,
                    "egress={egress} must accept {}",
                    header.split(':').next().unwrap_or(""),
                );
            }
            // A wrong credential is still refused in both roles.
            assert_eq!(status_code(&call("x-api-key: nope\r\n".into())), 401);
        }
        crate::set_relay_egress(false);
    }

    #[test]
    fn a_relay_401_says_which_hop_and_why() {
        // Two machines and three tokens are involved, so "unauthorized" alone
        // leaves an operator with no idea which side rejected what.
        let _guard = RELAY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (port, _state, master) = spawn_server();
        let payload = "{}";
        let call = |header: &str| {
            request(
                port,
                &format!(
                    "POST /relay/anthropic/v1/messages HTTP/1.1\r\nHost: x\r\n{header}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                    payload.len(),
                ),
            )
        };
        // Presenting the master token is the likely mistake — older builds
        // wanted exactly that here — so the body names it rather than leaving
        // the operator to guess.
        let resp = call(&format!("x-api-key: {master}\r\n"));
        assert_eq!(status_code(&resp), 401);
        assert!(resp.contains("MASTER"), "names the mistake: {resp}");
        // No credential at all reads differently from a wrong one.
        let resp = call("");
        assert_eq!(status_code(&resp), 401);
        assert!(resp.contains("no credential"), "{resp}");
        // A wrong value says so without echoing it back.
        let resp = call("x-api-key: some-other-token\r\n");
        assert_eq!(status_code(&resp), 401);
        assert!(resp.contains("did not match"), "{resp}");
        assert!(!resp.contains("some-other-token"), "never echo the credential: {resp}");
        // Every message names the hop, since the two ends fail differently.
        assert!(resp.contains("local hop"), "{resp}");
    }

    /// The one lock every board-redirecting test shares (defined in
    /// `cli::team`), so the API tests cannot race the CLI ones.
    use crate::cli::team::BOARD_TEST_LOCK;

    #[test]
    fn a_missing_or_unwritable_cert_path_is_reported_before_the_server_starts() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("new.pem");
        // A path that does not exist yet is fine — we are about to create it.
        super::ensure_writable(&ok).expect("a fresh path is writable");
        std::fs::write(&ok, b"x").unwrap();
        super::ensure_writable(&ok).expect("an existing writable file is fine");
        // A directory where a file should be must fail HERE, not halfway
        // through writing a certificate.
        let as_dir = dir.path().join("adir");
        std::fs::create_dir(&as_dir).unwrap();
        assert!(super::ensure_writable(&as_dir).is_err());
        // A path whose parent does not exist cannot be created either.
        assert!(super::ensure_writable(&dir.path().join("no/such/dir/f.pem")).is_err());
    }

    #[test]
    fn an_external_cert_pair_is_loaded_or_refused_with_a_reason() {
        let dir = tempfile::tempdir().unwrap();
        let crt = dir.path().join("server.crt");
        let key = dir.path().join("server.key");
        // Nothing there at all.
        assert!(super::load_external_cert(&crt, &key).is_err());
        // Real, self-consistent PEM: generate one the same way the daemon
        // does, so the test proves the loader accepts what we emit.
        let generated = super::load_or_generate_cert(None).expect("self-signed");
        let (chain, der_key) = generated;
        assert!(!chain.is_empty(), "a generated chain must contain the leaf");
        assert!(!der_key.is_empty());

        // Garbage in the files is refused rather than half-loaded into a
        // server that then fails every handshake.
        std::fs::write(&crt, b"not a certificate").unwrap();
        std::fs::write(&key, b"not a key").unwrap();
        assert!(super::load_external_cert(&crt, &key).is_err());
        // A cert with no key is equally useless.
        std::fs::write(&crt, b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n").unwrap();
        std::fs::write(&key, b"").unwrap();
        assert!(super::load_external_cert(&crt, &key).is_err());
    }

    #[test]
    fn a_client_ca_bundle_needs_at_least_one_usable_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        // Empty or junk bundles must be an error: silently trusting nobody
        // would present as "every client is rejected" much later.
        std::fs::write(&ca, b"").unwrap();
        assert!(super::load_client_ca(&ca).is_err());
        std::fs::write(&ca, b"garbage\n").unwrap();
        assert!(super::load_client_ca(&ca).is_err());
        assert!(super::load_client_ca(&dir.path().join("absent.pem")).is_err());
    }

    #[test]
    fn schedule_headers_describe_the_lock_without_breaking_the_response() {
        let schedule = crate::schedule::TabSchedule {
            rule: "Mo-Fr 09:00-18:00".into(),
            tz: "Europe/Paris".into(),
        };
        let headers = super::output::schedule_headers(&schedule);
        // A viewer shows the reason and the next change, so both have to be
        // present…
        assert!(headers.iter().any(|(n, _)| *n == "X-Tab-Schedule-Rule"), "{headers:?}");
        assert!(headers.iter().any(|(n, _)| *n == "X-Tab-Schedule-Next"), "{headers:?}");
        // …and no value may carry a line break, which would end the header and
        // start one of the client's choosing.
        for (name, value) in &headers {
            assert!(!value.contains('\r'), "{name} carries a CR: {value:?}");
            assert!(!value.contains('\n'), "{name} carries an LF: {value:?}");
        }
    }

    #[test]
    fn a_hostile_schedule_rule_cannot_inject_a_header() {
        // `rule` is whatever an operator typed on the command line, and it
        // reaches a header verbatim in most cases — so the encoding is the only
        // thing standing between a typo and a response-splitting bug.
        let schedule = crate::schedule::TabSchedule {
            rule: "Mo-Fr 09:00-18:00\r\nX-Injected: yes".into(),
            tz: "Europe/Paris".into(),
        };
        for (name, value) in super::output::schedule_headers(&schedule) {
            assert!(!value.contains('\r'), "{name}: {value:?}");
            assert!(!value.contains('\n'), "{name}: {value:?}");
        }
    }

    #[test]
    fn assets_revalidate_with_304_and_vary_per_encoding() {
        let (port, _state, _token) = spawn_server();
        // Assets are public: a viewer in a fresh browser must be able to load
        // the JS before it has a token.
        let get = |extra: &str| request(port, &format!("GET /assets/main.js HTTP/1.1\r\nHost: x\r\n{extra}\r\n"));
        let first = get("");
        assert_eq!(status_code(&first), 200, "RESP: {first}");
        let low = first.to_ascii_lowercase();
        // Long-lived + immutable is what lets a warm app skip the request
        // entirely between tab opens.
        assert!(
            low.contains("cache-control: public, max-age=31536000, immutable"),
            "{first}"
        );
        // And Vary, because the gzip and identity bodies are different bytes:
        // without it a shared cache can hand a stored gzip response to a
        // client that never asked for one.
        assert!(low.contains("vary: accept-encoding"), "{first}");

        // The ETag it just gave us must produce a 304, which is the whole
        // point on a mobile client reopening tab after tab.
        let etag = first
            .split("\r\n")
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .starts_with("etag:")
                    .then(|| l.split_once(':').map(|(_, v)| v.trim().to_owned()).unwrap_or_default())
            })
            .unwrap_or_default();
        assert!(!etag.is_empty(), "no ETag on the identity response: {first}");
        let again = get(&format!("If-None-Match: {etag}\r\n"));
        assert_eq!(status_code(&again), 304, "{again}");
        assert!(again.to_ascii_lowercase().contains("vary: accept-encoding"), "{again}");

        // The gzip representation gets its OWN tag, so an identity copy can
        // never be revalidated into a gzip body (or the reverse).
        let gz = head_of(&request_bytes(
            port,
            "GET /assets/main.js HTTP/1.1\r\nHost: x\r\nAccept-Encoding: gzip\r\n\r\n",
        ));
        let gz_etag = gz
            .split("\r\n")
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .starts_with("etag:")
                    .then(|| l.split_once(':').map(|(_, v)| v.trim().to_owned()).unwrap_or_default())
            })
            .unwrap_or_default();
        assert!(!gz_etag.is_empty(), "no ETag on the gzip response: {gz}");
        assert_ne!(gz_etag, etag, "gzip and identity must not share an ETag");
        // Cross-representation revalidation must NOT 304.
        assert_eq!(status_code(&get(&format!("If-None-Match: {gz_etag}\r\n"))), 200);
    }

    #[test]
    fn an_outbox_symlinked_out_of_the_cwd_lists_nothing() {
        // Found by the security pass: `read_dir` follows a symlink given as
        // the path, so `outbox -> /` (which anything running in the tab can
        // create) turned the listing into a filesystem browser for anyone with
        // a read-only share token. Downloads were never exposed —
        // `resolve_sandbox_path` canonicalises — but every name, size and
        // mtime on the host was.
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(elsewhere.path().join("secret.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), dir.path().join("outbox")).unwrap();

        let mut tab = test_snapshot_tab("tab-a", "shell");
        tab.cwd = Some(dir.path().to_string_lossy().into_owned().into());
        let state = std::sync::Arc::new(std::sync::Mutex::new(test_snapshot(vec![tab])));
        state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .master_token = "test-secret-token".into();
        let port = spawn_test_server(&state, false);
        let listing = request(
            port,
            "GET /tabs/by-id/tab-a/outbox HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer test-secret-token\r\n\r\n",
        );
        assert_eq!(status_code(&listing), 200, "{listing}");
        assert!(!listing.contains("secret.txt"), "listed through the symlink: {listing}");
        assert!(listing.contains("\"files\":[]"), "{listing}");

        // A real directory in the right place still lists.
        std::fs::remove_file(dir.path().join("outbox")).unwrap();
        std::fs::create_dir(dir.path().join("outbox")).unwrap();
        std::fs::write(dir.path().join("outbox").join("report.md"), b"y").unwrap();
        let ok = request(
            port,
            "GET /tabs/by-id/tab-a/outbox HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer test-secret-token\r\n\r\n",
        );
        assert!(ok.contains("report.md"), "a real outbox must still list: {ok}");
    }

    #[test]
    fn an_outbox_download_is_named_by_its_url_not_by_a_query_parameter() {
        // The bug: the viewer linked to `…/files?path=outbox/x.md`, whose last
        // URL segment is `files`. An `<a download>` only applies same-origin,
        // so once the page and the API differ the browser ignored it and saved
        // `files.bin` — the segment plus an extension guessed from the content
        // type. Addressing the file by path leaves nothing to guess.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("outbox")).unwrap();
        std::fs::write(dir.path().join("outbox").join("report final.md"), b"# hi\n").unwrap();

        let mut tab = test_snapshot_tab("tab-a", "shell");
        tab.cwd = Some(dir.path().to_string_lossy().into_owned().into());
        let state = std::sync::Arc::new(std::sync::Mutex::new(test_snapshot(vec![tab])));
        state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .master_token = "test-secret-token".into();
        let port = spawn_test_server(&state, false);
        let get = |path: &str| {
            request(
                port,
                &format!("GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer test-secret-token\r\n\r\n"),
            )
        };

        // A space in the name must survive percent-encoding in the path.
        let resp = get("/tabs/by-id/tab-a/outbox/report%20final.md");
        assert_eq!(status_code(&resp), 200, "{resp}");
        assert!(resp.contains("# hi"), "the body should be the file: {resp}");
        // Content-Disposition still names it, so both mechanisms agree.
        assert!(
            resp.to_ascii_lowercase().contains("filename=\"report final.md\""),
            "{resp}"
        );

        // The sandbox check is the same one the query form uses: a traversal
        // must be refused, not resolved.
        let escape = get("/tabs/by-id/tab-a/outbox/..%2F..%2Fetc%2Fpasswd");
        assert_ne!(status_code(&escape), 200, "traversal was served: {escape}");
        // A file that is not there is a 404, not an empty 200.
        assert_ne!(status_code(&get("/tabs/by-id/tab-a/outbox/nope.md")), 200);
        // And it is still behind the token.
        let unauth = request(
            port,
            "GET /tabs/by-id/tab-a/outbox/report%20final.md HTTP/1.1\r\nHost: x\r\n\r\n",
        );
        assert_eq!(status_code(&unauth), 401, "{unauth}");
    }

    #[test]
    fn the_fleet_route_renders_who_is_working_on_what() {
        let _guard = BOARD_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (port, _state, token) = spawn_server();
        let dir = tempfile::tempdir().unwrap();
        crate::cli::team::set_blackboard_path(Some(dir.path().join("blackboard.jsonl")));
        crate::claims::set_registry_path(Some(dir.path().join("claims.json")));
        crate::claims::reset_for_test();

        let post = |path: &str, body: &str| {
            request(
                port,
                &format!(
                    "POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ),
            )
        };
        // A task announced and awarded, with a live lease behind it.
        post(
            "/blackboard",
            r#"{"entries":[
                {"ts":10,"msg":"raise coverage","id":"e1","kind":"announce","task":"cov:x","from":"backlog","origin":"host-a"},
                {"ts":11,"msg":"","id":"e2","kind":"award","task":"cov:x","from":"agent-1","to":"agent-1"}
            ]}"#,
        );
        post("/claims", r#"{"key":"task:cov:x","holder":"agent-1","ttl_ms":60000}"#);

        let body = request(
            port,
            &format!("GET /fleet HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&body), 200, "{body}");
        let json = body.split("\r\n\r\n").nth(1).unwrap_or("");
        let g: crate::fleet::Graph = serde_json::from_str(json).expect("graph json");

        let works: Vec<&crate::fleet::Edge> = g.edges.iter().filter(|e| e.kind == "works_on").collect();
        assert_eq!(works.len(), 1, "one agent working: {:?}", g.edges);
        assert_eq!(works[0].from, "agent:agent-1");
        assert_eq!(works[0].to, "task:cov:x");
        assert_eq!(works[0].leased, Some(true), "the live lease should back the award");
        assert!(works[0].expires_in_ms.is_some_and(|ms| ms > 0));
        // The task's home travelled with the entry, so a viewer can group by
        // machine without asking anyone.
        assert!(
            g.edges.iter().any(|e| e.kind == "home" && e.to == "host:host-a"),
            "{:?}",
            g.edges
        );
        assert!(g.nodes.iter().any(|n| n.kind == "task" && n.id == "task:cov:x"));
        // A local `file://` dashboard has origin `null`, so the browser only
        // lets it READ this if the reply says so. The test server's peer is
        // loopback, so the header must be here.
        assert!(
            body.to_ascii_lowercase().contains("access-control-allow-origin: *"),
            "the fleet route must be readable by a local page: {body}"
        );
        // The token still gates it — CORS decides who may read the answer,
        // not who may ask.
        let unauth = request(port, "GET /fleet HTTP/1.1\r\nHost: x\r\n\r\n");
        assert_eq!(status_code(&unauth), 401, "{unauth}");
        // The working agent is a node even though it has no tab on this host —
        // in a federated fleet most agents are somewhere else, and omitting
        // them would draw work assigned to nobody.
        let agent = g
            .nodes
            .iter()
            .find(|n| n.id == "agent:agent-1")
            .expect("the working agent should be a node");
        assert_eq!(agent.kind, "agent");
        assert!(
            g.nodes.iter().any(|n| n.kind == "host"),
            "a graph always has at least the host it came from"
        );

        crate::claims::reset_for_test();
        crate::claims::set_registry_path(None);
        crate::cli::team::set_blackboard_path(None);
    }

    #[test]
    fn the_blackboard_route_merges_a_peers_entries_idempotently() {
        let _guard = BOARD_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (port, _state, token) = spawn_server();
        let dir = tempfile::tempdir().unwrap();
        crate::cli::team::set_blackboard_path(Some(dir.path().join("blackboard.jsonl")));

        let post = |body: &str| {
            request(
                port,
                &format!(
                    "POST /blackboard HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ),
            )
        };
        let batch = r#"{"entries":[
            {"ts":10,"msg":"raise coverage","id":"peer-1","kind":"announce","task":"cov:src/api.rs","from":"backlog"},
            {"ts":11,"msg":"","id":"peer-2","kind":"bid","task":"cov:src/api.rs","from":"agent-x","cost":40}
        ]}"#;
        let first = post(batch);
        assert_eq!(status_code(&first), 200, "{first}");
        assert!(first.contains("\"merged\":2"), "{first}");

        // Idempotent: the same batch again is a union with itself. This is
        // what lets gossip run on a timer, in both directions, without
        // duplicating the board.
        let again = post(batch);
        assert!(
            again.contains("\"merged\":0"),
            "replaying a batch must add nothing: {again}"
        );

        // And what we hold is now readable by a peer.
        let listed = request(
            port,
            &format!("GET /blackboard HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert!(listed.contains("cov:src/api.rs"), "{listed}");
        assert!(listed.contains("\"next\":2"), "{listed}");
        // `since` lets a puller resume rather than re-fetching everything.
        let tail = request(
            port,
            &format!("GET /blackboard?since=2 HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert!(tail.contains("\"entries\":[]"), "{tail}");

        // Entries carrying no id can't be de-duplicated, so they are dropped
        // rather than accumulating a new copy on every exchange.
        let anonymous = post(r#"{"entries":[{"ts":12,"msg":"no id","kind":"announce","task":"t"}]}"#);
        assert!(anonymous.contains("\"merged\":0"), "{anonymous}");
        assert_eq!(status_code(&post(r#"{"nope":[]}"#)), 400);

        crate::cli::team::set_blackboard_path(None);
    }

    #[test]
    fn the_claims_route_grants_one_holder_and_names_the_other() {
        let _guard = BOARD_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (port, _state, token) = spawn_server();
        // Hermetic: a test run must never touch the developer's real lease
        // table, and two tests sharing one would race.
        let dir = tempfile::tempdir().unwrap();
        crate::claims::set_registry_path(Some(dir.path().join("claims.json")));
        crate::claims::reset_for_test();
        let post = |path: &str, body: &str| {
            request(
                port,
                &format!(
                    "POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ),
            )
        };
        let key = "task:cov-api-route-test";
        let first = post(
            "/claims",
            &format!(r#"{{"key":"{key}","holder":"agent-a","ttl_ms":60000}}"#),
        );
        assert_eq!(status_code(&first), 200, "{first}");
        assert!(first.contains("\"granted\":true"), "{first}");
        assert!(first.contains("\"fence\""), "a grant must carry a fence: {first}");

        // The second agent is refused AND told who holds it, so it can pick
        // other work instead of spinning on this key.
        let second = post(
            "/claims",
            &format!(r#"{{"key":"{key}","holder":"agent-b","ttl_ms":60000}}"#),
        );
        assert_eq!(status_code(&second), 409, "{second}");
        assert!(second.contains("agent-a"), "409 must name the holder: {second}");

        // Renewal by the holder is idempotent, not a conflict.
        let renew = post(
            "/claims",
            &format!(r#"{{"key":"{key}","holder":"agent-a","ttl_ms":60000}}"#),
        );
        assert_eq!(status_code(&renew), 200, "{renew}");

        // A non-holder releasing is a no-op, not a theft.
        let steal = post("/claims/release", &format!(r#"{{"key":"{key}","holder":"agent-b"}}"#));
        assert_eq!(status_code(&steal), 200, "{steal}");
        assert!(steal.contains("\"released\":false"), "{steal}");

        let listed = request(
            port,
            &format!("GET /claims HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert!(listed.contains(key), "the live lease should be listed: {listed}");

        // The holder may, and then the key is free for the next agent.
        let released = post("/claims/release", &format!(r#"{{"key":"{key}","holder":"agent-a"}}"#));
        assert!(released.contains("\"released\":true"), "{released}");
        let now_free = post(
            "/claims",
            &format!(r#"{{"key":"{key}","holder":"agent-b","ttl_ms":60000}}"#),
        );
        assert_eq!(status_code(&now_free), 200, "{now_free}");

        // Malformed input is refused rather than granting a nameless lease.
        assert_eq!(status_code(&post("/claims", r#"{"key":"k"}"#)), 400);
        assert_eq!(status_code(&post("/claims", r#"{"key":"","holder":"a"}"#)), 400);
        crate::claims::reset_for_test();
        crate::claims::set_registry_path(None);
    }

    #[test]
    fn the_relay_health_probe_answers_without_a_credential() {
        let _guard = RELAY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (port, _state, _master) = spawn_server();
        // Claude Code probes reachability before it has a credential to send —
        // observed on the wire as a bare HEAD with no x-api-key. 401ing it
        // makes the client treat the whole relay as unusable.
        for verb in ["HEAD", "GET"] {
            let resp = request(
                port,
                &format!("{verb} /relay/anthropic/api/hello HTTP/1.1\r\nHost: x\r\n\r\n"),
            );
            assert_eq!(status_code(&resp), 200, "{verb} /api/hello must not need auth");
        }
        // The exemption is exactly one path: everything else still 401s
        // without the relay token, including near-misses.
        for path in [
            "/relay/anthropic/api/hello/../v1/messages",
            "/relay/anthropic/api/hellox",
            "/relay/anthropic/v1/messages",
            "/relay/anthropic/",
        ] {
            let resp = request(port, &format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n"));
            assert_eq!(status_code(&resp), 401, "{path} still needs the relay token");
        }
    }

    /// configured remote's `/relay/anthropic/*` with the remote's Bearer token,
    /// preserving the sub-path and streaming the response back.
    #[test]
    fn relay_local_forwards_to_remote_with_bearer() {
        use std::io::Write;
        let _guard = RELAY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Mock "remote egress": capture the request line + Authorization, stream SSE.
        let mock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mock_port = mock.local_addr().unwrap().port();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel::<(String, String)>();
        std::thread::spawn(move || {
            if let Ok((mut sock, _)) = mock.accept() {
                let head = read_head(&mut sock);
                let line = head.lines().next().unwrap_or("").to_owned();
                let auth = head
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                    .unwrap_or("")
                    .to_owned();
                let _ = seen_tx.send((line, auth));
                let _ =
                    sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n");
                let _ = sock.write_all(b"data: {\"ok\":true}\n\n");
                let _ = sock.flush();
            }
        });

        // Configure the LOCAL role: forward to the mock "remote".
        crate::set_relay_egress(false);
        crate::set_relay_target(Some(crate::RelayTarget {
            url: format!("http://127.0.0.1:{mock_port}"),
            token: "remote-tok-123".to_owned(),
            cf_access_client_id: String::new(),
            cf_access_client_secret: String::new(),
        }));

        let (port, _state, _master) = spawn_server();
        let relay = crate::relay_token();
        let payload = "{}";
        // Claude presents the stand-in x-api-key (== the local master token).
        let req = format!(
            "POST /relay/anthropic/v1/messages HTTP/1.1\r\nHost: x\r\nx-api-key: {relay}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.len()
        );
        let resp = request(port, &req);

        crate::set_relay_target(None);

        assert_eq!(status_code(&resp), 200, "resp: {resp}");
        assert!(resp.contains("data:"), "expected streamed SSE, got: {resp}");
        let (line, auth) = seen_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap_or_default();
        assert!(
            line.contains("/relay/anthropic/v1/messages"),
            "local hop must preserve the sub-path; saw request line: {line}"
        );
        assert!(
            auth.contains("remote-tok-123"),
            "local hop must forward with the remote endpoint's token; saw: {auth}"
        );
    }

    /// The relay must be transparent to the upstream's status: a real upstream
    /// error (429/500/529 …) is streamed through with its status + body, NOT
    /// collapsed into an opaque synthetic 502 (`http_status_as_error(false)`).
    /// Regression for the "502 relay: upstream: http status: 529" report, where
    /// an overloaded Anthropic became an unactionable 502 with no Retry-After.
    #[test]
    fn relay_passes_upstream_error_status_through() {
        use std::io::Write;
        let _guard = RELAY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Mock "remote": reply 529 Overloaded with an explanatory JSON body.
        let mock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mock_port = mock.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut sock, _)) = mock.accept() {
                let _ = read_head(&mut sock);
                let body = br#"{"type":"error","error":{"type":"overloaded_error"}}"#;
                let _ = sock.write_all(
                    format!(
                        "HTTP/1.1 529 Overloaded\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                );
                let _ = sock.write_all(body);
                let _ = sock.flush();
            }
        });

        crate::set_relay_egress(false);
        crate::set_relay_target(Some(crate::RelayTarget {
            url: format!("http://127.0.0.1:{mock_port}"),
            token: "remote-tok-123".to_owned(),
            cf_access_client_id: String::new(),
            cf_access_client_secret: String::new(),
        }));

        let (port, _state, _master) = spawn_server();
        let relay = crate::relay_token();
        let payload = "{}";
        let req = format!(
            "POST /relay/anthropic/v1/messages HTTP/1.1\r\nHost: x\r\nx-api-key: {relay}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.len()
        );
        let resp = request(port, &req);

        crate::set_relay_target(None);

        assert_eq!(
            status_code(&resp),
            529,
            "upstream status must pass through, got: {resp}"
        );
        assert!(
            resp.contains("overloaded_error"),
            "upstream error body must pass through, got: {resp}"
        );
    }

    #[test]
    fn generate_token_length() {
        let t = generate_token();
        assert_eq!(t.len(), 32);
    }

    #[test]
    fn generate_token_is_hex() {
        let t = generate_token();
        assert!(t.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn generate_token_unique() {
        let a = generate_token();
        let b = generate_token();
        assert_ne!(a, b);
    }

    #[test]
    fn local_ip_not_empty() {
        let ip = local_ip();
        assert!(!ip.is_empty());
    }

    #[test]
    fn local_ip_valid_format() {
        let ip = local_ip();
        assert!(ip.contains('.'), "should be IPv4: {ip}");
        let parts: Vec<&str> = ip.split('.').collect();
        assert_eq!(parts.len(), 4);
        for p in parts {
            assert!(p.parse::<u32>().unwrap() <= 255);
        }
    }

    #[test]
    fn get_tabs_with_bearer_token() {
        let (port, _, token) = spawn_server();
        let resp = request(
            port,
            &format!("GET /tabs HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 200);
        let b = body(&resp);
        let json: serde_json::Value = serde_json::from_str(b).unwrap();
        assert_eq!(json["tabs"][0]["name"], "shell");
        assert_eq!(json["tabs"][0]["cwd"], "/home/user");
        assert_eq!(json["tabs"][0]["active"], true);
        // Last non-empty line of the cached output is exposed as preview.
        assert_eq!(json["tabs"][0]["preview"], "foo bar baz");
        assert_eq!(json["tabs"][1]["name"], "build");
        assert_eq!(json["tabs"][1]["active"], false);
        // Empty output → preview field omitted entirely.
        assert!(json["tabs"][1].get("preview").is_none());
    }

    #[test]
    fn get_root_with_query_token_is_rejected() {
        let (port, _, token) = spawn_server();
        let resp = request(port, &format!("GET /?token={token} HTTP/1.1\r\n\r\n"));
        assert_eq!(status_code(&resp), 401);
    }

    #[test]
    fn unauthorized_without_token() {
        let (port, _, _) = spawn_server();
        let resp = request(port, "GET /tabs HTTP/1.1\r\n\r\n");
        assert_eq!(status_code(&resp), 401);
        let json: serde_json::Value = serde_json::from_str(body(&resp)).unwrap();
        assert!(json["error"].as_str().unwrap().contains("invalid"));
    }

    #[test]
    fn unauthorized_wrong_token() {
        let (port, _, _) = spawn_server();
        let resp = request(port, "GET /tabs HTTP/1.1\r\nAuthorization: Bearer wrong\r\n\r\n");
        assert_eq!(status_code(&resp), 401);
    }

    /// RFC 9110 §5.1: header field names are case-insensitive. ureq
    /// (and most HTTP/2 clients) send `authorization` lowercase —
    /// this regression test guards against re-tightening the match to
    /// the capitalised form, which silently 401s every CLI call.
    #[test]
    fn authorization_header_is_case_insensitive() {
        let (port, _, token) = spawn_server();
        for header in ["Authorization", "authorization", "AUTHORIZATION", "AuThOrIzAtIoN"] {
            let resp = request(port, &format!("GET /tabs HTTP/1.1\r\n{header}: Bearer {token}\r\n\r\n"));
            assert_eq!(
                status_code(&resp),
                200,
                "header `{header}` should be accepted (RFC 9110 §5.1)"
            );
        }
    }

    #[test]
    fn delete_tab_success() {
        let (port, state, token) = spawn_server();
        let resp = request(
            port,
            &format!("DELETE /tabs/1 HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 200);
        let json: serde_json::Value = serde_json::from_str(body(&resp)).unwrap();
        assert_eq!(json["closed"], 1);
        assert_eq!(
            state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pending_closes,
            vec![1]
        );
    }

    #[test]
    fn delete_tab_out_of_range() {
        let (port, _, token) = spawn_server();
        let resp = request(
            port,
            &format!("DELETE /tabs/99 HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 404);
        assert!(body(&resp).contains("tab not found"));
    }

    #[test]
    fn delete_tab_invalid_index() {
        let (port, _, token) = spawn_server();
        let resp = request(
            port,
            &format!("DELETE /tabs/abc HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 404);
        assert!(body(&resp).contains("tab not found"));
    }

    #[test]
    fn method_not_allowed_on_tabs() {
        let (port, _, token) = spawn_server();
        let resp = request(
            port,
            &format!("PATCH /tabs HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 405);
    }

    #[test]
    fn post_tabs_empty_body_asks_for_an_inherited_tab() {
        let (port, state, token) = spawn_server();
        let owner = std::thread::spawn(move || {
            let pending = take_pending_creation(&state);
            let (cwd, meta) = (pending.cwd.clone(), pending.meta.clone());
            pending
                .reply
                .send(Ok(super::NewTabCreated {
                    id: "11111111-2222-3333-4444-555555555555".to_string(),
                    cwd: Some(std::path::PathBuf::from("/inherited")),
                }))
                .expect("waiter parked");
            (cwd, meta)
        });
        let resp = request(
            port,
            &format!("POST /tabs HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 200);
        let (cwd, meta) = owner.join().expect("owner thread");
        assert!(cwd.is_none(), "no body => inherit");
        assert!(meta.is_empty(), "no body => no labels");
        let reply = body(&resp);
        assert!(
            reply.contains("11111111-2222-3333-4444-555555555555"),
            "the owner's uuid comes back: {reply}"
        );
        assert!(
            reply.contains("\"cwd\":\"/inherited\""),
            "the owner's resolved cwd comes back: {reply}"
        );
        assert!(reply.contains("\"meta\":{}"), "{reply}");
        assert!(
            !reply.contains("queued"),
            "there is no asynchronous shape left: {reply}"
        );
    }

    /// Each `POST /tabs` carries its own cwd and its own labels.
    ///
    /// The drains used to pair a queue of cwds to a separate count **by
    /// position**, so an entry-less creation shifted every later hint onto the
    /// wrong tab — an empty POST before a `{"cwd": ...}` one put the anonymous
    /// tab in the named one's directory. Each request now carries its hints on
    /// its own entry, so there is nothing left to pair and nothing to slip.
    #[test]
    fn each_post_carries_its_own_cwd_and_meta() {
        let (port, state, token) = spawn_server();
        let owner = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let pending = take_pending_creation(&state);
                seen.push((pending.cwd.clone(), pending.meta.clone()));
                let cwd = pending.cwd.clone();
                pending
                    .reply
                    .send(Ok(super::NewTabCreated {
                        id: format!("11111111-2222-3333-4444-55555555555{}", seen.len()),
                        cwd,
                    }))
                    .expect("waiter parked");
            }
            seen
        });
        // First: an anonymous creation — it inherits, and names no labels.
        let empty = request(
            port,
            &format!("POST /tabs HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n\r\n"),
        );
        assert_eq!(status_code(&empty), 200);
        // Second: a creation that names a directory and two labels.
        let payload = r#"{"cwd":"/projet/x","meta":{"role":"reviewer","phase":"review"}}"#;
        let named = request(
            port,
            &format!(
                "POST /tabs HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ),
        );
        assert_eq!(status_code(&named), 200);
        assert!(
            body(&named).contains("/projet/x"),
            "the reply echoes the accepted cwd: {}",
            body(&named)
        );

        let seen = owner.join().expect("owner thread");
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].0, None, "each entry owns its cwd");
        assert!(seen[0].1.is_empty(), "and its own labels");
        assert_eq!(
            seen[1].0.as_ref().map(|p| p.display().to_string()),
            Some("/projet/x".to_string()),
            "the named creation kept its cwd"
        );
        assert_eq!(seen[1].1.len(), 2, "and its own labels");
    }

    /// Every `POST /tabs` parks until the owner hands back a uuid.
    ///
    /// Nothing drains in `spawn_server`, so the drain is simulated on a thread —
    /// and the parked handler is what proves the wait is real.
    #[test]
    fn post_tabs_sync_returns_the_uuid_the_owner_minted() {
        let (port, state, token) = spawn_server();
        let drainer = std::thread::spawn(move || {
            let pending = take_pending_creation(&state);
            pending
                .reply
                .send(Ok(super::NewTabCreated {
                    id: "11111111-2222-3333-4444-555555555555".to_string(),
                    cwd: Some(std::path::PathBuf::from("/projet/x")),
                }))
                .expect("the waiter is still parked");
        });
        let payload = r#"{"cwd":"/projet/x","meta":{"role":"reviewer"}}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ),
        );
        assert_eq!(status_code(&resp), 200);
        let reply_body = body(&resp);
        assert!(
            reply_body.contains("11111111-2222-3333-4444-555555555555"),
            "the owner's uuid comes back: {reply_body}"
        );
        assert!(
            reply_body.contains("/projet/x"),
            "the effective cwd is reported: {reply_body}"
        );
        assert!(
            reply_body.contains("\"role\":\"reviewer\""),
            "the accepted labels are echoed: {reply_body}"
        );
        drainer.join().expect("drain thread");
    }

    /// A creation that fails (a PTY that never forked) is a 500 naming the
    /// reason, not a 200 with a uuid for a tab that is not there.
    #[test]
    fn post_tabs_sync_reports_a_failed_creation() {
        let (port, state, token) = spawn_server();
        let drainer = std::thread::spawn(move || {
            let reply = loop {
                {
                    let mut snapshot = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(pending) = snapshot.pending_new_tabs.pop_front() {
                        break pending.reply;
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            };
            reply
                .send(Err("PTY spawn failed".to_string()))
                .expect("the waiter is still parked");
        });
        let payload = "{}";
        let resp = request(
            port,
            &format!(
                "POST /tabs HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ),
        );
        assert_eq!(status_code(&resp), 500);
        assert!(body(&resp).contains("PTY spawn failed"), "{}", body(&resp));
        drainer.join().expect("drain thread");
    }

    /// An invalid `meta` is a 400, and queues nothing — a refused body must not
    /// leave a shell to be spawned.
    #[test]
    fn post_tabs_rejects_an_invalid_meta_without_queueing() {
        let (port, state, token) = spawn_server();
        let post = |payload: &str| {
            status_code(&request(
                port,
                &format!(
                    "POST /tabs HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\
                     Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                    payload.len()
                ),
            ))
        };
        for bad in [
            r#"{"meta":"nope"}"#,            // not an object
            r#"{"meta":{"has space":"v"}}"#, // key charset
            r#"{"meta":{"":"v"}}"#,          // empty key
            r#"{"meta":{"k":""}}"#,          // empty value
            r#"{"meta":{"k":42}}"#,          // non-string value
            r#"{"meta":{"k":null}}"#,        // null is not a delete at creation
        ] {
            assert_eq!(post(bad), 400, "should refuse: {bad}");
        }
        // 17 keys — one over `META_MAX_KEYS`.
        let keys: Vec<String> = (0..17).map(|i| format!("\"k{i}\":\"v\"")).collect();
        let over = format!(r#"{{"meta":{{{}}}}}"#, keys.join(","));
        assert_eq!(post(&over), 400, "one over the key cap");

        let empty = {
            let state = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.pending_new_tabs.is_empty()
        };
        assert!(empty, "a refused body queues nothing");
    }

    /// The labels the creation carries are the normalised ones, matching what
    /// `set-meta` would store.
    #[test]
    fn post_tabs_normalises_the_meta_it_queues() {
        let (port, state, token) = spawn_server();
        let owner = std::thread::spawn(move || {
            let pending = take_pending_creation(&state);
            let meta = pending.meta.clone();
            pending
                .reply
                .send(Ok(super::NewTabCreated {
                    id: "11111111-2222-3333-4444-555555555555".to_string(),
                    cwd: None,
                }))
                .expect("waiter parked");
            meta
        });
        let payload = r#"{"meta":{" Role ":"  reviewer  "}}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ),
        );
        assert_eq!(status_code(&resp), 200);
        let meta = owner.join().expect("owner thread");
        assert_eq!(meta.get("role").map(String::as_str), Some("reviewer"));
    }

    #[test]
    fn post_tabs_requires_auth() {
        let (port, _, _) = spawn_server();
        let resp = request(port, "POST /tabs HTTP/1.1\r\n\r\n");
        assert_eq!(status_code(&resp), 401);
    }

    #[test]
    fn rename_tab_success_json_body() {
        let (port, state, token) = spawn_server();
        let body = r#"{"name":"renamed"}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/rename HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len(),
            ),
        );
        assert_eq!(status_code(&resp), 200);
        let pending = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_renames
            .clone();
        assert_eq!(pending, vec![(0_usize, "renamed".into())]);
    }

    /// The numeric route is gone: a tab index is not a stable name.
    #[test]
    fn rename_tab_by_index_is_gone() {
        let (port, _, token) = spawn_server();
        let payload = r#"{"name":"x"}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/0/rename HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len(),
            ),
        );
        assert_eq!(status_code(&resp), 404);
        assert!(body(&resp).contains("uuid"), "{}", body(&resp));
    }

    /// `/tabs/by-id/<uuid>/rename` names the same tab by its stable handle, so
    /// a client that just created it can rename it without an index lookup.
    #[test]
    fn rename_tab_by_uuid() {
        let (port, state, token) = spawn_server();
        let body = r#"{"name":"by uuid"}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-b/rename HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len(),
            ),
        );
        assert_eq!(status_code(&resp), 200);
        let pending = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_renames
            .clone();
        assert_eq!(pending, vec![(1_usize, "by uuid".into())]);
    }

    /// An unknown uuid is the same 404 as an out-of-range index.
    #[test]
    fn rename_tab_unknown_uuid_is_404() {
        let (port, _, token) = spawn_server();
        let body = r#"{"name":"x"}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/no-such-tab/rename HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len(),
            ),
        );
        assert_eq!(status_code(&resp), 404);
    }

    /// A `Read + Write` that replays a canned request and captures the reply,
    /// so `handle_connection` can be driven with an arbitrary `from_loopback`
    /// — a real socket to the test server is always 127.0.0.1.
    struct FakeStream {
        input: std::io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl std::io::Read for FakeStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.input.read(buf)
        }
    }

    impl Write for FakeStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn serve_once(req: &str, from_loopback: bool) -> String {
        let state = test_state();
        state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .master_token = "test-secret-token".into();
        let mut fake = FakeStream {
            input: std::io::Cursor::new(req.as_bytes().to_vec()),
            output: Vec::new(),
        };
        handle_connection(&mut fake, &state, "test-secret-token", false, from_loopback);
        String::from_utf8_lossy(&fake.output).into_owned()
    }

    /// A path the API serves, reached with the wrong verb, is a 405 — not a 404,
    /// and not something the auth gate can turn into a misleading 401. The
    /// dispatch is path-first, so this falls out of the routing rather than a
    /// second list of paths kept in step by hand.
    #[test]
    fn a_wrong_verb_on_a_known_path_is_a_405() {
        let with = |verb_path: &str| {
            serve_once(
                &format!("{verb_path} HTTP/1.1\r\nAuthorization: Bearer test-secret-token\r\n\r\n"),
                true,
            )
        };

        // `POST /master-token/reset`, reached with GET.
        let get = with("GET /master-token/reset");
        assert_eq!(status_code(&get), 405, "wrong verb on a real path: {get}");

        // A tab path whose segment the API does not serve: the path exists, the
        // segment does not, so 405 rather than 404.
        let tab = with("GET /tabs/0/nonsense");
        assert_eq!(status_code(&tab), 405, "unknown segment under a served path: {tab}");

        // A path the API does not serve at all is still a 404.
        let missing = with("GET /no/such/route");
        assert_eq!(status_code(&missing), 404, "unknown path: {missing}");
    }

    #[test]
    fn logs_are_readable_from_loopback_only() {
        let _guard = crate::log_ring::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::log_ring::clear();
        crate::log_ring::push(crate::log_ring::Line {
            ts_ms: 42,
            level: "WARN",
            target: "test".into(),
            msg: "a recorded line".into(),
        });
        let req = "GET /logs HTTP/1.1\r\nAuthorization: Bearer test-secret-token\r\n\r\n";

        // From 127.0.0.1: the ring comes back.
        let resp = serve_once(req, true);
        assert_eq!(status_code(&resp), 200, "loopback reads the ring");
        assert!(resp.contains("a recorded line"), "body carries the record: {resp}");

        // From anywhere else: refused even WITH the master token, because the
        // API binds 0.0.0.0 and these records name tabs, cwds and errors.
        let resp = serve_once(req, false);
        assert_eq!(status_code(&resp), 403, "remote peer refused");
        assert!(!resp.contains("a recorded line"), "and told nothing: {resp}");

        // The token still gates it on loopback — being local is a second
        // requirement, not a replacement for auth.
        let resp = serve_once("GET /logs HTTP/1.1\r\n\r\n", true);
        assert_eq!(status_code(&resp), 401, "loopback still needs the token");
        crate::log_ring::clear();
    }

    #[test]
    fn logs_honours_the_lines_cap() {
        let _guard = crate::log_ring::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::log_ring::clear();
        for i in 0..10 {
            crate::log_ring::push(crate::log_ring::Line {
                ts_ms: i,
                level: "INFO",
                target: "test".into(),
                msg: format!("line-{i}"),
            });
        }
        let req = |q: &str| format!("GET /logs{q} HTTP/1.1\r\nAuthorization: Bearer test-secret-token\r\n\r\n");
        // ?lines=N returns the newest N …
        let resp = serve_once(&req("?lines=2"), true);
        assert!(resp.contains("line-9") && resp.contains("line-8"));
        assert!(!resp.contains("line-7"), "older lines excluded: {resp}");
        // … and an absurd count is clamped to the ring rather than refused.
        let resp = serve_once(&req("?lines=999999"), true);
        assert_eq!(status_code(&resp), 200);
        assert!(resp.contains("line-0"));
        crate::log_ring::clear();
    }

    #[test]
    fn every_documented_path_actually_routes() {
        // The enforcement this server did not have: a path in openapi.yaml that the
        // dispatcher does not serve — the document promising something that 404s.
        //
        // The OTHER direction — a route the dispatcher serves that the document omits
        // — is measured by `the_spec_loses_no_ground` against a zero baseline: the
        // document is generated from the route table in `spec`, so every routed
        // path must have a declaration there.
        //
        // It probes the REAL routing rather than comparing against a second
        // list of route strings: a hand-kept list is one more thing to forget,
        // and the whole point is that the document and the router agree.
        //
        // The dispatcher's unknown-path arm answers exactly
        // `{"error":"not found"}`; every route it does serve answers something
        // else, even when refusing (401, 403, 423, …). So "not that body" is a
        // reliable "the router knew this path".
        let (port, _, _) = spawn_server();
        let unknown = r#"{"error":"not found"}"#;
        let mut unreachable = Vec::new();
        for path in documented_paths() {
            // A documented template reaches the router as a concrete path; any
            // value works because the handler only resolves it after routing.
            let concrete = path
                .replace("{idx}", "0")
                .replace("{id}", "tab-a")
                .replace("{key}", "0")
                .replace("{name}", "file.txt");
            // GET is the method every documented path supports at least for a
            // refusal; a POST-only path still routes and refuses.
            let response = request(port, &format!("GET {concrete} HTTP/1.1\r\n\r\n"));
            let body = body(&response);
            if body.trim() == unknown {
                unreachable.push(path);
            }
        }
        assert!(
            unreachable.is_empty(),
            "documented in openapi.yaml but not routed: {unreachable:?}"
        );
    }

    #[test]
    fn the_spec_loses_no_ground() {
        // The reverse of `every_documented_path_actually_routes`, as a ratchet.
        //
        // The document is generated from the declarations in `spec`, so every
        // routed path has to be declared there: the baseline is zero and a new
        // route arm without a declaration fails this test.
        //
        // The routes are read out of this file's own source, not a second list —
        // a hand-kept list is the thing that drifts.
        const SERVED: &str = include_str!("api.rs");
        let documented: Vec<String> = documented_paths()
            .into_iter()
            // `{idx}` / `{id}` are placeholders; only the trailing segment is compared.
            .map(|p| p.trim_end_matches('}').to_owned())
            .collect();
        let is_documented = |suffix: &str| {
            // `/` is an alias for `/tabs` — one arm spells both, and `/tabs` is
            // documented, so the bare form is covered. Counting it missing would make
            // the baseline depend on which spelling an arm happens to list first.
            if suffix == "/" {
                return true;
            }
            documented.iter().any(|p| p == suffix || p.ends_with(suffix))
        };

        let mut undocumented: Vec<String> = Vec::new();
        for line in SERVED.lines() {
            let line = line.trim();
            // A whole-path arm: `"/fleet" => match method.as_str() {`
            if let Some(rest) = line.strip_prefix('"')
                && let Some(path) = rest.split('"').next()
                && path.starts_with('/')
                && rest.contains("\" =>")
                && !is_documented(path)
            {
                undocumented.push(path.to_owned());
            }
            // A suffix arm: `"GET" if p.ends_with("/meta") =>`
            if let Some(idx) = line.find("ends_with(\"")
                && let Some(rest) = line.get(idx + "ends_with(\"".len()..)
                && let Some(suffix) = rest.split('"').next()
                && suffix.starts_with('/')
                && !is_documented(suffix)
            {
                undocumented.push(suffix.to_owned());
            }
        }
        undocumented.sort();
        undocumented.dedup();

        assert!(
            undocumented.is_empty(),
            "{} routes are served but absent from src/api/spec.rs: {undocumented:?}",
            undocumented.len()
        );
    }

    #[test]
    fn the_migrated_routes_keep_their_documented_statuses() {
        // A migration that quietly changed a status would still pass every
        // other test here — the body shape and the code are separate promises.
        let (port, _, token) = spawn_server();
        let cases = [
            // (request line, body, expected status, why)
            ("GET /fleet HTTP/1.1", "", 200, "a read"),
            ("GET /tabs/usage HTTP/1.1", "", 200, "a read"),
            (
                "GET /tabs/by-id/nope/meta HTTP/1.1",
                "",
                405,
                "GET is not a method /meta serves",
            ),
            (
                "POST /tabs/by-id/nope/meta HTTP/1.1",
                r#"{"key":"role","value":"rev"}"#,
                404,
                "a valid body for a tab that does not exist",
            ),
            // A malformed body is refused BEFORE the tab is looked up: the
            // request is answered on its own merits, and a caller that cannot
            // form a request should not learn whether a tab exists.
            (
                "POST /tabs/by-id/nope/meta HTTP/1.1",
                "",
                400,
                "no body at all — validated before any lookup",
            ),
            ("POST /tabs/by-id/tab-a/resize HTTP/1.1", "", 400, "no body"),
            ("POST /agent-only HTTP/1.1", "", 400, "no body"),
            ("POST /claims HTTP/1.1", "", 400, "no body"),
        ];
        for (line, body_text, want, why) in cases {
            let response = request(
                port,
                &format!(
                    "{line}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body_text}",
                    body_text.len()
                ),
            );
            assert_eq!(status_code(&response), want, "{line} — {why}");
        }
    }

    /// Every path the generated document declares.
    fn documented_paths() -> Vec<String> {
        spec::document("0.0.0").paths.keys().cloned().collect()
    }

    #[test]
    fn openapi_yaml_is_the_generated_document() {
        let generated = spec::yaml("0.0.0");
        if std::env::var_os("UPDATE_OPENAPI").is_some() {
            std::fs::write("assets/openapi.yaml", &generated).expect("write the generated document");
            return;
        }
        assert_eq!(
            OPENAPI_YAML, generated,
            "assets/openapi.yaml has drifted from the route table; regenerate it with UPDATE_OPENAPI=1 cargo test openapi_yaml"
        );
    }

    #[test]
    fn openapi_documents_the_logs_route() {
        // The contract is what a client reads before calling; a route that
        // exists but isn't declared is invisible to them.
        assert!(OPENAPI_YAML.contains("/logs:"), "openapi.yaml declares /logs");
        assert!(
            OPENAPI_YAML.contains("127.0.0.1"),
            "and says it is loopback-only, which is the surprising part"
        );
    }

    #[test]
    fn set_meta_queues_a_set_then_a_clear() {
        let (port, state, token) = spawn_server();
        let post = |body: &str| {
            request(
                port,
                &format!(
                    "POST /tabs/by-id/tab-a/meta HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len(),
                ),
            )
        };
        assert_eq!(status_code(&post(r#"{"key":"Role","value":" reviewer "}"#)), 200);
        let last = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_meta_changes
            .last()
            .cloned()
            .expect("queued");
        // Key lower-cased, value trimmed — normalisation happens server-side.
        assert_eq!((last.key.as_str(), last.value.as_deref()), ("role", Some("reviewer")));
        // A null value is the delete form.
        assert_eq!(status_code(&post(r#"{"key":"role","value":null}"#)), 200);
        let last = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_meta_changes
            .last()
            .cloned()
            .expect("queued");
        assert_eq!((last.key.as_str(), last.value), ("role", None));
        // A key outside [a-z0-9_-] is refused before it reaches the queue.
        assert_eq!(status_code(&post(r#"{"key":"role!","value":"x"}"#)), 400);
        assert_eq!(
            state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pending_meta_changes
                .len(),
            2
        );
    }

    #[test]
    fn set_meta_refuses_to_grow_past_the_key_cap() {
        let (port, state, token) = spawn_server();
        let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for i in 0..crate::META_MAX_KEYS {
            s.tabs[0].meta.insert(format!("k{i}"), "v".into());
        }
        drop(s);
        let post = |body: &str| {
            request(
                port,
                &format!(
                    "POST /tabs/by-id/tab-a/meta HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len(),
                ),
            )
        };
        // A NEW key on a full map is refused …
        assert_eq!(status_code(&post(r#"{"key":"extra","value":"v"}"#)), 400);
        // … while updating one that's already there still works.
        assert_eq!(status_code(&post(r#"{"key":"k0","value":"v2"}"#)), 200);
    }

    #[test]
    fn set_context_sets_and_clears() {
        let (port, state, token) = spawn_server();
        // Set.
        let body = r#"{"context":"PR #42: dompdf fonts"}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/context HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len(),
            ),
        );
        assert_eq!(status_code(&resp), 200);
        let ctx = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).tabs[0]
            .context
            .clone();
        assert_eq!(ctx.as_deref(), Some("PR #42: dompdf fonts"));
        let last = state
            .lock()
            .expect("lock poisoned")
            .pending_context_changes
            .last()
            .cloned();
        assert_eq!(last.unwrap().1.as_deref(), Some("PR #42: dompdf fonts"));
        // Whitespace-only body clears it.
        let body = r#"{"context":"   "}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/context HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len(),
            ),
        );
        assert_eq!(status_code(&resp), 200);
        let ctx = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).tabs[0]
            .context
            .clone();
        assert_eq!(ctx, None);
        let last = state
            .lock()
            .expect("lock poisoned")
            .pending_context_changes
            .last()
            .cloned();
        assert_eq!(last.unwrap().1, None);
    }

    #[test]
    fn set_context_caps_length() {
        let (port, state, token) = spawn_server();
        let long = "x".repeat(5000);
        let body = format!(r#"{{"context":"{long}"}}"#);
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/context HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len(),
            ),
        );
        assert_eq!(status_code(&resp), 200);
        let len = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).tabs[0]
            .context
            .as_deref()
            .map(str::len);
        assert_eq!(len, Some(2000));
    }

    #[test]
    fn set_context_requires_auth() {
        let (port, _, _) = spawn_server();
        let resp = request(
            port,
            "POST /tabs/by-id/tab-a/context HTTP/1.1\r\nContent-Length: 0\r\n\r\n",
        );
        assert_eq!(status_code(&resp), 401);
    }

    #[test]
    fn rotate_tokens_revokes_share_links() {
        let (port, state, master) = spawn_server();
        // Give tab-a a share token; confirm it authorises a read.
        state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).tabs[0].share_token_rw = "sharetok123".into();
        let resp = request(port, "GET /tabs/by-id/tab-a/output?token=sharetok123 HTTP/1.1\r\n\r\n");
        assert_eq!(status_code(&resp), 200, "share token works before rotation");
        // Rotate — master token only.
        let resp = request(
            port,
            &format!(
                "POST /tabs/rotate-tokens HTTP/1.1\r\nAuthorization: Bearer {master}\r\nContent-Length: 0\r\n\r\n"
            ),
        );
        assert_eq!(status_code(&resp), 200);
        // Snapshot signature replaced immediately -> the old link now 401s.
        assert!(
            state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).tabs[0]
                .share_token_rw
                .is_empty(),
            "snapshot share token revoked"
        );
        let resp = request(port, "GET /tabs/by-id/tab-a/output?token=sharetok123 HTTP/1.1\r\n\r\n");
        assert_eq!(status_code(&resp), 401, "old share link now 401");
        let pending = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_token_rotations
            .clone();
        assert!(
            pending.iter().any(|(id, secret)| id == "tab-a" && secret.len() == 64),
            "runtime secret rotation queued"
        );
    }

    #[test]
    fn unauthorized_negotiates_html_vs_json() {
        let (port, _, _) = spawn_server();
        // Browser (Accept: text/html) → a self-contained HTML 401 page.
        let resp = request(
            port,
            "GET /tabs/by-id/tab-a/view?token=bad HTTP/1.1\r\nAccept: text/html,application/xhtml+xml\r\n\r\n",
        );
        assert_eq!(status_code(&resp), 401);
        // (hyper lowercases response header names — assert case-insensitively.)
        assert!(
            resp.to_ascii_lowercase().contains("content-type: text/html"),
            "html content-type"
        );
        assert!(
            resp.contains("<!DOCTYPE html>") && resp.contains("This link"),
            "html body"
        );
        // Self-contained: inline CSS + inline SVG, no external links/scripts.
        assert!(
            !resp.contains("<link") && !resp.contains("src="),
            "no external resources"
        );
        // API (Accept: application/json) → JSON.
        let resp = request(
            port,
            "GET /tabs/by-id/tab-a/view?token=bad HTTP/1.1\r\nAccept: application/json\r\n\r\n",
        );
        assert_eq!(status_code(&resp), 401);
        assert!(
            resp.contains("invalid or missing token") && !resp.contains("<!DOCTYPE"),
            "json body"
        );
        // curl default (*/*) → JSON, not HTML.
        let resp = request(
            port,
            "GET /tabs/by-id/tab-a/view?token=bad HTTP/1.1\r\nAccept: */*\r\n\r\n",
        );
        assert!(!resp.contains("<!DOCTYPE"), "curl default gets json");
    }

    #[test]
    fn master_token_is_hot_swappable() {
        // The auth gate validates against the snapshot's master_token, so
        // `POST /master-token/reset` can swap it live. (We mutate the
        // snapshot directly here instead of hitting the endpoint, which
        // would write the real api.token file.)
        let (port, state, master) = spawn_server();
        let resp = request(
            port,
            &format!("GET /tabs HTTP/1.1\r\nAuthorization: Bearer {master}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 200, "current master works");
        state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .master_token = "new-master".into();
        let resp = request(
            port,
            &format!("GET /tabs HTTP/1.1\r\nAuthorization: Bearer {master}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 401, "old master token revoked after swap");
        let resp = request(port, "GET /tabs HTTP/1.1\r\nAuthorization: Bearer new-master\r\n\r\n");
        assert_eq!(status_code(&resp), 200, "new master token works");
        // An empty master must never authorise a token-less request.
        state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .master_token = String::new();
        let resp = request(port, "GET /tabs HTTP/1.1\r\n\r\n");
        assert_eq!(status_code(&resp), 401, "empty master rejects token-less request");
    }

    #[test]
    fn relay_config_and_mode_round_trip() {
        // The relay-LLM CONTROL routes must RESPOND, not merely compile:
        // GET reads the live config, POST queues a change onto the owner.
        // Nothing else covered these — the other relay tests hit the
        // /anthropic egress proxy, a different code path (anti-built≠wired).
        let (port, state, master) = spawn_server();

        // GET /relay-config → 200 with the {mode,egress,target} shape.
        let resp = request(
            port,
            &format!("GET /relay-config HTTP/1.1\r\nAuthorization: Bearer {master}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 200, "relay config readable");
        assert!(
            resp.contains("\"mode\"") && resp.contains("\"egress\"") && resp.contains("\"target\""),
            "config JSON shape: {resp}"
        );

        // POST /relay-mode {"on":true} → 200 queued + mirrored onto the snapshot.
        let body = r#"{"on":true}"#;
        let resp = request(
            port,
            &format!(
                "POST /relay-mode HTTP/1.1\r\nAuthorization: Bearer {master}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len(),
            ),
        );
        assert_eq!(status_code(&resp), 200);
        assert!(resp.contains("\"queued\""), "mode toggle queued");
        assert_eq!(
            state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pending_relay_mode,
            Some(true),
            "relay mode change queued onto the owner",
        );

        // POST /relay-config {"endpoint":"","egress":false} → 200 queued.
        let body = r#"{"endpoint":"","egress":false}"#;
        let resp = request(
            port,
            &format!(
                "POST /relay-config HTTP/1.1\r\nAuthorization: Bearer {master}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len(),
            ),
        );
        assert_eq!(status_code(&resp), 200);
        assert!(
            state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pending_relay_config
                .is_some(),
            "relay config change queued onto the owner",
        );

        // Master-only: the control routes aren't in the share-token allowlist.
        let resp = request(port, "GET /relay-config HTTP/1.1\r\n\r\n");
        assert_eq!(status_code(&resp), 401, "relay config is master-only");
    }

    #[test]
    fn openapi_spec_served_publicly() {
        let (port, _, _) = spawn_server();
        // No token — the spec is public so tooling can fetch it.
        let resp = request(port, "GET /openapi.yaml HTTP/1.1\r\n\r\n");
        assert_eq!(status_code(&resp), 200);
        assert!(resp.contains("openapi: 3.1"), "is an openapi doc");
        // The snapshot placeholder 0.0.0 is replaced by the running version.
        assert!(
            resp.contains(&format!("version: {}", env!("CARGO_PKG_VERSION"))),
            "version substituted"
        );
        assert!(!resp.contains("version: 0.0.0"), "placeholder gone");
        // Covers the new token endpoints.
        assert!(
            resp.contains("/tabs/rotate-tokens") && resp.contains("/master-token/reset"),
            "documents token endpoints"
        );
    }

    #[test]
    fn openapi_embedded_documents_all_control_routes() {
        // Assert on the committed snapshot of the generated document; the
        // HTTP-served copy is the same document rendered at the running
        // version. This guards that every control route we wire has a
        // declaration in `spec`.
        for route in [
            "/tabs/rotate-tokens",
            "/master-token/reset",
            "/relay-mode",
            "/relay-config",
        ] {
            assert!(OPENAPI_YAML.contains(route), "openapi.yaml documents {route}");
        }
    }

    #[test]
    fn well_known_api_catalog_links_to_spec() {
        // RFC 9727 well-known API Catalog — public, links to the OpenAPI.
        let (port, _, _) = spawn_server();
        let resp = request(port, "GET /.well-known/api-catalog HTTP/1.1\r\n\r\n");
        assert_eq!(status_code(&resp), 200);
        assert!(
            resp.to_ascii_lowercase().contains("application/linkset+json"),
            "linkset content-type"
        );
        assert!(
            resp.contains("\"service-desc\"") && resp.contains("/openapi.yaml"),
            "links to the spec"
        );
    }

    #[test]
    fn rotate_tokens_requires_master() {
        let (port, _, _) = spawn_server();
        let resp = request(
            port,
            "POST /tabs/rotate-tokens HTTP/1.1\r\nAuthorization: Bearer wrong\r\nContent-Length: 0\r\n\r\n",
        );
        assert_eq!(status_code(&resp), 401, "rotate is master-only");
    }

    #[test]
    fn rename_tab_empty_name_400() {
        let (port, _, token) = spawn_server();
        let body = r#"{"name":""}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/rename HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len(),
            ),
        );
        assert_eq!(status_code(&resp), 400);
    }

    #[test]
    fn read_only_blocks_delete() {
        let (port, _, token) = spawn_server_with_read_only(true);
        let resp = request(
            port,
            &format!("DELETE /tabs/0 HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 403);
        assert!(body(&resp).contains("read-only"));
    }

    #[test]
    fn read_only_blocks_post_new_tab() {
        let (port, _, token) = spawn_server_with_read_only(true);
        let resp = request(
            port,
            &format!("POST /tabs HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 403);
    }

    #[test]
    fn read_only_blocks_post_input() {
        let (port, _, token) = spawn_server_with_read_only(true);
        let payload = "ls\n";
        let resp = request(
            port,
            &format!(
                "POST /tabs/0/input HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{}",
                payload.len(),
                payload,
            ),
        );
        assert_eq!(status_code(&resp), 403);
    }

    #[test]
    fn read_only_allows_get_tabs() {
        let (port, _, token) = spawn_server_with_read_only(true);
        let resp = request(
            port,
            &format!("GET /tabs HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 200);
    }

    #[test]
    fn net_endpoint_enable_returns_state_and_queues() {
        // Turning net back ON ({"disabled": false}) never needs bwrap, so
        // this path is deterministic regardless of the test host. The
        // endpoint mirrors into the snapshot and queues a drain entry.
        let (port, state, token) = spawn_server();
        let body_in = r#"{"disabled":false}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/net HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body_in}",
                body_in.len(),
            ),
        );
        assert_eq!(status_code(&resp), 200);
        assert!(
            body(&resp).contains("\"net_disabled\":false"),
            "body was {}",
            body(&resp)
        );
        let (tab0_net, queued) = {
            let s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (s.tabs[0].net_disabled, s.pending_net_changes.clone())
        };
        assert!(!tab0_net);
        assert_eq!(queued, vec![("tab-a".to_string(), false)]);
    }

    #[test]
    fn net_endpoint_unknown_tab_404() {
        let (port, _state, token) = spawn_server();
        let body_in = r#"{"disabled":false}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/does-not-exist/net HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body_in}",
                body_in.len(),
            ),
        );
        assert_eq!(status_code(&resp), 404);
    }

    // The net-allow route is enforced only on the headless daemon (nftables);
    // the GUI edition refuses it with 501 (see `net_allow_endpoint_refused_on_gui`).
    #[cfg(not(feature = "gui"))]
    #[test]
    fn net_allow_endpoint_sets_config_and_queues() {
        let (port, state, token) = spawn_server();
        let body_in = r#"{"presets":["claude-code"],"domains":["example.com"]}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/net-allow HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body_in}",
                body_in.len(),
            ),
        );
        assert_eq!(status_code(&resp), 200);
        assert!(
            body(&resp).contains("\"allowlist_active\":true"),
            "body: {}",
            body(&resp)
        );
        let queued = {
            let s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.pending_net_allow_changes.clone()
        };
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].0, "tab-a");
        assert_eq!(queued[0].1.presets, vec![crate::net_policy::Preset::ClaudeCode]);
        assert_eq!(queued[0].1.domains, vec!["example.com".to_string()]);
    }

    #[cfg(not(feature = "gui"))]
    #[test]
    fn net_allow_endpoint_rejects_unknown_preset() {
        let (port, _state, token) = spawn_server();
        let body_in = r#"{"presets":["bogus"]}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/net-allow HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body_in}",
                body_in.len(),
            ),
        );
        assert_eq!(status_code(&resp), 400);
    }

    #[cfg(not(feature = "gui"))]
    #[test]
    fn net_allow_endpoint_empty_clears() {
        let (port, _state, token) = spawn_server();
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/net-allow HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\n\r\n{{}}"
            ),
        );
        assert_eq!(status_code(&resp), 200);
        assert!(
            body(&resp).contains("\"allowlist_active\":false"),
            "body: {}",
            body(&resp)
        );
    }

    // On the GUI edition the same route must NOT pretend to work: it can't
    // install nftables, so it refuses with 501 and queues nothing, rather than
    // returning 200/allowlist_active and silently enforcing nothing.
    #[cfg(feature = "gui")]
    #[test]
    fn net_allow_endpoint_refused_on_gui() {
        let (port, state, token) = spawn_server();
        let body_in = r#"{"presets":["claude-code"],"domains":["example.com"]}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/net-allow HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body_in}",
                body_in.len(),
            ),
        );
        assert_eq!(status_code(&resp), 501, "GUI must refuse net-allow, not fake success");
        let queued = {
            let s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.pending_net_allow_changes.clone()
        };
        assert!(
            queued.is_empty(),
            "GUI must not queue an allowlist change it can't apply"
        );
    }

    // ssh-agent is a headless-daemon feature (the GUI spawn path isn't wired).
    #[cfg(not(feature = "gui"))]
    #[test]
    fn ssh_agent_endpoint_enable_returns_state_and_queues() {
        let (port, state, token) = spawn_server();
        let body_in = r#"{"enabled":true,"key":"/var/lib/tab-atelier/id_ed25519"}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/ssh-agent HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body_in}",
                body_in.len(),
            ),
        );
        assert_eq!(status_code(&resp), 200);
        assert!(body(&resp).contains("\"ssh_agent\":true"), "body: {}", body(&resp));
        let queued = {
            let s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.pending_ssh_agent_changes.clone()
        };
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].0, "tab-a");
        assert_eq!(
            queued[0].1.as_ref().and_then(|c| c.key.as_deref()),
            Some("/var/lib/tab-atelier/id_ed25519")
        );
    }

    // Disabling queues a `None` config — the drain reaps the agent and respawns.
    #[cfg(not(feature = "gui"))]
    #[test]
    fn ssh_agent_endpoint_disable_queues_none() {
        let (port, state, token) = spawn_server();
        let body_in = r#"{"enabled":false}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/ssh-agent HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body_in}",
                body_in.len(),
            ),
        );
        assert_eq!(status_code(&resp), 200);
        assert!(body(&resp).contains("\"ssh_agent\":false"), "body: {}", body(&resp));
        let queued = {
            let s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.pending_ssh_agent_changes.clone()
        };
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].0, "tab-a");
        assert!(queued[0].1.is_none(), "disable must queue None (reap)");
    }

    #[cfg(not(feature = "gui"))]
    #[test]
    fn ssh_agent_endpoint_unknown_tab_404() {
        let (port, _state, token) = spawn_server();
        let body_in = r#"{"enabled":true}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/does-not-exist/ssh-agent HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body_in}",
                body_in.len(),
            ),
        );
        assert_eq!(status_code(&resp), 404);
    }

    // The GUI edition can't manage per-tab agents, so it refuses with 501 and
    // queues nothing rather than faking success.
    #[cfg(feature = "gui")]
    #[test]
    fn ssh_agent_endpoint_refused_on_gui() {
        let (port, state, token) = spawn_server();
        let body_in = r#"{"enabled":true}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/ssh-agent HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body_in}",
                body_in.len(),
            ),
        );
        assert_eq!(status_code(&resp), 501, "GUI must refuse ssh-agent, not fake success");
        let queued = {
            let s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.pending_ssh_agent_changes.clone()
        };
        assert!(queued.is_empty(), "GUI must not queue a change it can't apply");
    }

    #[test]
    fn env_list_per_tab_masks_secrets_but_shows_flags() {
        let (port, state, token) = spawn_server();
        {
            let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.tabs[0].tab_env.insert("API_KEY".into(), "s3cret".into());
            s.tabs[0].tab_env.insert("DEBUG".into(), "1".into());
            s.tabs[0].tab_env.insert("VERBOSE".into(), "true".into());
            s.tabs[0].tab_env.insert("QUIET".into(), "FALSE".into());
            s.tabs[0]
                .tab_env
                .insert("TAB_ATELIER_API_URL".into(), "http://127.0.0.1:7900".into());
            s.tabs[0]
                .tab_env
                .insert("TAB_ATELIER_API_TOKEN".into(), "tok-secret".into());
        }
        let resp = request(
            port,
            &format!("GET /tabs/by-id/tab-a/env HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 200);
        let b = body(&resp);
        // Secret masked; boolean-ish flags (incl. case-insensitive true/false)
        // pass through; the raw secret never appears.
        assert!(b.contains(r#""API_KEY":"******""#), "secret must be masked: {b}");
        assert!(b.contains(r#""DEBUG":"1""#), "flag shown: {b}");
        assert!(b.contains(r#""VERBOSE":"true""#), "flag shown: {b}");
        assert!(b.contains(r#""QUIET":"FALSE""#), "case-insensitive flag shown: {b}");
        assert!(
            b.contains(r#""TAB_ATELIER_API_URL":"http://127.0.0.1:7900""#),
            "shown env value passes through: {b}"
        );
        assert!(
            b.contains(r#""TAB_ATELIER_API_TOKEN":"******""#),
            "token form stays masked: {b}"
        );
        assert!(!b.contains("s3cret"), "value must not leak: {b}");
        assert!(!b.contains("tok-secret"), "token must not leak: {b}");
    }

    #[test]
    fn env_list_global_masks_secrets_but_shows_flags() {
        let (port, _state, token) = spawn_server();
        // Apply directly to the global map (the POST only queues a drain that
        // runs in the main loop, absent from this test harness).
        let mut g = std::collections::BTreeMap::new();
        g.insert("GLOBAL_SECRET".to_string(), "hunter2".to_string());
        g.insert("FEATURE_X".to_string(), "0".to_string());
        crate::set_tab_env_global(g);
        let resp = request(
            port,
            &format!("GET /env HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 200);
        let b = body(&resp);
        assert!(b.contains(r#""GLOBAL_SECRET":"******""#), "secret masked: {b}");
        assert!(b.contains(r#""FEATURE_X":"0""#), "flag shown: {b}");
        assert!(!b.contains("hunter2"), "value must not leak: {b}");
    }

    #[test]
    fn env_list_per_tab_unknown_tab_404() {
        let (port, _state, token) = spawn_server();
        let resp = request(
            port,
            &format!("GET /tabs/by-id/does-not-exist/env HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 404);
    }

    #[test]
    fn method_not_allowed_on_tab_index() {
        let (port, _, token) = spawn_server();
        let resp = request(
            port,
            &format!("PATCH /tabs/0 HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 405);
    }

    #[test]
    fn not_found_unknown_path() {
        let (port, _, token) = spawn_server();
        let resp = request(
            port,
            &format!("GET /unknown HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 404);
        assert!(body(&resp).contains("not found"));
    }

    #[test]
    fn query_token_is_rejected_and_header_token_works() {
        let (port, _, token) = spawn_server();
        let resp = request(port, &format!("GET /tabs?foo=bar&token={token}&baz=1 HTTP/1.1\r\n\r\n"));
        assert_eq!(status_code(&resp), 401);
        let resp = request(
            port,
            &format!("GET /tabs?foo=bar HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 200);
    }

    #[test]
    fn activate_requires_auth() {
        let (port, _, _) = spawn_server();
        let resp = request(port, "POST /tabs/0/activate HTTP/1.1\r\n\r\n");
        assert_eq!(status_code(&resp), 401);
    }

    #[test]
    fn send_input_success() {
        let (port, state, token) = spawn_server();
        let payload = "ls -la\n";
        let resp = request(
            port,
            &format!(
                "POST /tabs/0/input HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{}",
                payload.len(),
                payload
            ),
        );
        assert_eq!(status_code(&resp), 200);
        let json: serde_json::Value = serde_json::from_str(body(&resp)).unwrap();
        assert_eq!(json["sent"], payload.len());
        let pending = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_input
            .clone();
        assert_eq!(pending, vec![(0_usize, payload.as_bytes().to_vec())]);
    }

    #[test]
    fn send_input_empty_body() {
        let (port, state, token) = spawn_server();
        let resp = request(
            port,
            &format!("POST /tabs/0/input HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 200);
        let json: serde_json::Value = serde_json::from_str(body(&resp)).unwrap();
        assert_eq!(json["sent"], 0);
        let pending = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_input
            .clone();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].1.is_empty());
    }

    #[test]
    fn send_input_out_of_range() {
        let (port, _, token) = spawn_server();
        let resp = request(
            port,
            &format!("POST /tabs/99/input HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 1\r\n\r\nx"),
        );
        assert_eq!(status_code(&resp), 404);
    }

    #[test]
    fn get_tab_output_success() {
        let (port, _, token) = spawn_server();
        let resp = request(
            port,
            &format!("GET /tabs/0/output HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 200);
        let b = body(&resp);
        assert_eq!(b, "$ ls\nfoo bar baz");
    }

    #[test]
    fn get_tab_output_empty() {
        let (port, _, token) = spawn_server();
        let resp = request(
            port,
            &format!("GET /tabs/1/output HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 200);
        assert_eq!(body(&resp), "");
    }

    #[test]
    fn get_tab_output_out_of_range() {
        let (port, _, token) = spawn_server();
        let resp = request(
            port,
            &format!("GET /tabs/99/output HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 404);
    }

    #[test]
    fn get_tab_output_requires_auth() {
        let (port, _, _) = spawn_server();
        let resp = request(port, "GET /tabs/0/output HTTP/1.1\r\n\r\n");
        assert_eq!(status_code(&resp), 401);
    }

    #[test]
    fn get_tab_output_lines_param_tails() {
        let (port, state, token) = spawn_server();
        let full: String = (1..=10).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        {
            let mut snap = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            snap.tabs[0].output_crc = crate::crc32(full.as_bytes());
            snap.tabs[0].output = full.into();
        }
        let resp = request(
            port,
            &format!("GET /tabs/0/output?lines=3 HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 200);
        assert_eq!(body(&resp), "line 8\nline 9\nline 10");
    }

    #[test]
    fn get_tab_output_lines_param_larger_than_buffer_returns_all() {
        let (port, _, token) = spawn_server();
        let resp = request(
            port,
            &format!("GET /tabs/0/output?lines=99 HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 200);
        assert_eq!(body(&resp), "$ ls\nfoo bar baz");
    }

    #[test]
    fn send_input_binary_bytes() {
        // ctrl-c (0x03) + newline (0x0a)
        let (port, state, token) = spawn_server();
        let payload: &[u8] = &[0x03, 0x0a];
        let header = format!(
            "POST /tabs/1/input HTTP/1.1\r\nAuthorization: Bearer {token}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            payload.len()
        );
        let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        stream.write_all(header.as_bytes()).unwrap();
        stream.write_all(payload).unwrap();
        let mut buf = String::new();
        let _ = stream.read_to_string(&mut buf);
        assert_eq!(status_code(&buf), 200);
        let pending = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_input
            .clone();
        assert_eq!(pending, vec![(1_usize, vec![0x03_u8, 0x0a])]);
    }

    /// Like `request` but returns the full raw response bytes — needed
    /// when the server might respond with gzip-encoded body.
    fn request_bytes(port: u16, req: &str) -> Vec<u8> {
        let req = add_close_header(req);
        let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        stream.write_all(req.as_bytes()).unwrap();
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf);
        buf
    }

    /// Split a raw response into its header block (text) and body bytes.
    fn split_response(bytes: &[u8]) -> (String, Vec<u8>) {
        let sep = b"\r\n\r\n";
        let idx = bytes.windows(4).position(|w| w == sep).unwrap_or(bytes.len());
        let headers = String::from_utf8_lossy(&bytes[..idx]).into_owned();
        let body = if idx + 4 <= bytes.len() {
            bytes[idx + 4..].to_vec()
        } else {
            Vec::new()
        };
        (headers, body)
    }

    fn header_value<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
        let prefix = format!("{}: ", name.to_lowercase());
        headers
            .lines()
            .find(|l| l.to_lowercase().starts_with(&prefix))
            .map(|l| l[prefix.len()..].trim())
    }

    fn ungzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Read as _;
        let mut dec = flate2::read::GzDecoder::new(bytes);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).unwrap();
        out
    }

    /// Helper to populate a tab with a large enough scrollback that the
    /// gzip path kicks in (we threshold at 4 KB).
    fn fill_output(state: &Arc<Mutex<TabSnapshot>>, idx: usize, content: &str) {
        let mut snap = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        snap.tabs[idx].output_crc = crate::crc32(content.as_bytes());
        snap.tabs[idx].output = content.into();
        snap.invalidate_tabs(); // invalidate /tabs cache
    }

    #[test]
    fn output_gzip_when_accept_encoding_offered() {
        let (port, state, token) = spawn_server();
        let big = "x".repeat(8000); // > 4 KB threshold
        fill_output(&state, 0, &big);

        let raw = request_bytes(
            port,
            &format!("GET /tabs/0/output HTTP/1.1\r\nAuthorization: Bearer {token}\r\nAccept-Encoding: gzip\r\n\r\n"),
        );
        let (headers, body) = split_response(&raw);
        assert!(headers.starts_with("HTTP/1.1 200 OK"), "got: {headers}");
        assert_eq!(header_value(&headers, "content-encoding"), Some("gzip"));
        assert!(header_value(&headers, "etag").is_some());
        let decoded = ungzip(&body);
        assert_eq!(decoded.len(), big.len(), "decoded size matches original");
    }

    #[test]
    fn output_returns_200_even_with_matching_if_none_match() {
        // /output (and /stream) are live-polling endpoints whose
        // mutable state lives in response HEADERS (X-Tab-Locked,
        // X-Agent-State, …). Returning 304 on an idle poll would
        // ship updated headers but browsers vary on whether
        // fetch() exposes 304 headers — mid-session unlock would
        // not always reach the JS until a manual reload. So we
        // force 200 even when the body's ETag matches, trading a
        // few KB of repeated headers for live state correctness.
        let (port, state, token) = spawn_server();
        let big = "y".repeat(8000);
        fill_output(&state, 0, &big);

        let raw = request_bytes(
            port,
            &format!("GET /tabs/0/output HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, _) = split_response(&raw);
        let etag = header_value(&h, "etag").unwrap().trim_matches('"').to_string();
        // Second request matches the previous ETag — must still be 200.
        let raw2 = request_bytes(
            port,
            &format!(
                "GET /tabs/0/output HTTP/1.1\r\nAuthorization: Bearer {token}\r\nIf-None-Match: \"{etag}\"\r\n\r\n"
            ),
        );
        let (h2, _) = split_response(&raw2);
        assert!(
            h2.starts_with("HTTP/1.1 200"),
            "expected 200 (no 304 on /output), got: {h2}"
        );
    }

    #[test]
    fn upload_to_locked_tab_returns_423() {
        let (port, state, token) = spawn_server();
        let cwd = tempfile::tempdir().unwrap();
        {
            let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.tabs[0].cwd = Some(cwd.path().to_string_lossy().into());
            s.tabs[0].locked = true;
            s.invalidate_tabs();
        }
        let body = b"blocked";
        let raw = request_bytes(
            port,
            &format!(
                "POST /tabs/0/files?name=blocked.txt HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                std::str::from_utf8(body).unwrap()
            ),
        );
        let (h, _) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 423"), "expected 423 Locked, got: {h}");
        // File must NOT have landed.
        assert!(
            !cwd.path().join("inbox").join("blocked.txt").exists(),
            "locked tab must refuse the upload before write"
        );
    }

    #[test]
    fn output_patching_returns_suffix_when_crc_matches() {
        let (port, state, token) = spawn_server();
        let prefix = "$ ls\nfoo bar baz\n";
        let suffix = "$ pwd\n/home/user\n";
        let full = format!("{prefix}{suffix}");
        fill_output(&state, 0, &full);

        let prefix_crc = format!("{:08x}", crate::crc32(prefix.as_bytes()));
        let raw = request_bytes(
            port,
            &format!(
                "GET /tabs/0/output?since={}&crc={prefix_crc} HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n",
                prefix.len()
            ),
        );
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        assert_eq!(
            header_value(&h, "x-output-start"),
            Some(prefix.len().to_string().as_str())
        );
        assert_eq!(
            header_value(&h, "x-output-length"),
            Some(full.len().to_string().as_str())
        );
        assert_eq!(b, suffix.as_bytes(), "body must be just the suffix");
    }

    #[test]
    fn output_patching_falls_back_when_crc_mismatches() {
        let (port, state, token) = spawn_server();
        let full = "$ ls\nfoo bar baz\n$ pwd\n/home/user\n".to_string();
        fill_output(&state, 0, &full);

        // Stale CRC (claims first 10 bytes were "different" by 1).
        let bogus_crc = format!("{:08x}", crate::crc32(b"different"));
        let raw = request_bytes(
            port,
            &format!("GET /tabs/0/output?since=10&crc={bogus_crc} HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"));
        assert_eq!(header_value(&h, "x-output-start"), Some("0"));
        assert_eq!(b, full.as_bytes(), "body must be the full output");
    }

    fn set_agent_state(state: &Arc<Mutex<TabSnapshot>>, idx: usize, snap: Option<crate::AgentStateSnapshot>) {
        let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        s.tabs[idx].agent_state = snap;
        s.invalidate_tabs();
    }

    #[test]
    fn output_emits_no_agent_headers_when_no_agent_attached() {
        let (port, state, token) = spawn_server();
        fill_output(&state, 0, "hello\n");
        let raw = request_bytes(
            port,
            &format!("GET /tabs/0/output HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, _) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        assert!(
            header_value(&h, "x-agent-state").is_none(),
            "no agent attached → header must be omitted"
        );
        assert!(header_value(&h, "x-agent-label").is_none(), "no label without state");
    }

    #[test]
    fn output_emits_agent_state_header_for_each_variant() {
        let (port, state, token) = spawn_server();
        fill_output(&state, 0, "x\n");
        for (variant, expected) in [
            (crate::AgentState::Thinking, "thinking"),
            (crate::AgentState::Waiting, "waiting"),
            (crate::AgentState::Error, "error"),
        ] {
            set_agent_state(
                &state,
                0,
                Some(crate::AgentStateSnapshot {
                    state: variant,
                    label: None,
                    updated_at: std::time::Instant::now(),
                }),
            );
            let raw = request_bytes(
                port,
                &format!("GET /tabs/0/output HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
            );
            let (h, _) = split_response(&raw);
            assert_eq!(
                header_value(&h, "x-agent-state"),
                Some(expected),
                "variant {variant:?} → header {expected:?}"
            );
            // No label set → label header must be absent.
            assert!(header_value(&h, "x-agent-label").is_none());
        }
    }

    #[test]
    fn output_percent_encodes_non_ascii_label() {
        let (port, state, token) = spawn_server();
        fill_output(&state, 0, "x\n");
        // Label contains accented chars + an embedded newline (must be
        // dropped via the sanitiser) + a `%` (must be percent-encoded
        // since it's our escape char).
        set_agent_state(
            &state,
            0,
            Some(crate::AgentStateSnapshot {
                state: crate::AgentState::Thinking,
                label: Some("tool: Crédités\nx 100%".into()),
                updated_at: std::time::Instant::now(),
            }),
        );
        let raw = request_bytes(
            port,
            &format!("GET /tabs/0/output HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, _) = split_response(&raw);
        let label = header_value(&h, "x-agent-label").expect("label header present");
        // Strict-ASCII on the wire.
        assert!(
            label.bytes().all(|b| (0x20..=0x7e).contains(&b)),
            "label must be strict-ASCII on the wire, got: {label:?}"
        );
        // Decoding round-trips to the cleaned label (the `\n` percent-
        // encodes to `%0A`, the `%` to `%25`, `é` to `%C3%A9`).
        assert!(label.contains("%C3%A9"), "accent encoded: {label}");
        assert!(label.contains("%25"), "% encoded: {label}");
        assert!(label.contains("%0A"), "newline encoded: {label}");
    }

    #[test]
    fn view_escapes_script_breakout_in_tab_name() {
        // Regression: a tab name containing `</script>` must not break
        // out of the inline <script> bootstrap in /view (the viewer's
        // CSP allows 'unsafe-inline', so an injected script would run).
        // serde_json alone does not escape `<`/`>`, so we re-escape.
        let (port, state, token) = spawn_server();
        {
            let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.tabs[0].name = "</script><script>alert(1)</script>".into();
        }
        let raw = request_bytes(
            port,
            &format!("GET /tabs/0/view HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        let body = String::from_utf8_lossy(&b);
        // The attacker's raw breakout sequence must not survive verbatim.
        assert!(
            !body.contains("</script><script>alert(1)</script>"),
            "tab name broke out of the script context"
        );
        // It must appear unicode-escaped inside the JS string literal.
        assert!(
            body.contains("\\u003c/script\\u003e\\u003cscript\\u003ealert(1)\\u003c/script\\u003e"),
            "tab name was not JS-unicode-escaped in the bootstrap"
        );
    }

    #[test]
    fn view_html_embeds_build_hash_placeholder_substituted() {
        // Sanity: the template includes `const BUILD_HASH = "..."`
        // and after substitution the value is the current
        // BUILD_HASH. Catches a future template rename that loses
        // the wiring.
        let (port, state, token) = spawn_server();
        // /view needs a share token on the path; mint one for tab 0.
        {
            let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.tabs[0].share_token_rw = "view-token".into();
        }
        let raw = request_bytes(
            port,
            &format!("GET /tabs/by-id/tab-a/view HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        let body = String::from_utf8_lossy(&b);
        assert!(
            !body.contains("__BUILD_HASH__"),
            "template placeholder must be substituted everywhere, not left raw"
        );
        let hash = crate::api::BUILD_HASH;
        let bootstrap = format!(r#"buildHash: "{hash}""#);
        assert!(
            body.contains(&bootstrap),
            "bootstrap missing buildHash — looked for {bootstrap:?}"
        );
        // The cache-buster `?version=<hash>` lives in the <link> /
        // <script> tags pointing at /assets/main.{css,js}. Without
        // it a stale cached main.js would survive a deb upgrade.
        let css_url = format!("/assets/main.css?version={hash}");
        let js_url = format!("/assets/main.js?version={hash}");
        assert!(
            body.contains(&css_url),
            "main.css cache-buster missing — looked for {css_url:?}"
        );
        assert!(
            body.contains(&js_url),
            "main.js cache-buster missing — looked for {js_url:?}"
        );
    }

    #[test]
    fn view_asset_refs_are_relative_to_mount_prefix() {
        // Regression: assets were referenced with absolute `/assets/...`
        // URLs, which bypass any reverse-proxy mount prefix (the proxy
        // strips the prefix before the request reaches us) and 404 the
        // viewer's CSS/JS. They must be server-rendered as a relative
        // hop back to the mount root instead.
        //
        // Document `/tabs/0/view` lives in directory `<prefix>/tabs/0/`,
        // so `../../` climbs to `<prefix>/`; `/tabs/by-id/<uuid>/view`
        // needs one more hop (`../../../`).
        let (port, _state, token) = spawn_server();
        for (req_path, want_prefix) in [("/tabs/0/view", "../../"), ("/tabs/by-id/tab-a/view", "../../../")] {
            let raw = request_bytes(
                port,
                &format!("GET {req_path} HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
            );
            let (h, b) = split_response(&raw);
            assert!(h.starts_with("HTTP/1.1 200"), "{req_path} got: {h}");
            let body = String::from_utf8_lossy(&b);
            assert!(
                !body.contains("__ASSET_PREFIX__"),
                "{req_path}: asset-prefix placeholder left unsubstituted"
            );
            // Every asset reference must carry the relative prefix.
            for asset in [
                "assets/xterm-6.0.0.css",
                "assets/main.css?version=",
                "assets/xterm-6.0.0.js",
                "assets/xterm-unicode11-6.0.0.js",
                "assets/main.js?version=",
            ] {
                let want = format!("{want_prefix}{asset}");
                assert!(body.contains(&want), "{req_path}: missing relative asset ref {want:?}");
            }
            // No absolute `/assets/...` references survive in the markup —
            // those are exactly what breaks behind a prefix.
            assert!(
                !body.contains("href=\"/assets/") && !body.contains("src=\"/assets/"),
                "{req_path}: absolute /assets/ reference would bypass the mount prefix"
            );
        }
    }

    #[test]
    fn main_css_font_url_is_relative() {
        // The bundled symbol font is fetched from inside main.css, which
        // the browser resolves against the stylesheet's own URL
        // (`<prefix>/assets/main.css`). An absolute `url('/assets/...')`
        // would bypass the mount prefix exactly like the share-link bug,
        // so it must stay a bare relative sibling reference.
        assert!(
            MAIN_CSS.contains("url('term-symbols.woff2')"),
            "main.css must reference the font relatively"
        );
        assert!(
            !MAIN_CSS.contains("url('/assets/"),
            "main.css must not reference the font with an absolute /assets/ URL"
        );
    }

    #[test]
    fn main_assets_serve_unauthenticated_with_immutable_cache() {
        let (port, _state, _token) = spawn_server();
        // Both /assets/main.js and /assets/main.css must serve
        // without an Authorization header (the share viewer needs
        // them BEFORE the JS reads the URL token), and both must
        // carry the immutable cache header because the cache key
        // is invalidated via ?version=<hash>.
        for (req_path, want_ctype, expected_substr) in [
            ("/assets/main.js", "application/javascript; charset=utf-8", "TAB.key"),
            ("/assets/main.css", "text/css; charset=utf-8", "var(--tab-bg)"),
        ] {
            let raw = request_bytes(port, &format!("GET {req_path} HTTP/1.1\r\n\r\n"));
            let (h, b) = split_response(&raw);
            assert!(h.starts_with("HTTP/1.1 200"), "{req_path} got: {h}");
            assert_eq!(
                header_value(&h, "content-type"),
                Some(want_ctype),
                "wrong type for {req_path}"
            );
            assert!(
                header_value(&h, "cache-control").unwrap_or("").contains("immutable"),
                "{req_path} expected immutable cache, got: {h}"
            );
            assert!(
                std::str::from_utf8(&b).unwrap_or("").contains(expected_substr),
                "{req_path} body should contain {expected_substr:?}"
            );
        }
    }

    fn make_cwd_with_outbox(files: &[(&str, &[u8])]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let outbox = dir.path().join("outbox");
        std::fs::create_dir_all(&outbox).unwrap();
        for (name, content) in files {
            std::fs::write(outbox.join(name), content).unwrap();
        }
        dir
    }

    #[test]
    fn vendor_xterm_assets_serve_unauthenticated_with_immutable_cache() {
        let (port, _state, _token) = spawn_server();
        // No Authorization header at all — must still get 200.
        let raw = request_bytes(port, "GET /assets/xterm-6.0.0.js HTTP/1.1\r\n\r\n");
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        assert_eq!(
            header_value(&h, "content-type"),
            Some("application/javascript; charset=utf-8"),
        );
        assert!(
            header_value(&h, "cache-control").unwrap_or("").contains("immutable"),
            "expected immutable cache, got: {h}"
        );
        // Body sanity — first byte of the UMD wrapper xterm.js ships with.
        assert!(b.starts_with(b"!function"), "first bytes: {:?}", &b[..b.len().min(40)]);

        let raw = request_bytes(port, "GET /assets/xterm-6.0.0.css HTTP/1.1\r\n\r\n");
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        assert_eq!(header_value(&h, "content-type"), Some("text/css; charset=utf-8"));
        // CSS opens with the copyright banner.
        assert!(
            std::str::from_utf8(&b).unwrap_or("").contains("xterm.js"),
            "css body must reference xterm.js in its banner"
        );

        // Unicode 11 addon — same unauthenticated, immutable-cache contract.
        let raw = request_bytes(port, "GET /assets/xterm-unicode11-6.0.0.js HTTP/1.1\r\n\r\n");
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        assert_eq!(
            header_value(&h, "content-type"),
            Some("application/javascript; charset=utf-8"),
        );
        assert!(
            std::str::from_utf8(&b).unwrap_or("").contains("Unicode11Addon"),
            "unicode11 body must expose the Unicode11Addon global"
        );
    }

    #[test]
    fn every_response_carries_x_robots_tag_noindex() {
        // Crawler-resistance guard: every route must surface
        // `X-Robots-Tag: noindex, ...` so a leaked share URL can't
        // get scraped into search results. Touch one route of each
        // shape — etag (output), JSON (tabs), error (401) — to
        // cover the three response-helper code paths.
        let (port, _state, token) = spawn_server();

        for (req, label) in [
            (
                format!("GET /tabs/0/output HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
                "output (cached reply)",
            ),
            (
                format!("GET /tabs HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
                "tabs (cached reply)",
            ),
            (
                "GET /tabs/0/output HTTP/1.1\r\nAuthorization: Bearer wrong-token\r\n\r\n".to_string(),
                "error 401 (error_json)",
            ),
        ] {
            let raw = request_bytes(port, &req);
            let (h, _) = split_response(&raw);
            let val = header_value(&h, "x-robots-tag")
                .unwrap_or_else(|| panic!("X-Robots-Tag missing on: {label} headers={h:?}"));
            assert!(
                val.contains("noindex"),
                "X-Robots-Tag must contain `noindex` on {label}, got: {val:?}"
            );
        }
    }

    #[test]
    fn favicon_and_site_metadata_served_publicly() {
        // Icons / robots.txt / manifest must be served WITHOUT a token (a
        // browser fetching /favicon.ico must never get a 401) and with the
        // right content-type.
        let (port, _state, _token) = spawn_server();
        for (req, want_ctype, want_in_body) in [
            ("GET /favicon.ico HTTP/1.1\r\n\r\n", "image/x-icon", None),
            ("GET /favicon.svg HTTP/1.1\r\n\r\n", "image/svg+xml", Some("<svg")),
            ("GET /favicon-32x32.png HTTP/1.1\r\n\r\n", "image/png", Some("PNG")),
            ("GET /apple-touch-icon.png HTTP/1.1\r\n\r\n", "image/png", Some("PNG")),
            ("GET /icon-512.png HTTP/1.1\r\n\r\n", "image/png", None),
            (
                "GET /site.webmanifest HTTP/1.1\r\n\r\n",
                "application/manifest+json",
                Some("icon-512.png"),
            ),
            ("GET /robots.txt HTTP/1.1\r\n\r\n", "text/plain", Some("Disallow: /")),
        ] {
            let raw = request_bytes(port, req);
            let (h, body) = split_response(&raw);
            assert!(
                h.lines().next().is_some_and(|l| l.contains("200")),
                "want 200 for {req:?}, got: {}",
                h.lines().next().unwrap_or("")
            );
            let ctype = header_value(&h, "content-type").unwrap_or_default();
            assert!(ctype.contains(want_ctype), "content-type for {req:?}: {ctype:?}");
            assert!(!body.is_empty(), "empty body for {req:?}");
            if let Some(needle) = want_in_body {
                assert!(
                    String::from_utf8_lossy(&body).contains(needle),
                    "body of {req:?} missing {needle:?}"
                );
            }
        }
    }

    #[test]
    fn outbox_endpoint_lists_files_recursively_with_relative_paths() {
        let (port, state, token) = spawn_server();
        let cwd = make_cwd_with_outbox(&[("zulu.bin", b"zz"), ("alpha.txt", b"a")]);
        // A subfolder with a file: now surfaced with a relative `path` so
        // the viewer can render it in tree mode (it used to be skipped).
        let sub = cwd.path().join("outbox").join("reports");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("q1.csv"), b"xyz").unwrap();
        {
            let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.tabs[0].cwd = Some(cwd.path().to_string_lossy().into());
            s.invalidate_tabs();
        }
        let raw = request_bytes(
            port,
            &format!("GET /tabs/0/outbox HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        let parsed: serde_json::Value = serde_json::from_slice(&b).unwrap();
        let files = parsed["files"].as_array().expect("files array");
        // Sorted by relative path: root files (alpha, zulu) plus the nested
        // one under its folder prefix, interleaved alphabetically.
        let paths: Vec<&str> = files.iter().filter_map(|f| f["path"].as_str()).collect();
        assert_eq!(paths, vec!["alpha.txt", "reports/q1.csv", "zulu.bin"]);
        // `name` stays the basename (display + the browser download attr).
        let nested = files
            .iter()
            .find(|f| f["path"].as_str() == Some("reports/q1.csv"))
            .expect("nested file listed");
        assert_eq!(nested["name"].as_str(), Some("q1.csv"));
        assert_eq!(nested["size"].as_u64(), Some(3));
    }

    #[test]
    fn upload_atomic_write_and_returns_201() {
        let (port, state, token) = spawn_server();
        let cwd = tempfile::tempdir().unwrap();
        {
            let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.tabs[0].cwd = Some(cwd.path().to_string_lossy().into());
            s.invalidate_tabs();
        }
        let body = b"hello upload";
        let raw = request_bytes(
            port,
            &format!(
                "POST /tabs/0/files?name=hello.txt HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                std::str::from_utf8(body).unwrap()
            ),
        );
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 201"), "expected 201 Created, got: {h}");
        let parsed: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(parsed["bytes"].as_u64(), Some(body.len() as u64));
        let dest = cwd.path().join("inbox").join("hello.txt");
        let got = std::fs::read(&dest).unwrap();
        assert_eq!(got, body);
        // The staging file MUST be cleaned up by the atomic rename.
        let staging = cwd.path().join("inbox").join(".hello.txt.tmp");
        assert!(!staging.exists(), "staging .tmp file should be gone after rename");
    }

    #[test]
    fn download_emits_rfc5987_filename_and_nosniff() {
        let (port, state, token) = spawn_server();
        let cwd = make_cwd_with_outbox(&[("R\u{e9}sum\u{e9} report.txt", b"hi")]);
        {
            let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.tabs[0].cwd = Some(cwd.path().to_string_lossy().into());
            s.invalidate_tabs();
        }
        let raw = request_bytes(
            port,
            &format!(
                "GET /tabs/0/files?path=outbox/R%C3%A9sum%C3%A9%20report.txt&download=1 HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"
            ),
        );
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        assert_eq!(b, b"hi");
        let disp = header_value(&h, "content-disposition").expect("content-disposition");
        assert!(
            disp.contains("filename*=UTF-8''R%C3%A9sum%C3%A9%20report.txt"),
            "RFC 5987 filename* present, got: {disp}"
        );
        assert!(disp.contains("filename=\""), "ASCII fallback also present, got: {disp}");
        assert_eq!(
            header_value(&h, "x-content-type-options"),
            Some("nosniff"),
            "nosniff guards against in-browser rendering of uploaded HTML"
        );
    }

    #[test]
    fn outbox_documents_render_as_html_and_pdf_and_inline_raw_serves_content_type() {
        let (port, state, token) = spawn_server();
        let cwd = make_cwd_with_outbox(&[
            ("report.md", b"# Rapport\n\n**fort**\n\n![img](chart.png)\n"),
            ("chart.png", b"\x89PNG\r\n\x1a\n"),
            (
                "page.html",
                b"<!DOCTYPE html><html><body><h1>Page</h1><img src=\"chart.png\"></body></html>",
            ),
            ("note.txt", b"plain"),
            ("style.css", b"body{}"),
            (
                "change.diff",
                b"diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old\n+new\n",
            ),
        ]);
        {
            let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.tabs[0].cwd = Some(cwd.path().to_string_lossy().into());
            s.invalidate_tabs();
        }
        // Markdown viewed as HTML: server-rendered page with rewritten image URL and toolbar.
        let raw = request_bytes(
            port,
            &format!("GET /tabs/0/outbox/report.md?view=html HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        assert!(
            header_value(&h, "content-type")
                .unwrap_or_default()
                .contains("text/html")
        );
        let html = String::from_utf8_lossy(&b);
        assert!(html.contains("<strong>fort</strong>"));
        assert!(html.contains("ta-tools"));
        assert!(
            html.contains("../files?path=outbox%2Fchart.png"),
            "markdown image is rewritten relative to the path-addressed viewer: {html}"
        );
        // HTML document: original markup kept, toolbar injected.
        let raw = request_bytes(
            port,
            &format!("GET /tabs/0/outbox/page.html?view=html HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        let page = String::from_utf8_lossy(&b);
        assert!(page.contains("<h1>Page</h1>"));
        assert!(page.contains("ta-tools"));
        assert!(!page.contains("Download PDF"));
        // Diff documents render through delta, with no PDF icon.
        let raw = request_bytes(
            port,
            &format!("GET /tabs/0/outbox/change.diff?view=html HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        let diff_page = String::from_utf8_lossy(&b);
        assert!(diff_page.contains("class=\"delta"));
        assert!(!diff_page.contains("Download PDF"));
        // Markdown renders to PDF; the attachment is named after the source.
        let raw = request_bytes(
            port,
            &format!("GET /tabs/0/outbox/report.md?view=pdf HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got {h}");
        assert_eq!(header_value(&h, "content-type"), Some("application/pdf"));
        assert_eq!(
            header_value(&h, "content-disposition"),
            Some("attachment; filename=\"report.pdf\"")
        );
        assert!(b.starts_with(b"%PDF-"));
        // HTML and diff documents cannot be rendered to PDF.
        for name in ["page.html", "change.diff"] {
            let raw = request_bytes(
                port,
                &format!("GET /tabs/0/outbox/{name}?view=pdf HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
            );
            let (h, _b) = split_response(&raw);
            assert!(h.starts_with("HTTP/1.1 415"), "{name}: got {h}");
        }
        // Inline subresource allowlist: CSS serves with its real content type,
        // no attachment header.
        let raw = request_bytes(
            port,
            &format!("GET /tabs/0/outbox/style.css?inline=1 HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, _b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        assert!(
            header_value(&h, "content-type")
                .unwrap_or_default()
                .contains("text/css")
        );
        assert!(header_value(&h, "content-disposition").is_none());
        // `inline=1` cannot force an attachment-only file inline, neither a
        // Markdown document nor an active HTML upload.
        for name in ["report.md", "page.html"] {
            let raw = request_bytes(
                port,
                &format!("GET /tabs/0/outbox/{name}?inline=1 HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
            );
            let (h, _b) = split_response(&raw);
            assert!(h.starts_with("HTTP/1.1 200"), "{name}: got {h}");
            assert!(
                header_value(&h, "content-disposition")
                    .unwrap_or_default()
                    .starts_with("attachment"),
                "{name}: inline=1 must not bypass the allowlist: {h}"
            );
        }
        // Plain text displays inline by default, without the inline flag.
        let raw = request_bytes(
            port,
            &format!("GET /tabs/0/outbox/note.txt HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, _b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        assert!(
            header_value(&h, "content-type")
                .unwrap_or_default()
                .contains("text/plain")
        );
        assert!(header_value(&h, "content-disposition").is_none());
        // download=1 forces the attachment even for an inline-by-default type.
        let raw = request_bytes(
            port,
            &format!("GET /tabs/0/outbox/note.txt?download=1 HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, _b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        assert!(
            header_value(&h, "content-disposition")
                .unwrap_or_default()
                .starts_with("attachment")
        );
        // Non-document files cannot be viewed as documents.
        let raw = request_bytes(
            port,
            &format!("GET /tabs/0/outbox/note.txt?view=html HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, _b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 415"), "got: {h}");
    }

    #[test]
    fn constant_time_eq_matches_native_equality_on_known_inputs() {
        // Pin the property — equal slices return true, any length
        // mismatch returns false, content mismatch returns false.
        // Doesn't try to measure timing (that's not test-able here);
        // just guards against the function ever being replaced with
        // something that returns the wrong boolean.
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"a", b"a"));
        assert!(constant_time_eq(b"abcdefgh", b"abcdefgh"));
        assert!(!constant_time_eq(b"a", b""));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"abc", b"abd"));
    }

    #[test]
    fn is_safe_hex_color_only_passes_hash_six_hex_digits() {
        assert!(is_safe_hex_color("#002451"));
        assert!(is_safe_hex_color("#ABCDEF"));
        assert!(is_safe_hex_color("#abc123"));
        assert!(!is_safe_hex_color(""));
        assert!(!is_safe_hex_color("#"));
        assert!(!is_safe_hex_color("#12345"));
        assert!(!is_safe_hex_color("#1234567"));
        assert!(!is_safe_hex_color("002451"));
        assert!(!is_safe_hex_color("#xyzxyz"));
        // Critical: must reject content that would break the header
        // line if echoed back into one.
        assert!(!is_safe_hex_color("#ff\r\nX-Inj: 1"));
    }

    #[test]
    fn inbox_listing_with_rw_share_token_returns_200() {
        // Regression: pre-fix, /inbox was not in the share-token
        // action gate and required the master token. Even an RW
        // recipient got 401, which broke the inbox panel for share
        // viewers.
        let (port, state, _master_token) = spawn_server();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join("inbox")).unwrap();
        std::fs::write(cwd.path().join("inbox").join("uploaded.txt"), b"hi").unwrap();
        {
            let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.tabs[0].share_token_rw = "rw-inbox-tok".into();
            s.tabs[0].cwd = Some(cwd.path().to_string_lossy().into());
            s.invalidate_tabs();
        }
        let raw = request_bytes(
            port,
            "GET /tabs/by-id/tab-a/inbox HTTP/1.1\r\nAuthorization: Bearer rw-inbox-tok\r\n\r\n",
        );
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        let parsed: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(parsed["files"][0]["name"].as_str(), Some("uploaded.txt"));
    }

    #[test]
    fn inbox_listing_with_ro_share_token_returns_403() {
        // Policy: RO recipients can watch the screen but shouldn't
        // see what RW collaborators have uploaded to inbox/.
        let (port, state, _master_token) = spawn_server();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join("inbox")).unwrap();
        {
            let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.tabs[0].share_token_ro = "ro-inbox-tok".into();
            s.tabs[0].cwd = Some(cwd.path().to_string_lossy().into());
            s.invalidate_tabs();
        }
        let raw = request_bytes(
            port,
            "GET /tabs/by-id/tab-a/inbox HTTP/1.1\r\nAuthorization: Bearer ro-inbox-tok\r\n\r\n",
        );
        let (h, _) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 403"), "expected 403, got: {h}");
    }

    #[test]
    fn view_response_carries_csp_and_frame_options() {
        // Defense-in-depth: every /view response should refuse
        // iframe-embedding and constrain script/style/connect to
        // the same origin so a future XSS bug can't reach external
        // hosts.
        let (port, state, token) = spawn_server();
        {
            let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.tabs[0].share_token_rw = "view-csp-tok".into();
        }
        let raw = request_bytes(
            port,
            &format!("GET /tabs/by-id/tab-a/view HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, _) = split_response(&raw);
        assert_eq!(header_value(&h, "x-frame-options"), Some("DENY"));
        let csp = header_value(&h, "content-security-policy").unwrap_or("");
        assert!(csp.contains("default-src 'none'"), "CSP must start strict: {csp}");
        assert!(csp.contains("frame-ancestors 'none'"), "frame-ancestors locked: {csp}");
        // The terminal-symbols WOFF2 loads via @font-face; without an
        // explicit font-src it falls back to default-src 'none' and the
        // browser blocks it. Guard the directive so it can't regress.
        assert!(
            csp.contains("font-src 'self'"),
            "font-src must allow same-origin woff2: {csp}"
        );
        assert_eq!(header_value(&h, "referrer-policy"), Some("no-referrer"));
    }

    #[test]
    fn upload_ro_share_token_returns_403() {
        // Read-only share-token tries to POST a file → must 403.
        let (port, state, _master_token) = spawn_server();
        {
            let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.tabs[0].share_token_ro = "ro-token".into();
            s.tabs[0].cwd = Some("/tmp".into());
            s.invalidate_tabs();
        }
        // Use by-id form (share-token auth path requires it).
        let raw = request_bytes(
            port,
            "POST /tabs/by-id/tab-a/files?name=x.txt HTTP/1.1\r\nAuthorization: Bearer ro-token\r\nContent-Length: 0\r\n\r\n",
        );
        let (h, _) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 403"), "expected 403, got: {h}");
    }

    #[test]
    fn download_ro_share_token_allowed() {
        // Read-only share-token can GET files (download is a read).
        let (port, state, _master_token) = spawn_server();
        let cwd = make_cwd_with_outbox(&[("doc.txt", b"hello ro")]);
        {
            let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.tabs[0].share_token_ro = "ro-token-2".into();
            s.tabs[0].cwd = Some(cwd.path().to_string_lossy().into());
            s.invalidate_tabs();
        }
        let raw = request_bytes(
            port,
            "GET /tabs/by-id/tab-a/files?path=outbox/doc.txt HTTP/1.1\r\nAuthorization: Bearer ro-token-2\r\n\r\n",
        );
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        assert_eq!(b, b"hello ro");
    }

    #[test]
    fn delete_tab_works_with_by_id_form() {
        let (port, _state, token) = spawn_server();
        let raw = request_bytes(
            port,
            &format!("DELETE /tabs/by-id/tab-a HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        let parsed: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(parsed["closed"].as_u64(), Some(0));
    }

    #[test]
    fn catbus_metadata_resolves_by_id_form() {
        // Proves the by-id form RESOLVES to the tab: the response is never a
        // resolution error. Whether an agent session is detected (200) or not
        // (404 "no agent session") depends on /proc and is irrelevant here —
        // only the resolution matters, so we assert it's not a "tab not found"
        // / "invalid tab key" miss (keeps the test deterministic).
        let (port, _state, token) = spawn_server();
        let raw = request_bytes(
            port,
            &format!("GET /tabs/by-id/tab-a/catbus HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (_h, b) = split_response(&raw);
        let body = String::from_utf8_lossy(&b);
        assert!(
            !body.contains("tab not found") && !body.contains("invalid tab key"),
            "by-id resolution failed, body: {body}"
        );
    }

    #[test]
    fn outbox_list_works_with_by_id_form_and_ro_share_token() {
        let (port, state, _master_token) = spawn_server();
        let cwd = make_cwd_with_outbox(&[("a.txt", b"a")]);
        {
            let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.tabs[0].share_token_ro = "ro-token-3".into();
            s.tabs[0].cwd = Some(cwd.path().to_string_lossy().into());
            s.invalidate_tabs();
        }
        let raw = request_bytes(
            port,
            "GET /tabs/by-id/tab-a/outbox HTTP/1.1\r\nAuthorization: Bearer ro-token-3\r\n\r\n",
        );
        let (h, b) = split_response(&raw);
        assert!(h.starts_with("HTTP/1.1 200"), "got: {h}");
        let parsed: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(parsed["files"][0]["name"].as_str(), Some("a.txt"));
    }

    #[test]
    fn share_endpoint_issues_per_tab_tokens_not_hmac_tags() {
        let (port, _state, master_token) = spawn_server();
        let (rw_path, ro_path) = share_paths(port, &master_token, "tab-a");

        for (label, path) in [("rw", &rw_path), ("ro", &ro_path)] {
            assert!(
                path.contains("token="),
                "{label} share path must carry a tab token: {path}"
            );
            assert!(
                !path.contains("sig="),
                "{label} share path must not carry an HMAC sig: {path}"
            );
        }
        let rw_token = query_param(&rw_path, "token").expect("rw token");
        let ro_token = query_param(&ro_path, "token").expect("ro token");
        assert!(!rw_token.is_empty() && !ro_token.is_empty());
        assert_ne!(rw_token, ro_token, "rw and ro tokens must differ");
        assert_ne!(rw_token, master_token, "a tab token is never the master token");
        assert_ne!(ro_token, master_token, "a tab token is never the master token");

        for (label, path) in [("rw", &rw_path), ("ro", &ro_path)] {
            let raw = request_bytes(port, &format!("GET {path} HTTP/1.1\r\n\r\n"));
            let (head, _body) = split_response(&raw);
            assert!(
                head.starts_with("HTTP/1.1 200"),
                "{label} share path opens the viewer without a header: {head}"
            );
        }
    }

    #[test]
    fn tab_access_uses_token_query_and_keeps_ro_scope() {
        let (port, state, master_token) = spawn_server();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join("outbox")).unwrap();
        {
            let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.tabs[0].cwd = Some(cwd.path().to_string_lossy().into());
            s.invalidate_tabs();
        }
        let (rw_path, ro_path) = share_paths(port, &master_token, "tab-a");
        let rw_token = query_param(&rw_path, "token").expect("rw token");
        let ro_token = query_param(&ro_path, "token").expect("ro token");

        // Both tokens read the tab; board/terminal routes accept ?token=.
        for (label, token) in [("rw", &rw_token), ("ro", &ro_token)] {
            let raw = request_bytes(
                port,
                &format!("GET /tabs/by-id/tab-a/output?token={token} HTTP/1.1\r\n\r\n"),
            );
            let (head, _) = split_response(&raw);
            assert!(head.starts_with("HTTP/1.1 200"), "{label} token reads output: {head}");
        }
        let raw = request_bytes(
            port,
            "GET /tabs/by-id/tab-a/output?token=not-a-real-token HTTP/1.1\r\n\r\n",
        );
        let (head, _) = split_response(&raw);
        assert!(head.starts_with("HTTP/1.1 401"), "bogus ?token= is rejected: {head}");

        // RO token cannot upload; RW token can.
        let raw = request_bytes(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/files?name=ro.txt&token={ro_token} HTTP/1.1\r\nContent-Length: 2\r\n\r\nhi"
            ),
        );
        let (head, _) = split_response(&raw);
        assert!(head.starts_with("HTTP/1.1 403"), "ro token must not upload: {head}");
        let raw = request_bytes(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/files?name=rw.txt&token={rw_token} HTTP/1.1\r\nContent-Length: 2\r\n\r\nhi"
            ),
        );
        let (head, _) = split_response(&raw);
        assert!(head.starts_with("HTTP/1.1 201"), "rw token uploads: {head}");
        assert_eq!(std::fs::read(cwd.path().join("inbox/rw.txt")).unwrap(), b"hi");
    }

    #[test]
    fn outbox_listing_signs_each_file_link_individually() {
        let (port, state, master_token) = spawn_server();
        let cwd = make_cwd_with_outbox(&[("a.txt", b"alpha")]);
        std::fs::create_dir_all(cwd.path().join("outbox/sub")).unwrap();
        std::fs::write(cwd.path().join("outbox/sub/b.md"), b"# Bravo\n").unwrap();
        {
            let mut s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            s.tabs[0].cwd = Some(cwd.path().to_string_lossy().into());
            s.invalidate_tabs();
        }
        let (rw_path, ro_path) = share_paths(port, &master_token, "tab-a");
        let rw_token = query_param(&rw_path, "token").expect("rw token");
        let ro_token = query_param(&ro_path, "token").expect("ro token");

        let raw = request_bytes(
            port,
            &format!("GET /tabs/by-id/tab-a/outbox?token={rw_token} HTTP/1.1\r\n\r\n"),
        );
        let (head, listing_bytes) = split_response(&raw);
        assert!(head.starts_with("HTTP/1.1 200"), "listing: {head}");
        let listing: serde_json::Value = serde_json::from_slice(&listing_bytes).unwrap();
        let files = listing["files"].as_array().expect("files array");
        let entry = |path: &str| -> &serde_json::Value {
            files
                .iter()
                .find(|file| file["path"].as_str() == Some(path))
                .unwrap_or_else(|| panic!("missing outbox entry {path}: {listing}"))
        };
        let a = entry("a.txt");
        let b = entry("sub/b.md");
        let a_url = a["url"].as_str().expect("a url");
        let b_url = b["url"].as_str().expect("b url");
        let b_view = b["view_url"].as_str().expect("b view_url");
        for (label, url) in [("a url", a_url), ("b url", b_url), ("b view", b_view)] {
            assert!(url.contains("sig="), "{label} must carry a per-file HMAC sig: {url}");
            assert!(!url.contains("token="), "{label} must not carry the tab token: {url}");
            assert!(
                !url.contains(&master_token),
                "{label} must not carry the master token: {url}"
            );
        }
        let a_sig = query_param(a_url, "sig").expect("a sig");
        let b_sig = query_param(b_url, "sig").expect("b sig");
        assert!(!a_sig.is_empty() && !b_sig.is_empty());
        assert_ne!(a_sig, b_sig, "each outbox file has its own HMAC link");

        // A file link opens its own file and rendered view without any
        // token/header.
        let base = "/tabs/by-id/tab-a/";
        let raw = request_bytes(port, &format!("GET {base}{a_url} HTTP/1.1\r\n\r\n"));
        let (head, bytes) = split_response(&raw);
        assert!(
            head.starts_with("HTTP/1.1 200"),
            "file link downloads its own file: {head}"
        );
        assert_eq!(bytes, b"alpha");
        let raw = request_bytes(port, &format!("GET {base}{b_view} HTTP/1.1\r\n\r\n"));
        let (head, bytes) = split_response(&raw);
        assert!(
            head.starts_with("HTTP/1.1 200"),
            "file view link renders its own file: {head}"
        );
        assert!(String::from_utf8_lossy(&bytes).contains("<h1>Bravo</h1>"));

        // One file's sig cannot reach another file, the listing, the viewer
        // or the terminal.
        let tampered = format!("/tabs/by-id/tab-a/files?path=outbox%2Fsub%2Fb.md&sig={a_sig}");
        let raw = request_bytes(port, &format!("GET {tampered} HTTP/1.1\r\n\r\n"));
        let (head, _) = split_response(&raw);
        assert!(
            head.starts_with("HTTP/1.1 401") || head.starts_with("HTTP/1.1 403"),
            "one file's sig must not read another file: {head}"
        );
        for route in ["view", "outbox", "output"] {
            let raw = request_bytes(
                port,
                &format!("GET /tabs/by-id/tab-a/{route}?sig={a_sig} HTTP/1.1\r\n\r\n"),
            );
            let (head, _) = split_response(&raw);
            assert!(
                head.starts_with("HTTP/1.1 401"),
                "a file sig must not authorize /{route}: {head}"
            );
        }
        // The same per-file link is readable with a read-only share token.
        let raw = request_bytes(
            port,
            &format!("GET /tabs/by-id/tab-a/outbox?token={ro_token} HTTP/1.1\r\n\r\n"),
        );
        let (head, listing_bytes) = split_response(&raw);
        assert!(head.starts_with("HTTP/1.1 200"), "ro listing: {head}");
        let listing: serde_json::Value = serde_json::from_slice(&listing_bytes).unwrap();
        let a_url = listing["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["path"].as_str() == Some("a.txt"))
            .and_then(|file| file["url"].as_str())
            .expect("a url via ro listing");
        let raw = request_bytes(port, &format!("GET {base}{a_url} HTTP/1.1\r\n\r\n"));
        let (head, bytes) = split_response(&raw);
        assert!(head.starts_with("HTTP/1.1 200"), "ro file link: {head}");
        assert_eq!(bytes, b"alpha");
    }

    #[test]
    fn viewer_bootstrap_urls_use_the_tab_token_not_a_sig() {
        let (port, _state, master_token) = spawn_server();
        let (rw_path, _ro_path) = share_paths(port, &master_token, "tab-a");
        let rw_token = query_param(&rw_path, "token").expect("rw token");
        let raw = request_bytes(port, &format!("GET {rw_path} HTTP/1.1\r\n\r\n"));
        let (head, page) = split_response(&raw);
        assert!(head.starts_with("HTTP/1.1 200"), "viewer: {head}");
        let page = String::from_utf8_lossy(&page);
        assert!(
            page.contains(&format!("outbox?token={rw_token}")),
            "viewer bootstrap uses ?token= for outbox listing: {page}"
        );
        assert!(
            page.contains(&format!("files?token={rw_token}")),
            "viewer bootstrap uses ?token= for uploads: {page}"
        );
        assert!(
            !page.contains("outbox?sig=") && !page.contains("files?sig="),
            "viewer bootstrap must not embed a tab-wide HMAC sig: {page}"
        );
        assert!(
            !page.contains(&master_token),
            "viewer page must never embed the master token"
        );
    }

    #[test]
    fn output_caps_agent_label_at_256_chars() {
        let (port, state, token) = spawn_server();
        fill_output(&state, 0, "x\n");
        // 1000 ASCII bytes → server takes first 256 chars, encodes
        // them (each ASCII char encodes 1:1 except `%`), and emits.
        let huge = "A".repeat(1000);
        set_agent_state(
            &state,
            0,
            Some(crate::AgentStateSnapshot {
                state: crate::AgentState::Waiting,
                label: Some(huge),
                updated_at: std::time::Instant::now(),
            }),
        );
        let raw = request_bytes(
            port,
            &format!("GET /tabs/0/output HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        let (h, _) = split_response(&raw);
        let label = header_value(&h, "x-agent-label").expect("present");
        assert_eq!(label.len(), 256, "encoded label length capped at 256 chars: {label:?}");
    }

    #[test]
    fn lock_toggle_flips_and_queues_the_change() {
        let (port, state, token) = spawn_server();
        // Empty body ⇒ toggle (false → true).
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/lock HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n\r\n"
            ),
        );
        assert_eq!(status_code(&resp), 200);
        let json: serde_json::Value = serde_json::from_str(body(&resp)).unwrap();
        assert_eq!(json["locked"], true);
        let (locked, queued) = {
            let s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (s.tabs[0].locked, s.pending_lock_changes.last().cloned())
        };
        assert!(locked, "snapshot mirrors immediately");
        assert_eq!(queued, Some(("tab-a".to_string(), true)));
        // Unknown id ⇒ 404, nothing queued.
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/nope/lock HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n\r\n"
            ),
        );
        assert_eq!(status_code(&resp), 404);
    }

    #[test]
    fn schedule_sets_validates_and_clears() {
        let (port, state, token) = spawn_server();
        let set = r#"{"rule":"Mo-Fr 09:00-18:00","tz":"Europe/Paris"}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/schedule HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{set}",
                set.len(),
            ),
        );
        assert_eq!(status_code(&resp), 200);
        let (rule, queued) = {
            let s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                s.tabs[0].schedule.clone(),
                s.pending_schedule_changes.last().unwrap().clone(),
            )
        };
        assert_eq!(rule.map(|sc| sc.rule), Some("Mo-Fr 09:00-18:00".to_string()));
        assert_eq!(queued.0, "tab-a");
        assert!(queued.1.is_some());
        // Garbage rule ⇒ 400, schedule untouched.
        let bad = r#"{"rule":"whenever","tz":"Europe/Paris"}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/schedule HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{bad}",
                bad.len(),
            ),
        );
        assert_eq!(status_code(&resp), 400);
        // `{}` ⇒ clear.
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/schedule HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\n\r\n{{}}"
            ),
        );
        assert_eq!(status_code(&resp), 200);
        let cleared = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).tabs[0]
            .schedule
            .is_none();
        assert!(cleared);
    }

    #[test]
    fn bg_color_sets_validates_and_clears() {
        let (port, state, token) = spawn_server();
        let set = r##"{"color":"#112233"}"##;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/bg-color HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{set}",
                set.len(),
            ),
        );
        assert_eq!(status_code(&resp), 200);
        let (bg, queued) = {
            let s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (s.tabs[0].bg_color.clone(), s.pending_bg_color_changes.last().cloned())
        };
        assert_eq!(&*bg, "#112233", "snapshot mirrors immediately");
        assert_eq!(queued, Some(("tab-a".to_string(), Some("#112233".to_string()))));
        // Bad hex ⇒ 400.
        let bad = r#"{"color":"red"}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/bg-color HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{bad}",
                bad.len(),
            ),
        );
        assert_eq!(status_code(&resp), 400);
        // null ⇒ clear (falls back to the global default).
        let clear = r#"{"color":null}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/bg-color HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{clear}",
                clear.len(),
            ),
        );
        assert_eq!(status_code(&resp), 200);
        let (bg, queued) = {
            let s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (s.tabs[0].bg_color.clone(), s.pending_bg_color_changes.last().cloned())
        };
        assert!(bg.is_empty());
        assert_eq!(queued, Some(("tab-a".to_string(), None)));
    }

    #[test]
    fn view_page_ships_the_tab_bg_override() {
        let (port, state, token) = spawn_server();
        state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).tabs[0].bg_color = "#445566".into();
        let resp = request(
            port,
            &format!("GET /tabs/by-id/tab-a/view HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 200);
        assert!(body(&resp).contains("#445566"), "template substitutes the override");
        // And the default when no override is set (tab-b).
        let resp = request(
            port,
            &format!("GET /tabs/by-id/tab-b/view HTTP/1.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert_eq!(status_code(&resp), 200);
        assert!(body(&resp).contains(crate::DEFAULT_TAB_BG_COLOR));
    }

    #[test]
    fn status_carries_the_daemon_flag() {
        // `set-status --kind <verb> --daemon` is how a session-less daemon
        // (brain and whatever a harness adds) elects itself for relaunch at
        // restart. Without the flag the kind alone must not carry that meaning.
        let (port, state, token) = spawn_server();
        let post = |body: &str| {
            request(
                port,
                &format!(
                    "POST /tabs/by-id/tab-a/status HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len(),
                ),
            )
        };
        assert_eq!(
            status_code(&post(r#"{"state":"thinking","agentKind":"aligator","daemon":true}"#)),
            200
        );
        let s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let upd = s.pending_status_updates.last().unwrap();
        let (kind, daemon) = (upd.agent_kind.clone(), upd.daemon);
        drop(s);
        assert_eq!(kind.as_deref(), Some("aligator"));
        assert_eq!(daemon, Some(true));
        assert_eq!(
            status_code(&post(r#"{"state":"thinking","agentKind":"aligator"}"#)),
            200
        );
        let s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let daemon = s.pending_status_updates.last().unwrap().daemon;
        drop(s);
        assert_eq!(daemon, None, "absent flag leaves the tab's setting untouched");
    }

    #[test]
    fn status_updates_queue_and_idle_clears() {
        let (port, state, token) = spawn_server();
        let set = r#"{"state":"thinking","label":"building","sessionId":"sess-9","agentKind":"claude"}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/status HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{set}",
                set.len(),
            ),
        );
        assert_eq!(status_code(&resp), 200);
        let s = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let upd = s.pending_status_updates.last().unwrap();
        let (tab_id, agent_state, label, session_id, agent_kind, wipe) = (
            upd.tab_id.clone(),
            upd.state,
            upd.label.clone(),
            upd.session_id.clone(),
            upd.agent_kind.clone(),
            upd.wipe_attachment,
        );
        drop(s);
        assert_eq!(tab_id, "tab-a");
        assert_eq!(agent_state, Some(crate::AgentState::Thinking));
        assert_eq!(label.as_deref(), Some("building"));
        assert_eq!(session_id.as_deref(), Some("sess-9"));
        assert_eq!(agent_kind.as_deref(), Some("claude"));
        assert!(!wipe, "a plain state update must never detach the session");
    }

    #[test]
    fn idle_parks_the_indicator_and_still_attaches_the_session() {
        // The distinction that matters for agents with no hook: `idle` must be
        // able to say "no longer thinking" AND "this is the session to resume",
        // in one call. Only the `__clear__` label detaches.
        let (port, state, token) = spawn_server();
        let post = |body: &str| {
            status_code(&request(
                port,
                &format!(
                    "POST /tabs/by-id/tab-a/status HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len(),
                ),
            ))
        };
        assert_eq!(
            post(r#"{"state":"idle","sessionId":"codex-1","agentKind":"codex","label":"done"}"#),
            200
        );
        let (state_now, label, session_id, kind, wipe) = {
            let locked = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let upd = locked.pending_status_updates.last().unwrap();
            let out = (
                upd.state,
                upd.label.clone(),
                upd.session_id.clone(),
                upd.agent_kind.clone(),
                upd.wipe_attachment,
            );
            // Let the guard go before asserting, so nothing is held while the test runs on.
            drop(locked);
            out
        };
        assert_eq!(state_now, None, "idle takes the indicator down");
        assert_eq!(label, None, "a parked indicator has nothing to render a label on");
        assert_eq!(session_id.as_deref(), Some("codex-1"), "still resumable");
        assert_eq!(kind.as_deref(), Some("codex"));
        assert!(!wipe);

        // A bare idle carries nothing, so it must not claim a session either.
        assert_eq!(post(r#"{"state":"idle"}"#), 200);
        let (state_now, session_id, kind, wipe) = {
            let locked = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let upd = locked.pending_status_updates.last().unwrap();
            let out = (
                upd.state,
                upd.session_id.clone(),
                upd.agent_kind.clone(),
                upd.wipe_attachment,
            );
            drop(locked);
            out
        };
        assert_eq!(state_now, None);
        assert_eq!(session_id, None);
        assert_eq!(kind, None);
        assert!(!wipe);
    }

    #[test]
    fn clear_label_detaches_instead_of_rendering() {
        // Claude Code's SessionEnd hook sends `{"state":"idle","label":"__clear__"}`
        // and means "forget the attachment", not "show this text" — so the label
        // must never survive as display text.
        let (port, state, token) = spawn_server();
        let payload = r#"{"state":"idle","label":"__clear__","sessionId":"gone","agentKind":"claude"}"#;
        let resp = request(
            port,
            &format!(
                "POST /tabs/by-id/tab-a/status HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len(),
            ),
        );
        assert_eq!(status_code(&resp), 200);
        assert!(body(&resp).contains(r#""cleared":true"#));
        let (wipe, label, session_id, kind, state_now) = {
            let locked = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let upd = locked.pending_status_updates.last().unwrap();
            let out = (
                upd.wipe_attachment,
                upd.label.clone(),
                upd.session_id.clone(),
                upd.agent_kind.clone(),
                upd.state,
            );
            drop(locked);
            out
        };
        assert!(wipe);
        assert_eq!(label, None, "the sentinel is a verb, not text");
        assert_eq!(session_id, None);
        assert_eq!(
            kind.as_deref(),
            Some("claude"),
            "who asked survives, so a wrapped agent's wipe can be refused"
        );
        assert_eq!(state_now, None, "and the indicator comes down");
    }
}
