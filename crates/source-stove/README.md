# source-stove

Source Stove is a self-hosted repository dashboard with pluggable source
providers and an IMAP mail watcher.

## Features

- CLI account management (`source-stove user ...`)
- Card-based home page of set-up repositories, grouped by user projects
- Source provider abstraction with built-in GitHub, GitLab and Gitea layers,
  supporting multiple hosts and multiple accounts per provider
- Archived repositories are hidden; dismissing hides a repository and a
  separate Dismissed page can restore it
- Issues and open PR/MR counts shown for set-up repositories
- IMAP folder watcher: reads message headers only, recognises repository
  headers from providers, and refreshes matching repository counts. Each saved
  account also has a **Poll now** button in the Email page.
- Issue and pull-request listings are cached per repository for 24 hours,
  capped to 50 items, bypassed without fetching when the stored count is zero,
  and invalidated when a matching repository email event arrives.
- Users store an IANA timezone in Settings; all interface dates are rendered
  through one central formatter using that timezone rather than the browser
  timezone.
- Clickable issue and pull-request counts on repository cards open dedicated
  issue/PR pages. Issues show titles, Bootstrap label badges and assignee avatar
  bubbles; pull requests are grouped by target branch, sorted by creation date
  with drafts last, and show labels, approver avatar bubbles ("Approved by") and
  clearly separated assignee avatar bubbles ("Assignees").
- Clicking a pull request opens its detail page with labels, assignees,
  conversation comments and review threads. Comments are rendered through the
  `tab-atelier-render` crate to sanitized HTML (CommonMark, named emoji
  shortcodes via `emoji-expander`, and syntax-highlighted `diff` / `patch` /
  `suggestion` fences). Inline review threads carry resolved/outdated state and
  are displayed on their matching diff lines through the diff viewer's
  `extendData` slot. Each file has a persistent approval checkbox stored per
  user with the file diff hash; when the provider returns a different hash for
  that file, its approval is reset and the UI marks it changed.
- The review modal supports Comment/Approve/Reject and an "Assign myself"
  checkbox (disabled when the provider viewer is already assigned). Gitea only
  accepts comments on closed or merged pull requests, which the UI enforces.
- Live email updates are streamed to signed-in users over the authenticated
  `/api/ws` WebSocket. Matching repository pages offer a Refresh toast instead
  of auto-reloading, and the footer Console modal lists WebSocket messages and
  server pings.
- Outbound provider HTTP uses reqwest with HTTP/2 via TLS ALPN, HTTP/3 via
  `Alt-Svc` discovery with HTTP/2 fallback, Brotli + gzip decompression, native
  OS trust roots, and the versioned User-Agent
  `source-stove/<version> (+https://github.com/wdes/tab-atelier)`.
- Material Design Icons (the shared `material-design-icons` Rust crate used by
  the headless renderer) are exposed through `GET /api/icons` and used across
  the Vue UI.
- Outbound provider HTTP traffic is recorded by one central `OutboundHttp`
  audit layer (provider routes, status/outcome, actor = end user with user id
  or automation, and last action sent at). Workflow PHP HTTP calls are recorded
  into the same audit log; the Audit page browses the latest 100 entries sorted
  by last action sent at. Provider error bodies are parsed into the surfaced
  message for GitHub, GitLab and Gitea.
- Workflow actions: run system-defined PHP actions against one repository or a
  list of repositories, with action inputs and per-repository run history
- Vue 3 + Vite front end styled with Bootstrap 5.3.9, served through the
  workspace `tab-atelier-web` crate's static asset layer

## Build

```sh
# from the repository root
export PATH="$HOME/.cargo/bin:$PATH"
scripts/cargo.sh build -p source-stove

# front end assets (generated, never committed; needed for a local run)
scripts/source-stove-web-build.sh

# regenerate OpenAPI types and the typed API facade
cd crates/source-stove/web
bun run openapi:generate
```

The UI uses the generated OpenAPI client: `source-stove openapi` emits
`web/openapi.json`, `openapi-typescript` produces `src/api/types.gen.ts`, and
`scripts/gen-api-facade.mjs` generates `src/api/api.gen.ts` with
namespace/method helpers. `BaseApiClient`/`ApiClient` provide the typed fetch
layer. The build runs `scripts/check-no-any-unknown.mjs` and forbids
`any` and `unknown` TypeScript types in the source tree.

`bun run bench:diff <pr.diff>...` benchmarks the `@git-diff-view/vue` file
pipeline on unified diffs and reports per-file and total mount times.

## Run

```sh
# create an account (password is prompted, or pipe one line with --password-stdin)
source-stove --state ./stove-state user add alice

# start the server (defaults to 127.0.0.1:8090)
SOURCE_STOVE_STATE=./stove-state source-stove serve --listen 127.0.0.1:8090
```

Open `http://127.0.0.1:8090` and sign in. The home page deliberately starts
empty: enroll a source in **Sources**, then use **Discover** to set up
repositories or send them to **Dismissed**. Projects are created and populated
on the **Projects** page. Add an IMAP account on **Email**, tick folders, and
save the selection. Configure an AI connector in **Settings** if you want
Catbus review actions to run instead of being skipped. Pending workflow
approvals are listed on the **Approvals** page.

### Environment variables

- `SOURCE_STOVE_STATE`: state directory (defaults to `$XDG_STATE_HOME/source-stove`
  or `~/.local/state/source-stove`). Holds `users.json`, `data.json` and
  `session.key`, all written with owner-only permissions. The CLI refuses to
  use a state directory owned by a different UID; run it as the service user
  for an installed service.
- `SOURCE_STOVE_WEB_ROOT`: built front-end directory. Defaults to
  `/usr/share/source-stove/web` if present, otherwise the crate's `assets/`.
- `SOURCE_STOVE_IMAP_POLL_SECS`: background IMAP poll interval in seconds
  (default 30, `0` disables the worker).
- `SOURCE_STOVE_REPO_REFRESH_SECS`: background repository refresh tick in
  seconds (default 60, `0` disables the worker).
- `SOURCE_STOVE_REPO_HOT_WINDOW_SECS`: how long a repository stays hot after
  its latest stored event (default 86400).
- `SOURCE_STOVE_REPO_HOT_INTERVAL_SECS`: minimum refresh interval for hot
  repositories (default 300).
- `SOURCE_STOVE_REPO_COLD_INTERVAL_SECS`: minimum refresh interval for cold
  repositories; cold repositories are round-robined only when no hot
  repository is due (default 1800).

## Workflows

The **Workflows** page runs system-defined workflows on one or many
repositories. Workflows declare inputs and outputs, persist per-repository
results (including structured outputs and child step results), and a workflow
can call another workflow with input templates resolved from caller inputs and
previous step outputs.

Built-in workflows:

- **Update GitHub Actions and open PR** (`update-gh-actions-pr`): composite
  workflow with `title` and `description` inputs. Step `update` calls
  `update-gh-actions`; step `review` calls `catbus-review` with the generated
  diff; step `approval` calls `request-approval` and pauses until a user
  approves or refuses the diff in the **Approvals** page; step `open_pr` calls
  `open-pr` with the diff, title and description after approval. Refusing stops
  the workflow target without running `open-pr`. Empty diffs skip approval
  automatically.
- **Request user approval** (`request-approval`, kind `approval`): pauses a
  composite workflow and lists the waiting target in the Approvals inbox with
  its title, description, diff, optional AI review and verdict. Approving
  resumes the workflow; refusing marks the target `refused` and stops it.
- **AI review with Catbus agent** (`catbus-review`, kind `ai`): sends the diff
  to the per-user AI connector configured in **Settings** (Catbus agent binary,
  relay URL and token, system prompt, allowed tools, timeout). The review prompt
  belongs to the workflow action and can be overridden per run. It runs
  `catbus-agent` headless and returns `review`, `verdict`, `clean` and `note`
  outputs. When no connector is configured, or the diff is empty, the action is
  skipped with a clear note so user approval still works.
- **Update GitHub Actions to latest** (`update-gh-actions`): reads
  `.github/workflows/*.yml|yaml` from a GitHub repository, resolves each
  `uses: owner/action@ref` to the action repository's latest release (or latest
  tag), and emits a unified diff plus `files`, `changes` and `has_changes`
  outputs. It does not commit anything.
- **Open PR/MR from diff** (`open-pr`): inputs `diff`, `title`, `description`
  and optional `branch`. Applies the unified diff on a new branch and opens a
  pull request on GitHub/Gitea or a merge request on GitLab, returning `url`,
  `number`, `branch`, `files` and `skipped` outputs.
- **Validate YAML file or text** (`validate-yaml`): takes either a repository
  `file_path` input (GitHub, GitLab or Gitea) or a `yaml_text` textarea input,
  validates the YAML structure, and returns `valid`, `label`, `lines` and
  `error` outputs.

Scripts are embedded under `scripts/actions/`. They execute with the PHP
runtime resolved from `SOURCE_STOVE_PHP_BIN`, then `phpr` (the Rust PHP runtime
from php-rust), then `php`. The Debian package depends on
`phpr-cli | php-cli` so either runtime works. Each script receives a private
JSON context file as `argv[1]` (also `SOURCE_STOVE_CONTEXT`) containing
`workflow`, `run_id`, `inputs`, and `repository` metadata plus source
`base_url`, `api_base_url`, `actions_api_base_url` and token. Structured
outputs are written as a JSON object to `argv[2]` (also
`SOURCE_STOVE_OUTPUT_FILE`). Temporary files are owner-only and removed after
the run.

`diff` outputs and pull request files in the Source Stove UI are rendered
with `@git-diff-view/vue` (`DiffView`). Source Stove keeps its own persistent
per-file approval checkboxes; the library does not provide them.

## Workflow worker pool

Workflow jobs are executed by a pool of workers connected to the service over a
Unix domain socket speaking WebSocket (`workflow-worker.sock` in the state
directory, or `SOURCE_STOVE_WORKER_SOCKET`):

- The service runs the WebSocket server, a completion handler, and a scheduler.
- `source-stove-worker` is a separate binary and systemd unit
  (`source-stove-worker.service`) that connects as a WebSocket client. The
  systemd units depend on each other (`source-stove.service` wants the worker
  unit; the worker unit requires/after the service).
- For non-systemd runs, `source-stove serve` starts one embedded host worker by
  default; set `SOURCE_STOVE_EMBEDDED_WORKER=0` to disable it when running
  external worker processes/units.
- Idle worker selection cycles through the `concurrent-round-robin` crate.
- The server sends a job, and the worker must confirm it with an `accepted`
  message before executing. Unconfirmed jobs are retried on another worker
  after 2 minutes (`ACK_TIMEOUT_SECS`). Results from stale attempts are ignored.
- Server and client exchange WebSocket Ping/Pong frames every 15 seconds;
  received frames bump the worker's `last_seen_at` timestamp, shown in the
  Audit page and `GET /api/workers`.
- Job execution runs the same workflow engine (`execute_workflow_job`) as the
  embedded worker and returns outputs, steps, logs and outbound audit records.

## Debian package

The repository CI builds a `source-stove` `.deb` alongside the kiosk and proxy
packages. It installs:

- `/usr/bin/source-stove`
- `/usr/bin/source-stove-worker`
- `/usr/lib/systemd/system/source-stove.service`
- `/usr/lib/systemd/system/source-stove-worker.service`
- `/usr/share/source-stove/web/` (the built Vite front end)
- `/usr/share/doc/source-stove/README.md`

CI passes the package maintainer from the repository root manifest. For a local
build, use the same override:

```sh
MAINTAINER="$(grep -m1 '^authors = ' Cargo.toml | cut -d'"' -f2)"
cargo deb -p source-stove --maintainer "$MAINTAINER"
```

The systemd unit runs as the `source-stove` system user, keeps its state in the
unit's `StateDirectory`, and listens on `127.0.0.1:8090` by default; override the
unit's `--listen` or place it behind a TLS reverse proxy to expose it. The state directory is
owned by the service user with mode `0700`; point `SOURCE_STOVE_STATE` at that
directory when running `source-stove user add ...` as the service user. Put a
TLS-terminating reverse proxy in front if the server is reachable beyond a
trusted network.

## Provider layers

Each provider implements the `Provider` trait in
`src/providers/mod.rs` and is registered in `ProviderRegistry::builtin()`.
Sources store a provider slug, the front end loads provider metadata from
`GET /api/providers`, and the API/UI contain no provider-specific branches.
Adding a provider is a new module plus one registration line.

Email routing uses `providers::Provider::match_email` to produce an
`EmailSignal` (`provider`, `repo_path`, optional `event_type`) and
`events::EventRouter` to decide actions. The default route refreshes counts for
every recognised repository email; additional filters can be appended to the
router later to route by event type or headers.
