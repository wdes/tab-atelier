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

/** Prefix for the echoed prompt. `TAB_ATELIER_PROMPT_PREFIX` overrides it. */
const PROMPT_PREFIX = process.env.TAB_ATELIER_PROMPT_PREFIX ?? "> ";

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
            // The real window is what the gateway routes to, and it is far
            // larger than the OpenAI-era 128k these names come with. Declaring
            // 1M puts pi's compaction threshold at window minus
            // `compaction.reserveTokens` (16k by default), i.e. around 984k,
            // instead of compacting a healthy session at 112k.
            contextWindow: 1_000_000,
            // The cap applies to compaction summaries as well as replies. At
            // 8k a summary of a long turn is cut off mid-sentence and pi
            // reports "generation hit the token cap and the summary is
            // incomplete"; 64k leaves room for a full summary.
            maxTokens: 64_000,
          },
          {
            id: "deepseek-v4-pro",
            name: "deepseek-v4-pro (via gateway)",
            reasoning: true,
            input: ["text"],
            cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
            // The real window is what the gateway routes to, and it is far
            // larger than the OpenAI-era 128k these names come with. Declaring
            // 1M puts pi's compaction threshold at window minus
            // `compaction.reserveTokens` (16k by default), i.e. around 984k,
            // instead of compacting a healthy session at 112k.
            contextWindow: 1_000_000,
            // The cap applies to compaction summaries as well as replies. At
            // 8k a summary of a long turn is cut off mid-sentence and pi
            // reports "generation hit the token cap and the summary is
            // incomplete"; 64k leaves room for a full summary.
            maxTokens: 64_000,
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

  // ---- spend reporting -------------------------------------------------
  //
  // pi knows the tokens of every response but not what they cost here: the
  // price depends on the backend the gateway routed to, and that is the
  // gateway's business, not pi's. So the rates are read from the price list the
  // gateway publishes (`GET /v1/models`) and multiplied out per response, which
  // keeps the number currency-correct instead of assuming dollars.
  //
  // Rates arrive as `{currency, unit_tokens, kind, price}`. Several currencies
  // can appear at once, so totals are kept per currency rather than summed into
  // one meaningless number.
  let rates = null;

  function currencyText(amount, currency) {
    // A symbol only where it is unambiguous. GBP is deliberately shown as a
    // code: a pound sign reads as a pound but the rate may be any sterling
    // quote, and a wrong glyph on a money figure is worse than four extra
    // characters. Written as escapes so the source stays ASCII: the non-ASCII
    // push check would otherwise reject the file, and a symbol is not worth
    // that. USD and EUR are the only ones with an unambiguous glyph.
    const symbol = { USD: "$", EUR: "\u20ac" }[currency];
    const digits = Math.abs(amount) < 1 ? 4 : 2;
    const value = amount.toFixed(digits);
    return symbol ? `${symbol}${value}` : `${value} ${currency}`;
  }

  /** Running totals, per currency: several can be in play at once. */
  const sessionCost = {};

  function addSpend(perCurrency) {
    for (const [currency, amount] of Object.entries(perCurrency)) {
      sessionCost[currency] = (sessionCost[currency] ?? 0) + amount;
    }
  }

  function showSpend(ctx, perCurrency) {
    const entries = Object.entries(perCurrency);
    if (entries.length === 0) return;
    const parts = entries.map(([currency, amount]) => currencyText(amount, currency));
    const totals = Object.entries(sessionCost).map(([currency, amount]) =>
      currencyText(amount, currency),
    );
    // Footer status: visible without stealing a transcript line, and it stays
    // until the next response replaces it.
    try {
      ctx.ui.setStatus("tab-atelier-cost", `${parts.join(" + ")} \u00b7 session ${totals.join(" + ")}`);
    } catch {
      // no footer in this mode
    }
  }

  /** Rates from the gateway, best effort: no list means no cost figure. */
  async function loadRates() {
    if (!baseUrl) return;
    try {
      const response = await fetch(`${baseUrl.replace(/\/$/, "")}/v1/models`, {
        headers: process.env.ANTHROPIC_API_KEY
          ? { "x-api-key": process.env.ANTHROPIC_API_KEY }
          : {},
      });
      if (!response.ok) return;
      rates = await response.json();
      debugLog(`price list loaded (${response.status})`);
    } catch (err) {
      debugLog(`price list unavailable: ${err}`);
    }
  }

  /** Every `{currency, kind, price, unit_tokens}` object anywhere in the list. */
  function priceLines(node, out = []) {
    if (!node || typeof node !== "object") return out;
    if (
      typeof node.currency === "string" &&
      typeof node.price === "number" &&
      typeof node.kind === "string"
    ) {
      out.push(node);
      return out;
    }
    for (const value of Array.isArray(node) ? node : Object.values(node)) {
      priceLines(value, out);
    }
    return out;
  }

  /** The entry for `model`, or undefined when the list does not price it. */
  function entryFor(model) {
    const entries = rates?.data ?? (Array.isArray(rates) ? rates : []);
    const byId = (id) =>
      entries.find((e) => e && (e.id === id || e.name === id || e.display_name === id));
    if (model) {
      const hit = byId(model);
      if (hit) return hit;
      // A provider may report a dated or suffixed id; accept the longest
      // published id it starts with, which is still one model, not a blend.
      const near = entries
        .filter((e) => e && typeof e.id === "string" && model.startsWith(e.id))
        .sort((a, b) => b.id.length - a.id.length)[0];
      if (near) return near;
    }
    // Never fall back to pricing every model at once: that was the bug, and it
    // quoted the sum of the whole catalogue for a single request.
    return entries.length === 1 ? entries[0] : undefined;
  }

  /** What one response cost, per currency. Empty when the rate is unknown. */
  function responseCost(usage, model) {
    if (!rates || !usage) return {};
    const entry = entryFor(model);
    if (!entry) return {};
    const lines = priceLines(entry);
    if (lines.length === 0) return {};
    // pi keeps these apart - `input` excludes the cached counts, as the
    // 1035/1536/2573 split on a real response shows - so each is charged at
    // its own rate rather than the whole prompt at the input rate.
    const tokens = {
      input: usage.input ?? 0,
      output: usage.output ?? 0,
      cache_read: usage.cacheRead ?? 0,
      cache_write: usage.cacheWrite ?? 0,
    };
    const out = {};
    for (const line of lines) {
      const count = tokens[line.kind];
      if (!count) continue;
      const unit = line.unit_tokens || 1_000_000;
      out[line.currency] = (out[line.currency] ?? 0) + (count * line.price) / unit;
    }
    return out;
  }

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
    // Rates are needed by the first response, so fetch them alongside the brief
    // rather than on demand: a per-response fetch would put a network round trip
    // between the answer and its cost.
    loadRates().catch(() => {});
    if (!briefAllowed()) return;
    try {
      const result = await run(["brief"]);
      if (result?.code === 0 && result.stdout) brief = result.stdout;
    } catch {
      // no brief is a missing nicety, not a failure
    }
  });

  pi.on("message_end", async (event, ctx) => {
    // Fired for every message - user, tool-result, custom - so the role check
    // is what makes this a per-response figure rather than a per-event one.
    if (event?.message?.role !== "assistant") return;
    const usage = event.message.usage;
    debugLog(`assistant message_end usage=${JSON.stringify(usage)}`);
    if (!usage) return;
    // The message carries the model the provider actually served, which is
    // what the gateway priced.
    const spent = responseCost(usage, event.message.model);
    if (Object.keys(spent).length === 0) return;
    addSpend(spent);
    debugLog(`spend ${JSON.stringify(spent)}`);
    showSpend(ctx, spent);
  });

  pi.on("before_agent_start", async (event, ctx) => {
    if (!brief) return;    refreshSession(ctx);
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

  // The prompt line, as it is echoed back into the transcript. pi renders user
  // messages through its markdown pipeline and gives extensions a hook for it
  // (`registerMarkdownTransformer`), which is the only supported way in: there
  // is no setting for the composer's own glyph. Prefixing here is therefore a
  // transcript change, not a change to the input widget - blank lines stay
  // blank so a multi-line prompt keeps its shape.
  try {
    pi.registerMarkdownTransformer(
      (markdown) =>
        markdown
          .split("\n")
          .map((line) => (line.trim() === "" ? line : `${PROMPT_PREFIX}${line}`))
          .join("\n"),
      { messageTypes: ["user"] },
    );
  } catch (err) {
    debugLog(`registerMarkdownTransformer failed: ${err}`);
  }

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
