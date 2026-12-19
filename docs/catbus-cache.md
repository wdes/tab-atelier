# Prompt caching in `catbus-agent`

Every request `catbus-agent` sends over the Anthropic Messages wire carries
`cache_control` marks, so the provider writes the stable part of the
conversation into its prompt cache once and reads it back at the discounted
rate on later turns. A session that never hits the cache pays full price for
the same prefix every turn; one that hits pays the cache-read rate for almost
all of it.

This page says what the agent marks on its own, and how a prompt author can
place a cache breakpoint by hand where the automatic placement cannot know
the text stops being stable.

## What the agent marks automatically

Before a request leaves, `mark_breakpoints` puts a
`cache_control: {"type": "ephemeral"}` mark on:

- the last two `system` blocks (the identity text, the project brief, the
  instructions);
- the last **real** conversation turn, skipping the synthetic `<env>` turn
  the agent appends after it, so a gate or cwd change does not invalidate the
  cached history.

That is up to three breakpoints; the provider allows four per request. The
OpenAI-compatible wire has no breakpoint field, so nothing is marked there
and caching is left to the endpoint's own prefix cache.

## Placing a separator yourself

Automatic marks are a default. They cannot know where your own text stops
being stable. When you have a large prefix that stays byte-identical across
turns followed by text that changes, write

```
<!-- cache -->
```

in any text the agent sends as a prompt: an identity file, a project brief,
or a prompt given with `--prompt-file`. Everything before the marker becomes
the cached prefix, and the marker itself is removed before the request
leaves.

Example in `.catbus/identity.md`:

```
You are Tabby, a PHP and VueJS master.

<!-- cache -->

Current task notes, replaced every turn:
...
```

The marker is an HTML comment, so it is invisible wherever the markdown is
rendered. A block may hold several markers: each splits the block and marks
the text before it.

### The four-breakpoint budget

A request may carry four breakpoints in total. Separators are placed first
and spend that budget; the automatic marks fill only what is left and never
double-mark a block. A fifth separator is still stripped from the text but
places no breakpoint, so a request can never exceed the provider's limit.

A marker with nothing but whitespace before it is removed without placing a
breakpoint: there is no text there to cache. A text block that held nothing
else disappears, and a message left empty is dropped by the same pass that
cleans up empty content.

### On an OpenAI-compatible endpoint

The OpenAI-compatible wire has no `cache_control`. The marker is stripped so
the model never reads the syntax; caching there is the endpoint's own prefix
cache.

## Checking what will be sent

`--dry-run --prompt-file <path>` builds the request through the same code as
a real call and prints its shape without sending anything:

```sh
catbus-agent --dry-run --prompt-file ask.txt
```

```
dry run: relay wire, nothing sent
system: 641 bytes in 3 blocks
tools: 17 tools, 22037 bytes
messages: 2
body: 23182 bytes
dry run: nothing sent
```

A separator in the identity or the brief shows up as an extra system block:
`system: ... in 3 blocks` where the same text without a marker reports two.
The debug log line reports both counts:

```
relay request: 0 messages reshaped, 0 empty blocks or turns pruned, 1 user cache separators, 4 cache breakpoints
```

Set `RUST_LOG=debug` to see it. In a tab the log goes to the agent's log file;
with `--no-tui` it goes to stderr.
