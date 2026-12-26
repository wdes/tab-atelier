// SPDX-License-Identifier: MPL-2.0

//! The daemon's `OpenAPI` document, declared once as routes.
//!
//! The listeners in this module answer a hand-written HTTP surface, so the
//! document cannot be read off framework attributes the way the `Rocket`
//! servers' is (`rocket_okapi`). Instead every operation is declared here as a
//! [`Route`] carrying its method, path, request body type, response types
//! (`schemars` derives the schemas from the types the handlers actually return)
//! and prose. `tab_atelier_api::openapi::document` assembles them into the same
//! `okapi` type the other servers serve; nothing in the document is written as
//! YAML by hand.
//!
//! `assets/openapi.yaml` is the rendered snapshot of this table: the tests in
//! `api` compare it byte for byte with what is generated here, and the package
//! build renames it to the versioned doc it installs.

use std::collections::BTreeMap;

use serde_json::json;
use tab_atelier_api::openapi::{Route, SpecInfo};
use tab_atelier_api::schemars;
use tab_atelier_api::schemars::JsonSchema;

/// Request body for `POST /tabs`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct CreateBody {
    /// Working directory the tab starts in. Omit it (or send an empty body) to
    /// inherit the active tab's directory.
    cwd: Option<String>,
    /// Labels stored on the new tab (`key=value` pairs). Names are normalised
    /// by the daemon before the tab opens.
    meta: Option<BTreeMap<String, String>>,
}

/// Request body for `POST /claims`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ClaimBody {
    /// Resource name the caller wants exclusive use of.
    key: String,
    /// Who is claiming it; shown to whoever is refused.
    holder: String,
    /// How long the claim should live, in milliseconds. The registry's default
    /// applies when omitted.
    ttl_ms: Option<u64>,
}

/// Request body for `POST /claims/release`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ReleaseBody {
    /// Resource name to release.
    key: String,
    /// The holder releasing it; releasing a claim you do not hold is a no-op.
    holder: String,
}

/// Request body for `POST /blackboard`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct BlackboardBody {
    /// Notes to merge into the host's board. A note already present (by id) is
    /// left as it is.
    entries: Vec<crate::cli::team::Note>,
}

/// Request body for `POST /env` and `POST /tabs/{key}/env`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct EnvBody {
    /// Variables to set.
    set: Option<BTreeMap<String, String>>,
    /// Variables to unset.
    unset: Option<Vec<String>>,
    /// Respawn the tab's shell so the change applies immediately.
    respawn: Option<bool>,
}

/// Request body for `POST /agent-only`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct AgentOnlyBody {
    /// Agent new tabs launch with (the name `agent-only` accepts), or `off`
    /// for a plain shell.
    agent: String,
}

/// Request body for `POST /relay-mode`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct RelayModeBody {
    /// Whether new claude tabs route through the configured remote.
    on: bool,
}

/// Request body for `POST /relay-config`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct RelayConfigBody {
    /// Remote label, id, or `""` to clear the endpoint.
    endpoint: Option<String>,
    /// Whether this host may serve as a relay egress.
    egress: Option<bool>,
}

/// Request body for `POST /tabs/by-id/{id}/status`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct StatusBody {
    /// `idle`, `thinking`, `waiting` or `error`.
    state: String,
    /// Short indicator label; `__clear__` detaches a stored session.
    label: Option<String>,
    /// Which agent reported this (kept so a wrapped agent can be recognised).
    #[serde(rename = "agentKind")]
    agent_kind: Option<String>,
}

/// Request body for `POST /tabs/by-id/{id}/lock`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct LockBody {
    /// `true` locks the tab against input, `false` unlocks it.
    on: bool,
}

/// Request body for `POST /tabs/by-id/{id}/net`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct NetBody {
    /// `false` (the default when omitted) cuts the tab's network off; `true`
    /// restores it.
    on: Option<bool>,
}

/// Request body for `POST /tabs/by-id/{id}/net-allow`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct NetAllowBody {
    /// Named allowlist presets to admit.
    presets: Option<Vec<String>>,
    /// Domains to admit.
    domains: Option<Vec<String>>,
    /// CIDR ranges to admit.
    cidrs: Option<Vec<String>>,
}

/// Request body for `POST /tabs/by-id/{id}/ssh-agent`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct SshAgentBody {
    /// Whether the tab sees the user's forwarded SSH agent.
    enabled: Option<bool>,
}

/// Request body for `POST /tabs/by-id/{id}/schedule`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ScheduleBody {
    /// Off-hours auto-lock rule (for example `Mo-Fr 09:00-18:00`); `null` or
    /// absent clears the schedule.
    rule: Option<String>,
    /// IANA time zone the rule is read in; required when `rule` is set.
    tz: Option<String>,
}

/// Request body for `POST /tabs/by-id/{id}/bg-color`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct BgColorBody {
    /// `#RRGGBB` to set the tab's colour override, `null` to clear it.
    color: Option<String>,
}

/// Request body for `POST /tabs/by-id/{id}/badge`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct BadgeBody {
    /// Short badge text to set, `null` to clear it.
    badge: Option<String>,
}

/// Request body for `POST /tabs/by-id/{id}/context`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ContextBody {
    /// Free-text context (the PR or task the tab is working on), `null` or an
    /// empty body to clear it.
    context: Option<String>,
}

/// Request body for `POST /tabs/by-id/{id}/assignment`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct AssignmentBody {
    /// Assignment string to store (for example `build/`), `null` or an empty
    /// body to clear it.
    assignment: Option<String>,
}

/// Request body for `POST /tabs/by-id/{id}/resize`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ResizeBody {
    /// Clear any pinned size instead of setting one.
    clear: Option<bool>,
    /// Columns to pin.
    cols: Option<u16>,
    /// Rows to pin.
    rows: Option<u16>,
}

/// Request body for `POST /limits/default` and `POST /tabs/by-id/{id}/limits`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct LimitsBody {
    /// Drop the override and fall back to the inherited default.
    clear: Option<bool>,
    /// Memory cap (for example `2G`).
    memory_max: Option<String>,
    /// CPU quota, percent of one core.
    cpu_quota_percent: Option<u32>,
    /// Maximum number of tasks in the tab's cgroup.
    tasks_max: Option<u64>,
}

/// Request body for `POST /tabs/{key}/meta`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct MetaBody {
    /// Label name to set or clear.
    key: String,
    /// Label value; `null` removes the label.
    value: Option<String>,
}

/// Request body for `POST /tabs/{key}/catbus/message`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct CatbusMessageBody {
    /// Message text to queue for the tab's agent.
    text: String,
}

/// The `{"queued": "..."}` answer of a route that hands work to the owner.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct QueuedTag {
    /// Which piece of work was queued.
    queued: String,
}

/// The log tail returned by `GET /logs`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct LogLines {
    /// The most recent lines, oldest first.
    lines: Vec<String>,
}

/// The list returned by `GET /claims`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct ClaimsList {
    /// Grants currently held.
    claims: Vec<crate::claims::Claim>,
    /// The server's clock when the list was built.
    now_ms: u64,
}

/// One row of `GET /tabs`.
///
/// Declared here rather than borrowed from the daemon's private list structs
/// because two of its fields are compiled out without the `energy` feature; the
/// document must be the same on every build, so it describes the full wire
/// shape.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct TabSummary {
    /// Position in the list (the `{key}` index routes take).
    index: usize,
    /// Stable UUID; survives renames and other tabs opening or closing.
    id: String,
    name: String,
    cwd: Option<String>,
    active: bool,
    /// Effective lock state (manual lock or a closed schedule window).
    locked: bool,
    /// `manual` or `schedule`, only when locked.
    lock_reason: Option<String>,
    /// OSM `opening_hours` rule on the tab, if a schedule is set.
    schedule_rule: Option<String>,
    /// IANA time zone of the schedule rule.
    schedule_tz: Option<String>,
    /// Last non-empty line of the cached output buffer.
    preview: String,
    /// Cumulative active time in seconds.
    uptime_secs: f64,
    /// CPU usage percentage, in builds with the energy feature.
    cpu_percent: Option<f64>,
    /// Instantaneous power draw in watts, when measured.
    watts: Option<f64>,
    /// Transient agent indicator (`thinking` / `waiting` / `error`).
    agent_state: Option<String>,
    /// Durable agent kind (`catbus` / `claude` / ...).
    agent_kind: Option<String>,
    /// Per-tab LED: `dead`, `error`, `working`, `unreviewed` or `idle`.
    led: Option<String>,
    /// Unix milliseconds of the last use.
    last_used_at: Option<u64>,
    /// Durable agent session UUID.
    agent_session_id: Option<String>,
    /// Free-text context the tab is working on.
    context: Option<String>,
    /// Structured assignment (`{over?, phase, role}`).
    assignment: Option<crate::assignment::Assignment>,
    /// Free-form durable labels set with `set-meta`.
    meta: BTreeMap<String, String>,
    /// Short badge text drawn on the tab.
    badge: Option<String>,
    /// Number of connected viewers.
    viewers: usize,
    /// Whether the tab's network is cut off.
    net_disabled: bool,
    /// Active outbound connections.
    connections: usize,
    /// Egress bytes attempted by an allowlist-confined tab.
    tx_bytes: u64,
    /// Of those, bytes the allowlist dropped.
    tx_denied_bytes: u64,
    /// Allowlist presets in force.
    net_allow_presets: Vec<String>,
    /// Allowlist domains in force.
    net_allow_domains: Vec<String>,
    /// Allowlist CIDRs in force.
    net_allow_cidrs: Vec<String>,
    /// Per-tab resolver DNS log.
    dns: Vec<DnsEntry>,
    /// Resident memory of the tab's process subtree, in bytes.
    resident_memory_bytes: Option<u64>,
    /// Cumulative agent token usage.
    tokens: Option<crate::TokenUsage>,
    /// CRC-32 of the tab's current output (matches `X-Output-Crc`).
    output_crc: u32,
    /// Byte length behind `output_crc`.
    output_len: u64,
}

/// One DNS resolver log row inside a [`TabSummary`].
#[derive(JsonSchema)]
#[allow(dead_code)]
struct DnsEntry {
    domain: String,
    allowed: bool,
    ips: Vec<String>,
}

/// Host-wide stats reported alongside the tab list.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct HostSummary {
    /// Battery percentage of the workstation, when one is discharging.
    battery_percent: Option<u8>,
    /// Instantaneous total power draw across all tabs, in watts.
    watts: Option<f64>,
}

/// The `GET /tabs` envelope.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct TabList {
    /// Application name reported by the daemon.
    app: String,
    host: HostSummary,
    tabs: Vec<TabSummary>,
}

/// The tab's agent chat session summary.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct CatbusSession {
    #[serde(rename = "session_id")]
    session_id: String,
    agent_pid: u32,
    cwd: String,
    file: String,
}

/// The agent's answer to a forwarded prompt.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct CatbusReply {
    #[serde(rename = "session_id")]
    session_id: String,
    reply: String,
}

/// The parsed conversation, and how much of it there was.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct CatbusMessages {
    #[serde(rename = "session_id")]
    session_id: String,
    /// Absolute count, so a caller resuming with `?since=N` can tell how far
    /// behind it is.
    total: usize,
    /// The messages themselves.
    messages: Vec<serde_json::Value>,
}

/// The version-independent info block of the document.
pub(super) fn info(version: &str) -> SpecInfo {
    SpecInfo {
        title: "tab-atelier daemon API",
        description: "Control surface of a running tab-atelier daemon: tabs, tokens, claims, schedules, files and the fleet graph. Every route needs the daemon token as a bearer credential unless the route's own notes say otherwise; a per-tab share token (`?token=`) reaches only its own tab, and each outbox file link carries its own path-bound `?sig=` HMAC.",
        version: version.to_owned(),
        license: ("MIT", "https://opensource.org/licenses/MIT"),
        servers: vec![
            ("http://127.0.0.1:7474", "Local daemon"),
            ("https://{host}:7474", "Remote daemon reached through its relay"),
        ],
        tags: vec![
            ("tabs", "Tabs and their properties"),
            ("tokens", "Bearer and share tokens"),
            ("logs", "Daemon log tail"),
            ("relay", "Relay to a remote daemon"),
            ("fleet", "Fleet graph"),
            ("claims", "Exclusive resource claims"),
            ("blackboard", "Shared team board"),
            ("decisions", "Decision journal"),
            ("env", "Environment variables"),
            ("catbus", "Agent chat session"),
            ("files", "Files and outbox transfers"),
        ],
        security: vec!["bearerAuth", "shareToken"],
        security_schemes: json!({
            "bearerAuth": {
                "type": "http",
                "scheme": "bearer",
                "description": "Daemon API bearer token.",
            },
            "shareToken": {
                "type": "http",
                "scheme": "bearer",
                "description": "Tab-scoped API token.",
            },
        }),
    }
}

/// Every operation the listener answers, in document order.
pub(super) fn routes() -> Vec<Route> {
    let mut routes = fixed_routes();
    routes.extend(catbus_routes());
    routes.extend(tab_routes());
    routes
}

fn fixed_routes() -> Vec<Route> {
    vec![
        // --- fixed paths ----------------------------------------------------
        Route::get("/tabs", "tabs", "List open tabs and host power")
            .description("The same response is served at `/`. Answers `304` when the caller's `If-None-Match` still matches. Indices are positions in this list and move as tabs open and close; each tab's `id` is stable.")
            .ok::<TabList>("Every open tab with its index, name, working directory, state and metadata, plus host power figures.")
            .described(304, "Not modified; the caller's cached body is still current.")
            .unauthorized(),
        Route::post("/tabs", "tabs", "Create a tab and wait for its UUID")
            .description("The reply carries the new tab's UUID, minted by the owner before this call returns; there is no polling and no queueing reply. An empty body inherits the active tab's working directory.")
            .optional_body::<CreateBody>("Working directory and initial labels. Omit the body to inherit the active tab's directory.")
            .ok::<super::tabs::Created>("The tab is open; `id` is its stable UUID.")
            .described(400, "Invalid JSON, an unknown directory, or an invalid label.")
            .unauthorized(),
        Route::get("/tabs/usage", "tabs", "Per-tab resource and token usage")
            .description("One entry per open tab with its CPU, memory and token counters. Answers `304` when `If-None-Match` matches.")
            .ok::<Vec<super::usage::UsageTab>>("Usage sample for every open tab.")
            .described(304, "Not modified.")
            .unauthorized(),
        Route::post("/tabs/rotate-tokens", "tokens", "Rotate the daemon, read-write and master tokens")
            .description("Writes fresh tokens and persists them. Callers holding the old token see their next request refused; the reply carries the new ones once.")
            .ok::<super::tokens::Revoked>("The rotated token set.")
            .bearer_only()
            .unauthorized(),
        Route::post("/master-token/reset", "tokens", "Reset the master token")
            .description("Issues a new master token, invalidating the previous one. The new token is returned exactly once.")
            .ok::<super::tokens::NewMaster>("The new master token.")
            .bearer_only()
            .unauthorized(),
        Route::post("/limits/default", "tabs", "Set the default per-tab resource limits")
            .description("Applies to tabs that have no per-tab override. Send `{\"clear\":true}` to remove the default.")
            .body::<LimitsBody>("Limits to apply as the default, or `clear` to drop them.")
            .ok::<super::limits::Queued>("Accepted; the owner applies the change on its next tick.")
            .described(400, "Invalid limit syntax.")
            .bearer_only()
            .unauthorized(),
        Route::post("/agent-only", "tabs", "Choose the agent new tabs launch with")
            .description("Mirrored onto the persisted setting and applied to tabs opened afterwards; existing tabs are untouched.")
            .body::<AgentOnlyBody>("Agent name, or `off` for a plain shell.")
            .ok::<super::agent_only::Queued>("Accepted; the owner persists the choice.")
            .described(400, "Missing or unknown agent name.")
            .bearer_only()
            .unauthorized(),
        Route::post("/relay-mode", "relay", "Turn relay mode on or off")
            .description("Controls whether claude tabs opened afterwards route their Anthropic calls through the configured remote.")
            .body::<RelayModeBody>("`{\"on\": true|false}`.")
            .ok::<super::relay::Queued>("Accepted; the owner persists the mode.")
            .described(400, "Missing `on`.")
            .bearer_only()
            .unauthorized(),
        Route::get("/relay-config", "relay", "Read the relay configuration")
            .description("What `relay status` shows: whether relay mode is on, whether this host is an egress, and the configured remote's URL when one exists.")
            .ok::<super::relay::Config>("The current relay configuration.")
            .bearer_only()
            .unauthorized(),
        Route::post("/relay-config", "relay", "Change the relay endpoint or egress role")
            .description("Either field, or both; the owner resolves the endpoint, persists the change and re-installs the relay.")
            .body::<RelayConfigBody>("The fields to change.")
            .ok::<super::relay::Queued>("Accepted; the owner applies the change.")
            .described(400, "Invalid JSON body.")
            .bearer_only()
            .unauthorized(),
        Route::get("/logs", "logs", "Tail the daemon log ring")
            .query_int("lines", "How many recent lines to return; defaults to 200 and is capped at the ring's capacity.")
            .ok::<LogLines>("The most recent log lines, oldest first.")
            .described(403, "Only a loopback client or a master token may read the log.")
            .bearer_only()
            .unauthorized(),
        Route::get("/claims", "claims", "List held resource claims")
            .ok::<ClaimsList>("Every live claim with the server's clock.")
            .unauthorized(),
        Route::post("/claims", "claims", "Claim a resource")
            .description("Grants the claim for `ttl_ms`, or answers `409` with the existing holder so the caller can retarget instead of retrying.")
            .body::<ClaimBody>("Resource key, holder name and optional lifetime.")
            .ok::<super::claims_route::Grant>("Claim granted.")
            .json::<super::claims_route::Grant>(409, "Already held; the body names the current holder.")
            .described(400, "Missing or empty field.")
            .unauthorized(),
        Route::post("/claims/release", "claims", "Release a resource claim")
            .description("Releasing a claim you no longer hold is a no-op, not an error.")
            .body::<ReleaseBody>("Resource key and holder name.")
            .ok::<super::claims_route::Released>("Release acknowledged.")
            .described(400, "Missing or empty field.")
            .unauthorized(),
        Route::get("/fleet", "fleet", "Fleet graph of tabs and their relationships")
            .description("Nodes are tabs and agents; edges are the relationships between them (parent/child, assignment, shared project).")
            .ok::<crate::fleet::Graph>("The current fleet graph.")
            .unauthorized(),
        Route::get("/blackboard", "blackboard", "Read the shared team board")
            .query_int("since", "Only notes from this position onward; `0` returns the whole board.")
            .ok::<super::blackboard_route::Slice>("Notes on this host's board.")
            .unauthorized(),
        Route::post("/blackboard", "blackboard", "Merge notes into the shared team board")
            .description("Notes already present (by id) are left untouched.")
            .body::<BlackboardBody>("Notes to merge.")
            .ok::<super::blackboard_route::Merged>("Merge result.")
            .described(400, "Invalid JSON body.")
            .unauthorized(),
        Route::get("/decisions", "decisions", "List decisions")
            .query_bool("includeArchived", "Include ruled decisions that left the board.")
            .ok::<super::decisions_route::Decisions>("Open decisions, plus archived ones when asked.")
            .unauthorized(),
        Route::post("/decisions", "decisions", "Append a decision")
            .description("The body is the decision itself. Re-posting an id that already exists is idempotent, and re-posting a ruled decision reports it without writing.")
            .body::<tab_atelier_decisions::Decision>("The decision to append.")
            .ok::<super::decisions_route::Appended>("Append result.")
            .described(400, "Invalid decision.")
            .unauthorized(),
        Route::get("/decisions/file", "decisions", "Download a file the journal references")
            .description("Returns the file's bytes with its extension's content type, confined to the journal's outbox directory. HTML, SVG and XML are always served as an attachment; with `download=1` any file is an attachment carrying the original file name.")
            .query_str("path", "Path of the file inside the outbox.")
            .query_bool("download", "Send `Content-Disposition: attachment` instead of inline.")
            .described(200, "The file's bytes, content type taken from the extension.")
            .described(404, "No such file in the outbox.")
            .unauthorized(),
        Route::get("/decisions/view", "decisions", "View a Markdown or HTML decision document")
            .description("Renders Markdown with comrak, serves an HTML document with a download toolbar injected, or renders a diff/patch delta-style (syntect syntax colours, line numbers, added/removed tints); the download/PDF toolbar links carry the daemon-signed `sig` tag, never the user token. Relative links and images are rewritten to `/decisions/file`/`/decisions/view` (or `/decisions/pdf`). Other extensions redirect to `/decisions/file`.")
            .query_str("path", "Path of the document inside the outbox.")
            .query_str("sig", "Signed document-link tag built by the daemon; the toolbar links carry it.")
            .text(200, "text/html", "The rendered document page.")
            .described(302, "The file is not Markdown or HTML; redirects to `/decisions/file`.")
            .described(400, "Missing `path`.")
            .described(404, "No such file in the outbox.")
            .unauthorized(),
        Route::get("/decisions/pdf", "decisions", "Download a Markdown decision document as PDF")
            .description("Markdown is rendered with markdown2pdf (creation and modification dates taken from the source file); remote images are embedded and relative assets resolve inside the outbox. Only Markdown documents can be rendered to PDF. Oversized documents answer 413.")
            .query_str("path", "Path of the document inside the outbox.")
            .query_str("sig", "Signed document-link tag built by the daemon.")
            .text(200, "application/pdf", "The rendered PDF attachment, named after the source file.")
            .described(400, "Missing `path`.")
            .described(404, "No such file in the outbox.")
            .described(413, "The document exceeds the render size limit.")
            .described(415, "Not a Markdown document.")
            .described(500, "The PDF engine failed.")
            .unauthorized(),
        Route::get("/env", "env", "Read the global environment")
            .ok::<BTreeMap<String, String>>("Global variables and which tabs override them.")
            .unauthorized(),
        Route::post("/env", "env", "Change the global environment")
            .body::<EnvBody>("Variables to set or unset, and whether to respawn.")
            .ok::<super::env::Queued>("Accepted; the owner applies the change.")
            .described(400, "Invalid JSON body.")
            .bearer_only()
            .unauthorized(),
    ]
}

fn tab_routes() -> Vec<Route> {
    vec![
        Route::get("/tabs/{key}/view", "tabs", "Serve the browser view of a shared tab")
            .description("Returns the self-contained viewer page when the tab is shared, or a plain-text refusal otherwise. Authorized by the tab's per-tab share token (`?token=`), the master bearer token, or a matching per-tab token header; a per-outbox-file HMAC `?sig=` never opens the viewer.")
            .text(200, "text/html", "The viewer page.")
            .described(403, "The tab is not shared or the token is wrong.")
            .unauthorized(),
        Route::get("/tabs/{key}/output", "tabs", "Read a snapshot of the tab's terminal output")
            .query_int("lines", "Number of trailing lines to return.")
            .query_int("since", "Sequence number of the last line the caller already has, for append-only patching.")
            .query_str("crc", "Checksum of the lines the caller already has, for append-only patching.")
            .text(200, "text/plain", "The tab's recent output. With a JSON `Accept` header the same snapshot is served as JSON with its line count and checksum.")
            .described(404, "No tab at that key.")
            .unauthorized(),
        Route::get("/tabs/{key}/env", "env", "Read a tab's environment")
            .ok::<BTreeMap<String, String>>("The tab's effective environment.")
            .described(404, "No tab at that key.")
            .unauthorized(),
        Route::post("/tabs/{key}/env", "env", "Change a tab's environment")
            .body::<EnvBody>("Variables to set or unset, and whether to respawn.")
            .ok::<super::env::Queued>("Accepted; the owner applies the change.")
            .described(400, "Invalid JSON body.")
            .described(404, "No tab at that key.")
            .unauthorized(),
        Route::delete("/tabs/{key}", "tabs", "Close a tab")
            .ok::<super::tabs::Closed>("The tab is closing.")
            .described(404, "No tab at that key.")
            .unauthorized(),
        Route::post("/tabs/{key}/meta", "tabs", "Set or clear a tab label")
            .description("Labels are free-form key/value pairs shown in the GUI, the kiosk and `GET /tabs`. A `null` value removes the label.")
            .body::<MetaBody>("Label to set or remove.")
            .ok::<QueuedTag>("Accepted; the owner persists the label.")
            .described(400, "Missing key or invalid JSON body.")
            .described(404, "No tab at that key.")
            .unauthorized(),
        Route::post("/tabs/{key}/input", "tabs", "Send raw input to a tab")
            .description("Writes the body to the tab's PTY. Refused while the tab is locked.")
            .raw_body("text/plain", json!({ "type": "string", "format": "binary" }), "Bytes to send to the tab.")
            .ok::<super::input::Sent>("Bytes were queued to the tab.")
            .described(403, "The tab is locked or the credential cannot write to it.")
            .described(404, "No tab at that key.")
            .unauthorized(),
        Route::post("/tabs/by-id/{id}/share", "tokens", "Return share links for a tab")
            .description("Mints (if needed) and returns the tab's own read-write and read-only viewer token paths. Links carry only the per-tab share token, never the master token; each outbox file link is signed separately with its own path-bound HMAC.")
            .ok::<super::tokens::ShareLink>("Server-built token viewer paths for the tab.")
            .described(404, "No tab with that UUID.")
            .bearer_only()
            .unauthorized(),
        Route::post("/tabs/by-id/{id}/resize", "tabs", "Pin a tab's terminal size")
            .body::<ResizeBody>("Size to pin, or `clear` to release a pinned size.")
            .ok::<super::resize::Queued>("Accepted; the owner resizes the PTY.")
            .described(400, "Invalid size.")
            .described(404, "No tab with that UUID.")
            .unauthorized(),
        Route::post("/tabs/by-id/{id}/limits", "tabs", "Set or clear a tab's resource limits")
            .body::<LimitsBody>("Limits to apply, or `clear` to fall back to the default.")
            .ok::<super::limits::Queued>("Accepted; the owner applies the limits.")
            .described(400, "Invalid limit syntax.")
            .described(404, "No tab with that UUID.")
            .bearer_only()
            .unauthorized(),
        Route::post("/tabs/by-id/{id}/rename", "tabs", "Rename a tab")
            .description("Takes the tab's UUID, the handle `POST /tabs` returns; a numeric index is refused because it shifts under the caller. A bare body is the name, a JSON body is `{\"name\": \"...\"}`.")
            .body::<serde_json::Value>("`{\"name\": \"...\"}`.")
            .ok::<super::rename::Renamed>("Renamed; the reply repeats the index and new name.")
            .described(400, "Missing or empty name.")
            .described(404, "No tab with that UUID.")
            .unauthorized(),
        Route::post("/tabs/by-id/{id}/status", "tabs", "Report an agent's activity state for a tab")
            .body::<StatusBody>("State, optional label, and which agent is reporting.")
            .ok::<super::status::StatusAck>("State recorded.")
            .described(400, "Missing `state` or unknown value.")
            .described(404, "Missing tab id.")
            .unauthorized(),
        Route::post("/tabs/{key}/files", "files", "Upload a file into a tab's directory")
            .query_str("name", "Base name to store the file under; path separators are refused.")
            .raw_body("application/octet-stream", json!({ "type": "string", "format": "binary" }), "The file's bytes.")
            .ok::<super::files::Stored>("Stored; the reply carries the sanitised name and size.")
            .described(400, "Missing or unsafe file name.")
            .described(404, "No tab at that key.")
            .unauthorized(),
        Route::get("/tabs/{key}/files", "files", "Download or render a file from a tab's directory")
            .description("Without `view`, raw bytes are served: inline with their content type for PDF, TXT, diff, patch, JPEG, JXL/JXPL, PNG and JPX files, and as an attachment otherwise. `download=1` forces an attachment. `view=html` renders Markdown, HTML or diff documents server-side; `view=pdf` renders a Markdown document to a PDF attachment. `inline=1` forces the inline content type for the inline set plus CSS/JS/WOFF2 subresources (never HTML/SVG/XML). Accepted with the tab's share token (`?token=`) or, for a single outbox/inbox file on GET, with that file's own path-bound HMAC `?sig=` link (never valid for another path or tab action).")
            .query_str("path", "Path of the file inside the tab's directory (`outbox/…` or `inbox/…`).")
            .query("view", &json!({ "type": "string", "enum": ["html", "pdf"] }), "Render the document instead of returning raw bytes.")
            .query_bool("inline", "Serve raw bytes inline with their content type.")
            .query_bool("download", "Force an attachment even for inline-by-default file types.")
            .query_str("token", "Per-tab share token (sent by shared viewer links); per-file HMAC `sig` links are also accepted on GET for their one exact outbox/inbox path.")
            .binary(200, "The file's bytes as an attachment.")
            .media(200, "text/html", json!({ "type": "string" }), "Rendered Markdown or HTML document (`?view=html`).")
            .media(200, "application/pdf", json!({ "type": "string", "format": "binary" }), "PDF rendering (`?view=pdf`, Markdown only).")
            .described(400, "Missing or unsafe path, or an unknown `view` value.")
            .described(404, "No such file in the tab's directory.")
            .described(413, "The document is too large to render.")
            .described(415, "`?view=` on an unsupported file type, or `?view=pdf` on a non-Markdown document.")
            .described(500, "The PDF renderer failed.")
            .unauthorized(),
        Route::get("/tabs/{key}/outbox/{name}", "files", "Download or render a named file from the outbox")
            .description("Same as `GET /tabs/{key}/files` with the path taken from the URL: raw bytes inline for PDF, TXT, diff, patch, JPEG, JXL/JXPL, PNG and JPX (attachment otherwise), `download=1` forces an attachment, `view=html` renders Markdown/HTML/diff, `view=pdf` renders Markdown to PDF.")
            .query_str("view", "`html` to render Markdown/HTML, `pdf` to render a PDF; omitted returns raw bytes.")
            .query_bool("inline", "Serve raw bytes inline with their content type.")
            .query_str("token", "Per-tab share token; a per-file HMAC `sig` is also accepted on GET for its one exact outbox/inbox path.")
            .binary(200, "The file's bytes as an attachment.")
            .media(200, "text/html", json!({ "type": "string" }), "Rendered Markdown or HTML document (`?view=html`).")
            .media(200, "application/pdf", json!({ "type": "string", "format": "binary" }), "PDF rendering (`?view=pdf`, Markdown only).")
            .described(400, "Unsafe path or unknown `view` value.")
            .described(404, "No such file.")
            .described(413, "The document is too large to render.")
            .described(415, "`?view=` on an unsupported file type, or `?view=pdf` on a non-Markdown document.")
            .described(500, "The PDF renderer failed.")
            .unauthorized(),
        Route::get("/tabs/{key}/outbox", "files", "List the tab's outbox")
            .ok::<super::outbox::Tree>("Files in the tab's outbox.")
            .described(404, "No tab at that key.")
            .unauthorized(),
        Route::get("/tabs/{key}/inbox", "files", "List the tab's inbox")
            .ok::<super::outbox::Tree>("Files in the tab's inbox.")
            .described(404, "No tab at that key.")
            .unauthorized(),
        Route::post("/tabs/by-id/{id}/lock", "tabs", "Lock or unlock a tab")
            .description("A locked tab refuses `input` until unlocked. Effective now and across restarts.")
            .body::<LockBody>("The lock state to store.")
            .ok::<super::lock::Locked>("The lock state now in force.")
            .described(404, "No tab with that UUID.")
            .bearer_only()
            .unauthorized(),
        Route::post("/tabs/by-id/{id}/net", "tabs", "Cut or restore a tab's network")
            .body::<NetBody>("`{\"on\": false}` cuts the network off; `true` restores it.")
            .ok::<super::net::NetState>("The network state now in force.")
            .described(404, "No tab with that UUID.")
            .bearer_only()
            .unauthorized(),
        Route::post("/tabs/by-id/{id}/net-allow", "tabs", "Set a tab's network allowlist")
            .description("Admits the listed presets, domains and CIDRs while blocking the rest. An empty or absent set clears allowlist mode. Requires the headless daemon's nftables support.")
            .body::<NetAllowBody>("The allowlist to install.")
            .ok::<super::net::Allowlist>("The allowlist now in force.")
            .described(400, "Unknown preset or invalid CIDR.")
            .described(404, "No tab with that UUID.")
            .described(501, "The desktop GUI build cannot enforce per-tab allowlists.")
            .bearer_only()
            .unauthorized(),
        Route::post("/tabs/by-id/{id}/ssh-agent", "tabs", "Expose or hide the SSH agent in a tab")
            .body::<SshAgentBody>("Whether the tab sees the user's forwarded agent.")
            .ok::<super::ssh_agent::AgentState>("The agent setting now in force.")
            .described(404, "No tab with that UUID.")
            .bearer_only()
            .unauthorized(),
        Route::post("/tabs/by-id/{id}/schedule", "tabs", "Set an off-hours auto-lock schedule")
            .body::<ScheduleBody>("Rule and time zone to store, or an empty body to clear it.")
            .ok::<super::schedule::Stored>("The stored schedule.")
            .described(400, "Unparseable rule or missing time zone.")
            .described(404, "No tab with that UUID.")
            .bearer_only()
            .unauthorized(),
        Route::post("/tabs/by-id/{id}/bg-color", "tabs", "Set or clear a tab's colour override")
            .body::<BgColorBody>("Hex colour to set, `null` to clear it.")
            .ok::<super::tab_props::ColorApplied>("The stored override.")
            .described(400, "Invalid hex colour.")
            .described(404, "No tab with that UUID.")
            .bearer_only()
            .unauthorized(),
        Route::post("/tabs/by-id/{id}/badge", "tabs", "Set or clear a tab's badge text")
            .body::<BadgeBody>("Badge to set, `null` to clear it.")
            .ok::<super::tab_props::BadgeApplied>("The stored badge.")
            .described(400, "Invalid badge text.")
            .described(404, "No tab with that UUID.")
            .bearer_only()
            .unauthorized(),
        Route::post("/tabs/by-id/{id}/context", "tabs", "Set or clear a tab's free-text context")
            .body::<ContextBody>("Context to store, `null` or empty body to clear it.")
            .ok::<super::tab_props::ContextApplied>("The stored context.")
            .described(404, "No tab with that UUID.")
            .unauthorized(),
        Route::post("/tabs/by-id/{id}/assignment", "tabs", "Set or clear a tab's assignment")
            .body::<AssignmentBody>("Assignment to store, `null` or empty body to clear it.")
            .ok::<super::tab_props::AssignmentApplied>("The parsed assignment that was stored.")
            .described(404, "No tab with that UUID.")
            .unauthorized(),
    ]
}

fn catbus_routes() -> Vec<Route> {
    vec![
        Route::get("/tabs/{key}/catbus", "catbus", "Read the tab's agent chat session")
            .ok::<CatbusSession>("The tab's catbus session summary.")
            .described(404, "No catbus session for this tab.")
            .unauthorized(),
        Route::post(
            "/tabs/{key}/catbus/message",
            "catbus",
            "Queue a message for the tab's agent",
        )
        .body::<CatbusMessageBody>("Message text.")
        .ok::<CatbusReply>("Accepted; the reply carries the message sequence number.")
        .described(400, "Invalid JSON body.")
        .described(404, "No catbus session for this tab.")
        .unauthorized(),
        Route::get(
            "/tabs/{key}/catbus/messages",
            "catbus",
            "Read messages from the tab's agent chat",
        )
        .query_int("since", "Only messages after this sequence number.")
        .ok::<CatbusMessages>("Message tail and the absolute count.")
        .described(404, "No catbus session for this tab.")
        .unauthorized(),
    ]
}

/// Assemble the document for a running build.
#[cfg(test)]
pub(super) fn document(version: &str) -> tab_atelier_api::rocket_okapi::okapi::openapi3::OpenApi {
    tab_atelier_api::openapi::document(&info(version), &routes())
}

/// Render the document as YAML.
pub(super) fn yaml(version: &str) -> String {
    tab_atelier_api::openapi::yaml(&info(version), &routes())
}
