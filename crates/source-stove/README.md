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
  headers from providers, and refreshes matching repository counts
- Vue 3 + Vite front end styled with Bootstrap 5.3.9, served through the
  workspace `tab-atelier-web` crate's static asset layer

## Build

```sh
# from the repository root
export PATH="$HOME/.cargo/bin:$PATH"
scripts/cargo.sh build -p source-stove

# front end assets (already committed under assets/ after changes)
cd crates/source-stove/web
bun install
bun run build
```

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
save the selection.

### Environment variables

- `SOURCE_STOVE_STATE`: state directory (defaults to `$XDG_STATE_HOME/source-stove`
  or `~/.local/state/source-stove`). Holds `users.json`, `data.json` and
  `session.key`, all written with owner-only permissions.
- `SOURCE_STOVE_WEB_ROOT`: built front-end directory. Defaults to
  `/usr/share/source-stove/web` if present, otherwise the crate's `assets/`.
- `SOURCE_STOVE_IMAP_POLL_SECS`: background IMAP poll interval in seconds
  (default 30, `0` disables the worker).

## Debian package

The repository CI builds a `source-stove` `.deb` alongside the kiosk and proxy
packages. It installs:

- `/usr/bin/source-stove`
- `/usr/lib/systemd/system/source-stove.service`
- `/usr/share/source-stove/web/` (the built Vite front end)
- `/usr/share/doc/source-stove/README.md`

CI passes the package maintainer from the repository root manifest. For a local
build, use the same override:

```sh
MAINTAINER="$(grep -m1 '^authors = ' Cargo.toml | cut -d'"' -f2)"
cargo deb -p source-stove --maintainer "$MAINTAINER"
```

The systemd unit runs as the `source-stove` system user, keeps its state in the
unit's `StateDirectory`, and listens on `0.0.0.0:8090`. The state directory is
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
