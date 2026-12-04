// SPDX-License-Identifier: MPL-2.0

// Static imports, not `require`: pi loads this file as an ES module, where
// `require` is not defined (the call would throw inside debugLog's try and the
// trace would silently never be written).
import { appendFileSync, mkdirSync } from "node:fs";
import { homedir } from "node:os";
import { dirname } from "node:path";

/**
 * tab-atelier bridge for the pi coding agent.
 *
 * Installed at /usr/share/tab-atelier/pi-extension.js and passed with
 * `--extension` by the `tab-atelier pi` launcher (src/cli/pi.rs). It does two
 * jobs, and the status half stays inert outside a tab-atelier tab:
 *
 *  - status hooks. pi reports thinking/waiting, its session id and the
 *    submitted prompt over the same `set-status`/`set-context` channel
 *    Claude's hooks use, so a pi tab gets the LED, the hover label and
 *    `--session` auto-resume exactly like a claude tab. The agent brief is
 *    added as a stable system-prompt section, the pi-shaped equivalent of the
 *    `additionalContext` a Claude SessionStart hook returns.
 *  - gateway. When `ANTHROPIC_BASE_URL` is set — relay mode exports it in
 *    every tab, and a per-tab env can point it at tab-atelier-proxy — pi's
 *    built-in `anthropic` provider is redirected there with the key that
 *    gateway expects. Claude honours that variable natively; pi does not.
 *
 * Everything here is best effort: a missing CLI or a dead daemon must never
 * disturb the agent, so every failure is swallowed.
 */

const IN_TAB = Boolean(process.env._TAB_ID);

/** Same opt-out `claude-hook` honours: unset/empty/`0` means "do brief". */
function briefAllowed() {
  const optOut = (process.env.TAB_ATELIER_NO_BRIEF ?? "").trim();
  return !(optOut && optOut !== "0");
}

/** The daemon's own binary first, then the two package names as fallbacks. */
const BIN_CANDIDATES = [
  process.env.TAB_ATELIER_BIN,
  "tab-atelier",
  "tab-atelier-headless",
].filter(Boolean);

/** The prompt label tab-atelier shows on hover; skips what claude-hook skips. */
function contextLabel(text) {
  const trimmed = String(text ?? "").trim();
  if (!trimmed) return null;
  // Slash commands, flag shims and synthetic wrapper prompts (`<command-name>`)
  // are not what the user wrote.
  if (trimmed.startsWith("-") || trimmed.startsWith("/") || trimmed.startsWith("<")) {
    return null;
  }
  return trimmed.slice(0, 200);
}

/**
 * Optional trace, for when a tab "does not detect pi" or "cannot auth".
 *
 * Everything here is best effort and every failure is swallowed, which is right
 * for a live agent but means the integration cannot say why it did nothing.
 * `TAB_ATELIER_PI_DEBUG=1` appends what it saw (environment, resolution, every
 * CLI call and its exit code) to `$TAB_ATELIER_PI_DEBUG_FILE`, or to
 * `${XDG_STATE_HOME:-~/.local/state}/tab-atelier/pi-extension.log`.
 */
function debugLog(message) {
  if (!(process.env.TAB_ATELIER_PI_DEBUG ?? "").trim()) return;
  try {
    const stateHome = process.env.XDG_STATE_HOME || `${homedir()}/.local/state`;
    const path =
      process.env.TAB_ATELIER_PI_DEBUG_FILE || `${stateHome}/tab-atelier/pi-extension.log`;
    mkdirSync(dirname(path), { recursive: true });
    appendFileSync(path, `${new Date().toISOString()} ${message}\n`);
  } catch {
    // A logger that breaks the agent is worse than no logger.
  }
}

export default function tabAtelier(pi) {
  const baseUrl = (process.env.ANTHROPIC_BASE_URL ?? "").trim();
  debugLog(
    `start in_tab=${IN_TAB} tab=${process.env._TAB_ID ?? "-"} ` +
      `base_url=${baseUrl || "(unset)"} key=${process.env.ANTHROPIC_API_KEY ? "set" : "(unset)"}`,
  );
  if (baseUrl) {
    const apiKey = (process.env.ANTHROPIC_API_KEY ?? "").trim();
    const credential = apiKey ? { apiKey: "$ANTHROPIC_API_KEY" } : {};
    try {
      // The built-in provider keeps its model catalog; only the endpoint (and,
      // when relay mode gave us one, the key) changes. Pinning the key also
      // stops a stored pi login from racing ahead of the relay token.
      pi.registerProvider("anthropic", { baseUrl, ...credential });
      debugLog(`provider anthropic -> ${baseUrl} (key ${apiKey ? "pinned" : "left to pi"})`);
    } catch (err) {
      // An older pi without registerProvider still gets the status hooks.
      debugLog(`registerProvider(anthropic) failed: ${err}`);
    }

    try {
      // pi's built-in `deepseek` provider is a separate catalog: asking for
      // `--model deepseek-flash` selects it and then fails with "No API key
      // found for deepseek", because the key in this tab belongs to the
      // gateway, not to DeepSeek. Overriding that provider onto the same
      // Anthropic-wire endpoint makes DeepSeek's own model names resolve
      // through the gateway instead.
      //
      // The model id is the only thing that crosses: no model is chosen here,
      // and none is chosen by the caller. Whatever id arrives, the gateway maps
      // it to whatever the operator configured, so this stays provider-agnostic
      // - swap the relay for a different backend and these names still work.
      pi.registerProvider("deepseek", {
        baseUrl,
        ...credential,
        api: "anthropic-messages",
        models: [
          {
            id: "deepseek-flash",
            name: "deepseek-flash (via gateway)",
            reasoning: true,
            input: ["text"],
            cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
            contextWindow: 128_000,
            maxTokens: 8_192,
          },
          {
            id: "deepseek-v4-pro",
            name: "deepseek-v4-pro (via gateway)",
            reasoning: true,
            input: ["text"],
            cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
            contextWindow: 128_000,
            maxTokens: 8_192,
          },
        ],
      });
      debugLog(`provider deepseek -> ${baseUrl} (anthropic wire, gateway decides)`);
    } catch (err) {
      debugLog(`registerProvider(deepseek) failed: ${err}`);
    }
  } else if (IN_TAB) {
    // The usual cause of "cannot auth" inside a tab: no gateway configured, so
    // pi falls back to its own login while the tab holds a relay token.
    debugLog("no ANTHROPIC_BASE_URL: pi will use its own stored credentials");
  }

  if (!IN_TAB) {
    debugLog("not inside a tab: status reporting disabled");
    return;
  }

  // Resolved lazily: the first name that actually spawns wins and is reused, so
  // a stale TAB_ATELIER_BIN falls back instead of silently losing the hooks.
  // (`pi.exec` does not reject on a missing binary — it resolves code 1 with an
  // ENOENT on stderr — so that is what a spawn failure looks like here.)
  let bin = null;
  let binProbe = null;
  let session = "";
  let brief = null;

  function spawnFailed(result) {
    return result?.code !== 0 && /ENOENT/.test(result?.stderr ?? "");
  }

  // Resolved once, lazily, so that concurrent hooks cannot race ahead of each
  // other: the first name that actually spawns wins and is reused.
  function resolveBin() {
    binProbe ??= (async () => {
      for (const name of BIN_CANDIDATES) {
        try {
          if (!spawnFailed(await pi.exec(name, ["--help"], { timeout: 10_000 }))) {
            return name;
          }
        } catch {
          // not this one
        }
      }
      return null;
    })();
    return binProbe;
  }

  async function run(args) {
    bin ??= await resolveBin();
    if (!bin) {
      debugLog(`no tab-atelier binary found (tried ${BIN_CANDIDATES.join(", ")}): ${args.join(" ")}`);
      return null;
    }
    const result = await pi.exec(bin, args, { timeout: 10_000 });
    // Traced, not thrown: a non-zero exit here is the usual reason a tab shows
    // no state, and without this line the failure is invisible.
    debugLog(`${bin} ${args.join(" ")} -> ${result?.code} ${(result?.stderr ?? "").trim().slice(0, 200)}`);
    return result;
  }

  /** Fire and forget: status reporting must never delay the agent loop. */
  function fire(args) {
    try {
      run(args).catch(() => {});
    } catch {
      // best effort only
    }
  }

  function status(state, extra = []) {
    fire([
      "set-status",
      state,
      "--kind",
      "pi",
      ...(session ? ["--session", session] : []),
      ...extra,
    ]);
  }

  function refreshSession(ctx) {
    try {
      session = ctx.sessionManager.getSessionId() || session;
    } catch {
      // an older pi without the accessor: no resume token, status still works
    }
  }

  pi.on("session_start", async (_event, ctx) => {
    refreshSession(ctx);
    brief = null;
    status("thinking");
    if (!briefAllowed()) return;
    try {
      const result = await run(["brief"]);
      if (result?.code === 0 && result.stdout) brief = result.stdout;
    } catch {
      // no brief is a missing nicety, not a failure
    }
  });

  pi.on("before_agent_start", async (event, ctx) => {
    if (!brief) return;
    refreshSession(ctx);
    try {
      // A named, stable section: pi patches the system prompt once and keeps
      // the cache prefix intact across turns.
      event.systemPromptOptions.sections = {
        ...(event.systemPromptOptions.sections ?? {}),
        "tab-atelier": brief,
      };
    } catch {
      // no system prompt to shape in this mode
    }
  });

  pi.on("input", async (event, ctx) => {
    if (event.source !== "interactive") return;
    refreshSession(ctx);
    status("thinking");
    const label = contextLabel(event.text);
    if (label) fire(["set-context", label]);
  });

  pi.on("tool_execution_start", async (event) => {
    status("thinking", ["--label", event.toolName]);
  });

  pi.on("tool_execution_end", async () => {
    status("thinking");
  });

  // The turn is over: pi is back at the prompt, waiting for the user.
  pi.on("agent_settled", async () => {
    status("waiting");
  });

  // A dialog/confirm is blocking on the user — that is "waiting", not work.
  pi.on("ui_prompt_start", async () => {
    status("waiting");
  });

  pi.on("ui_prompt_end", async () => {
    status("thinking");
  });

  pi.on("session_shutdown", async () => {
    // The tab outlives the agent: clear both the LED and the hover label.
    status("idle", ["--label", "__clear__"]);
    fire(["set-context", "--clear"]);
  });
}
