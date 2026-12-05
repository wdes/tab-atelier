# pi in a tab

[pi](https://pi.codes) is a terminal coding agent, like Claude Code and codex.
tab-atelier supports it as a first-class agent tab: the LED, the hover label,
the notification dot and `--session` auto-resume all work, and pi can reach the
relay or `tab-atelier-proxy` even when the tab's internet is off.

Launch it with:

```sh
tab-atelier pi              # or: tab-atelier pi --session <id> to resume
```

and pick **Agent-only mode: pi** (`tab-atelier agent-only pi`) to have every
new tab do that.

## Why a launcher rather than hooks

The other agents each have somewhere to put a hook on disk:

| agent | how it gets wired |
|---|---|
| `claude` | `/etc/claude-code/managed-settings.json`, installed by the deb |
| `catbus` | the `catbus-agent` binary itself is the integration |
| `codex` | `scripts/codex-agent.sh`, plus rollout-file discovery |
| `pi` | `tab-atelier pi`, which passes `--extension /usr/share/tab-atelier/pi-extension.js` |

pi has no system-wide hook file and no `ANTHROPIC_BASE_URL` support, so both
halves live in one extension we ship and hand to pi on the command line. Bare
`pi` therefore runs without any of this — deliberately: tab-atelier only
redirects the traffic of an agent it launched itself.

## What the extension does

`assets/pi-extension.js` is the whole bridge. Status reporting is gated on the
tab environment and the gateway half only does anything when
`ANTHROPIC_BASE_URL` is set, so it is safe to `--extension` anywhere.

**Status hooks.** Over the same `set-status` / `set-context` channel Claude's
hooks use (binary from `TAB_ATELIER_BIN`, so both editions work):

| pi event | reports |
|---|---|
| `session_start` | `thinking`, `--kind pi`, `--session <id>` (the resume token) |
| `input` (interactive) | `thinking`, and the prompt as the hover label |
| `tool_execution_start` | `thinking --label <tool>` |
| `tool_execution_end` | `thinking` (label cleared) |
| `agent_settled` | `waiting` — the turn ended, the tab is yours |
| `ui_prompt_start` / `ui_prompt_end` | `waiting` while a dialog blocks, `thinking` after |
| `session_shutdown` | `idle --label __clear__`, label cleared |

The brief (`tab-atelier brief`, the same text the Claude `SessionStart` hook
injects) is added once per process as a stable system-prompt section named
`tab-atelier` — the pi-shaped equivalent of a hook's `additionalContext`. It is
stable text, so it stays inside pi's cache prefix instead of costing a re-read
every turn. `TAB_ATELIER_NO_BRIEF=1` opts out, exactly as it does for Claude.

**Gateway.** Claude honours `ANTHROPIC_BASE_URL` natively; pi does not. When
that variable is set, the extension registers the built-in `anthropic` provider
with that `baseUrl`, keeping pi's model catalog, and pins the credential to
`ANTHROPIC_API_KEY` when one is present so a stored pi login cannot race ahead
of the relay token.

That single mechanism covers both paths, because both are just that variable:

```sh
# relay mode: every tab already gets these, so pi needs nothing extra
tab-atelier relay on

# tab-atelier-proxy, per tab
tab-atelier env set ANTHROPIC_BASE_URL https://proxy.example.com/anthropic
tab-atelier env set ANTHROPIC_API_KEY  tap_xxxxxxxx
```

Both accept `x-api-key`, which is what pi sends. The proxy's tool policy still
applies — a whitelist that does not know pi's tool names strips them before the
model sees them (see [docs/proxy-tools.md](proxy-tools.md)).

## Resuming

The extension reports pi's session id on `session_start`, so a saved tab has
`agent_kind = "pi"` and `agent_session_id = <uuid>` in `tabs.json`, and comes
back as `tab-atelier pi --session <uuid>`. It goes through the launcher, not
bare `pi`, so the restored tab keeps its hooks and can be resumed again. A
session in a custom `--session-dir` is not covered: only the id is reported.

## What a response cost

pi knows the tokens of a response but not its price: that depends on the backend
the gateway routed to. So the extension reads the rates from the price list the
gateway publishes (`GET /v1/models`, the same feed the dashboard prices with) and
multiplies them out per response. The last response's cost and the running
session total sit in pi's footer:

```
&euro;0.0041 &middot; session &euro;0.0312
```

Each response is priced at **its own model's** rate: the gateway publishes one
entry per model, already resolved to the rate in force. Cached tokens are priced
at the cache rate, which pi reports separately from `input` (a real response
reads `input: 139, cacheRead: 2432`).

Rates can be quoted in more than one currency, so totals are kept **per
currency** rather than summed into one number. `$` and `&euro;` render as symbols;
anything else shows its code (`0.0035 GBP`), because a wrong glyph on a money
figure is worse than four extra characters. `TAB_ATELIER_PRICE_DISPLAY` is not
needed - the currency comes from the price line itself.

With no price list reachable (no gateway, or an older proxy), the footer stays
silent rather than showing a made-up figure.

## Context window and compaction

The `deepseek-*` names carry OpenAI-era limits. The extension declares the
window the gateway actually serves (`contextWindow: 1_000_000`) and a 64k
output cap, because that cap governs compaction summaries too: at 8k a summary
of a long turn is truncated and pi fails with "generation hit the token cap and
the summary is incomplete".

pi compacts when free context drops below `compaction.reserveTokens` (16k by
default), so a 1M window compacts around 984k. For an earlier warning, set the
reserve in `<agent-dir>/settings.json` (`~/.pi/agent` unless
`PI_CODING_AGENT_DIR` says otherwise):

```json
{ "compaction": { "reserveTokens": 100000 } }
```

Extensions cannot write settings - `pi.getSettings()` only reads - so this one
value stays the user's to choose.

## The prompt line

The echoed prompt is prefixed with `> `, the same marker as a quoted line.
`TAB_ATELIER_PROMPT_PREFIX` overrides it (an empty value turns it off).

This is a transcript transform, not a change to the input widget: pi offers
`registerMarkdownTransformer` for user messages and no setting for the
composer's own glyph.

## Debugging

The extension swallows every failure so a broken hook can never disturb the
agent, which also means it cannot tell you why it did nothing. Turn on the trace
first when a pi tab misbehaves:

```sh
tab-atelier env set TAB_ATELIER_PI_DEBUG 1   # then open a new pi tab
```

It appends what it saw to `~/.local/state/tab-atelier/pi-extension.log`
(`TAB_ATELIER_PI_DEBUG_FILE` overrides the path): the tab id, whether
`ANTHROPIC_BASE_URL` and its key were present, which provider was registered,
the resolved CLI, and every `set-status`/`set-context` call with its exit code
and stderr. Reading the first few lines usually answers both questions this
integration raises:

- **the tab is not shown as an agent** — no `set-status` lines, or non-zero
  exits, mean the hooks are not reaching the daemon. Bare `pi` (started without
  `tab-atelier pi`) loads no extension at all, so it reports nothing.
- **pi cannot authenticate** — `base_url=(unset)` means the tab has no gateway,
  and pi falls back to its own stored login. With a gateway set, the line shows
  which provider and key were pinned.

Other handles:

- `tab-atelier pi` warns on stderr and still starts pi if the asset is missing.
- `TAB_ATELIER_PI_EXTENSION=/path/to/pi-extension.js tab-atelier pi` overrides
  the asset (handy when editing it).
- The model catalog is untouched: only the endpoint changes. To see which
  endpoint pi actually calls, point `ANTHROPIC_BASE_URL` at a local listener
  and watch it get hit.
- `TAB_ATELIER_NO_BRIEF=1` keeps the agent brief out of the system prompt,
  exactly as it does for Claude.

