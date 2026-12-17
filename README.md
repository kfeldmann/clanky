![Clanky](clanky.jpg)
# Clanky

An AI coding agent/harness for the terminal, written in Rust.

## Features

- Small, simple, efficient. Low resource consumption
- Terminal interface (TUI) or pure command line (perfect for scripting)
- Open source with no spyware
- Isolation/safety comes from containeraization, not from built-in rules
- Three provider plugins included. You can write additional provider plugins easily in any language
- Parallel subagents
- Multimodal input (send images and text as input - output is always text)
- Full control over sampling parameters
- Export sessions as Markdown
- Resume previous sessions; can name session files for easy identification
- Report per-session token usage and cost (`session-cost.py`)

To get started, read the [QUICKSTART.md](QUICKSTART.md).

## Configuration & context

Clanky reads configuration and context from two scopes. The **user scope**
holds your personal, machine-wide preferences; the **project scope** holds
settings and instructions for one project. Both use the same layout, all
entries optional:

```text
~/.clanky/                  user scope
./.clanky/                  project scope (the cwd is the project root)
├── settings.toml           settings
├── SYSTEM.md               system prompt text
├── AGENTS.md               agent instructions
├── skills/                 skills, loaded into the context
│   ├── <name>.md           plain markdown skill
│   └── <name>/SKILL.md     pi-style directory skill
├── prompts/                prompt templates, invoked as /<name> slash commands
│   └── <name>.md
├── logs/                   provider plugin stderr logs (project scope only)
└── sessions/               session files (project scope only)
```

Provider plugins are **not** configured here: they are discovered on `$PATH`
(see [Provider plugins](#provider-plugins) below).

### Precedence

The layering rule is **user < project** for everything, applied per
resource:

| Resource            | On a name clash                          |
| ------------------- | ---------------------------------------- |
| `settings.toml`     | project field wins (per-field overlay; `[sampling]` merges per key); CLI flags win over both |
| prompt templates    | project `prompts/<name>.md` shadows the user one |
| skills              | project `skills/<name>.md` shadows the user one |
| `SYSTEM.md`/`AGENTS.md` | additive: read user first, project second, so project text lands later in the context (most backends weight later system messages more) |

A project-root `AGENTS.md` (the ecosystem convention) is honored in
addition to `./.clanky/AGENTS.md`, and comes after both scopes.

#### Taking over the user scope: `override`

Layering is *additive* by default: the project extends what the user scope
provides. Some projects want the opposite — none of your personal system
prompt, skills or settings, only the project's. Say so with `override` in
`settings.toml`:

```toml
override = ["system", "skills"]
```

| Value      | User scope resource it stops reading               |
| ---------- | ------------------------------------------------- |
| `settings` | `~/.clanky/settings.toml` — every setting comes from the project file (or its built-in default) |
| `system`   | `~/.clanky/SYSTEM.md` — the system prompt is the project's alone |
| `skills`   | `~/.clanky/skills/` — only project skills exist    |

- The listed resource is **not read at all** from the user scope. An
  absent project copy then means *none*, not "whatever the user had".
- The override covers only the resource it names. `system` does not touch
  `AGENTS.md` (that is agent instructions, not the system prompt), so the
  user `AGENTS.md` is still layered; `skills` does not touch `SYSTEM.md`.
  Prompt templates have no override and are always layered.
- `override` is accepted in either file for consistency. In the user file
  it is equivalent to dropping your own configuration for every project.
- Lists from both scopes union: a project that overrides `skills` cannot
  un-override a `system` its user file took over.
- An unknown value is a parse error naming the accepted ones — never a
  silently ignored entry.
- When an override is in play, both front ends say so once at startup
  (`INFO: override: not reading the user scope's SYSTEM.md, skills/ …` on
  stderr, or the same line in the TUI transcript), and `/system` repeats
  it — the effect of an override is *absence*, which is otherwise easy to
  mistake for a bug.

### `settings.toml`

All fields are optional; unknown keys are rejected with a parse error.

| Field      | Type             | Meaning                                            |
| ---------- | ---------------- | -------------------------------------------------- |
| `override` | array of strings | User-scope resources to stop reading (`settings`, `system`, `skills`); see [above](#taking-over-the-user-scope-override) |
| `provider` | string           | Provider name (e.g. `deepinfra`)                   |
| `model`    | string           | Model identifier as known to the provider          |
| `thinking` | string           | Thinking budget in tokens (`1024`) or `off`        |
| `sampling` | table           | Sampling parameters passed to the provider verbatim, e.g. `temperature = 0.7` |
| `max_tool_rounds` | integer  | Cap on chat rounds per turn (`0` = unlimited)       |
| `max_retries` | integer       | Retries for a retryable provider error (`0` = never retry; default `5`) |
| `prompt`   | string           | Prompt text (mainly useful on the CLI, not in a file) |
| `session`  | boolean          | `false` disables session recording in every mode (default: on) |
| `project`  | string           | Label shown at the left of the TUI input prompt (TUI only) |
| `timeout_seconds` | integer  | Default tool-call timeout in seconds (`bash` calls without their own `timeout_seconds` run unbounded when unset; `edit` ignores it; values past `Instant`'s range are rejected) |
| `thinking_passback` | string  | How much reasoning is sent back to the provider: `off`, `previous-turn` (default) or `all` |

Example:

```toml
provider = "deepinfra"
model = "meta-llama/Llama-3.3-70B-Instruct"
thinking = "off"

[sampling]
temperature = 0.7
top_p = 0.9
repetition_penalty = 1.1
```

Notes:

- `override` is a declaration about *which files are read*, not a setting:
  it has no CLI flag, is not part of the effective-settings dump or the
  session's `settings` records, and lists from the two scopes union rather
  than being overlaid. Its effect is visible where it happens — the
  context (and `/system`) and the startup note.
- `thinking = "off"` really turns thinking off: it is sent to the provider
  as an explicit zero budget, which each provider maps onto its backend's
  "disable reasoning" knob (DeepInfra and LiteLLM send
  `reasoning_effort: "none"`; Anthropic omits the `thinking` block, which
  that API treats as off). Leaving `thinking` unset is *not* the same thing:
  the backend's default then applies, which on reasoning models (e.g.
  DeepSeek, GLM) means a reasoning trace **is** produced.
- `thinking` is a **budget**, and what a budget buys depends on the
  provider. On Anthropic it becomes `{"type": "enabled", "budget_tokens":
  N}`, which returns readable thinking text on the `4-x`/`4-6` models but
  not on the `5-5` family (thinking runs, the signature comes back, the
  text is empty). A `[sampling] thinking` entry — e.g.
  `{ type = "adaptive", display = "summarized" }` — wins over the derived
  one, which is how to get visible thinking on `5-5`; see the
  [Anthropic notes](#anthropic).
- `thinking_passback` decides how much of the conversation's reasoning rides
  later requests. The current turn's rounds always keep theirs — inside a
  tool loop that passback is correctness (Anthropic and DeepSeek require
  it; omitting it silently disables thinking for the rest of the turn), and
  the milestone's measurements show the tool loop is where the cost is
  anyway. The knob is therefore a window over *turns*: `previous-turn` (the
  default) keeps the current turn's rounds and drops earlier turns',
  `all` keeps everything, and `off` sends no blocks at all — a real off,
  byte-identical to a provider that has no such concept (and honored as
  given even on Anthropic, where it means thinking degrades after the first
  tool round). Only whole turns are ever dropped, never part of a round:
  Anthropic accepts only a prefix of the newest assistant message's
  thinking run, so trimming mid-run is a 400. Set it on the CLI with
  `--thinking-passback`, or live in the TUI with
  `/thinking-passback <off|previous-turn|all>`. See
  [the cost report notes](#cost-reports-for-saved-sessions-session-costpy)
  for what each window costs.
- Sampling keys and values are passed to the provider backend **verbatim**:
  any parameter the backend accepts works here (`seed`,
  `repetition_penalty`, `reasoning_effort`, `top_k`, …) and the backend
  validates them, so an invalid value fails at call time with the server's
  own error — Clanky never rejects or rewrites a sampling value itself.
  Values may be any TOML value; a string that is JSON (e.g. `"0.7"`) is sent
  as that JSON value, so `temperature = "0.7"` and `temperature = 0.7` mean
  the same thing (a string like `"high"` stays a string). The request's
  structural fields (`model`, `messages`, `tools`, …) are set by
  the provider and cannot be overridden through `sampling`. The one
  exception is `stream` on the Anthropic provider: setting `stream =
  false` there is honored end to end (see above).
- `max_retries` covers transient provider failures — rate limits (429
  `Model busy`), backend errors, and network timeouts. Retries use
  backoff growing ×1.25 per retry (500 ms, 625 ms, 781 ms, 976 ms, 1.2 s,
  …, capped at 30 s), honoring a server
  `Retry-After` when it asks for longer — including past the 30 s cap,
  since the server's instruction wins over the backoff — and are shown in
  the transcript
  (TUI) or on stderr (pipe mode). A round that already streamed content is
  never replayed, so a retry cannot duplicate output. Set it on the CLI
  with `--max-retries`.
- `timeout_seconds` sets the **default tool timeout**, applied to any tool
  call that does not pass its own `timeout_seconds` (today that is only
  `bash` — the `edit` tool ignores it; see below). Unset — the default —
  means unbounded, exactly as before; a per-call `timeout_seconds` on the
  call always wins over the configured default, in both directions. Set it
  on the CLI with `--timeout-seconds`, or live in the TUI with
  `/timeout <seconds|off>` (`off` clears back to unbounded). A value too
  large for a real deadline (past `Instant`'s range, ~292 billion years
  with seconds — a typo, not a timeout) is rejected up front with an
  error rather than silently turning into "no timeout". An expired
  killable call (e.g. `bash`) is real cancellation: the whole command tree
  is TERM/KILLed and the model sees the timeout error.
- Precedence is per field: CLI flag > project file > user file, and a
  scope only overrides fields it actually sets. For `[sampling]` the merge
  is per key: keys set in a higher layer win, and keys set only in a lower
  layer are kept — `--sampling "top_p=0.9"` never drops a `temperature`
  from `settings.toml`.

### The `bash` tool

Commands run in the project directory with **no timeout**: they run until
they finish. If the model wants a deadline it passes `timeout_seconds`
(any positive number of seconds up to `Instant`'s range) on the call —
and a configured default
(`timeout_seconds` setting, `--timeout-seconds`, `/timeout`) applies when
the call passes none. The per-call value always wins over the configured
default; without either, a command runs unbounded. A `timeout_seconds`
value too large for a real deadline (past `Instant`'s range) is rejected
with an error instead of silently disabling the timeout. Any deadline is
honored by killing the command's **whole process tree** (TERM, then KILL)
when it expires, so grandchildren cannot outlive the deadline and wedge
the call. Without any deadline the group is never killed and the command
runs until it exits on its own (terminal ctrl+c propagates through
Clanky's own turn cancellation as before). Output sent to the model is
capped at 20 000 characters (then `… (output truncated)`).

In the TUI, `Esc` stops a running command the same way a deadline does —
the whole process group is killed — and the call returns what the command
printed before it was killed, with `[cancelled by user]` as the final line
instead of an exit status. That is a *result*, not an error: the model sees
the partial output and the reason, and can react to it. The calls of that
round that had not started yet never run; each still gets a result saying
so, so the conversation stays valid.

A `clanky` process cancelled from outside with `SIGTERM` — a timed-out
`clanky-subagents` job, a `kill` — stops a running command the same way
before exiting: the command's whole process group is TERM/KILLed, so
nothing it started keeps modifying the workspace after clanky is gone.

### The `edit` tool

The `edit` tool replaces a literal substring in an existing file. The model
passes `path`, `old_string`, `new_string`, and optionally `replace_all: true`.
Matching is byte-for-byte literal — no patterns, no wildcards — so the text
in the tool call is exactly the text in the file (there is no read-before-edit
requirement; the model reads files through `bash`). Its description asks the
model to prefer it over `sed -i` and `python3` heredocs for changing files,
and to call it several times in one round for several edits.

- Zero matches fails with `not found` (naming the file). When the text is
  present but *whitespace* differs (tabs vs spaces, trailing whitespace,
  reflowed lines, CRLF), a whitespace-insensitive second pass locates it and
  the error names the line **and quotes the file's own bytes there**, so the
  model can retry with the right text instead of re-reading the file. That
  pass is diagnostic only — it never applies a match, so the literal rule
  still holds.
- Multiple matches fail without `replace_all`, naming the match count, the
  lines they start on, and asking for more surrounding context — with
  `replace_all: true` every occurrence is replaced.
- On success the result is a short confirmation, `Replaced N occurrence(s)
  in <path> (line 42)` — the line or lines the change now occupies, or the
  distinct start lines for `replace_all`. No file contents, no diff: the
  tool call in the conversation already carries both strings. The line
  numbers are the one fact it does not, and they say where the change landed.

Line numbers describe the file **after** the edit — the state the model's
next read or edit will see.

Failures are data: they are fed back to the model as normal tool results
(rendered red in the TUI, like a non-zero bash exit) so it can recover, not
turn errors. There is no permission boundary — `bash` already writes
anywhere; the tool's value is intent and actionable failure messages.

### The `view-image` tool

The `view-image` tool puts an image file into the model's context, for
multimodal models. The model passes `path`; the tool reads the file,
base64-encodes it, and returns a result whose text is a size note
(`623 bytes`, `256 kb`, `1.2 mb`) and whose image list carries the data
beside the text. The TUI never displays the image — the transcript shows
the size note like any tool result; the image is image → model only (the
model never generates images).

- The media type is resolved from the file's magic bytes when the format
  carries one (JPEG, PNG, GIF, WEBP) and from the filename extension
  otherwise (HEIC/HEIF/AVIF and any misnamed file); an unrecognizable
  file with no known image extension fails with a data error the model
  can recover from.
- A model that cannot accept images 400s, and the backend's own error is
  surfaced unchanged — there is no local capability whitelist.
- Files larger than 5 MB — and anything that is not a regular file
  (`/dev/zero`, FIFOs) — are rejected with a clean error (checked via
  `metadata()` before any read, so a model-directed path to a multi-GB
  file or an endless special file cannot be pulled into the session); the
  error tells the model to inspect or downsize the file with `bash`
  instead.
- On the wire, a tool result's images ride with the result: OpenAI-
  compatible providers (DeepInfra, LiteLLM) get `image_url` data-URI
  parts in a `user` message that follows the run of `tool` messages
  (their `tool`-message schema accepts only plain-string content),
  Anthropic gets `image` source blocks inside the `tool_result` block.
  The image `user` message comes after the *whole run* of consecutive
  `tool` messages, not after each one: a proxy that translates to
  Anthropic (LiteLLM → Bedrock) groups only consecutive `tool` messages
  into the one `user` message of `tool_result` blocks that must
  immediately follow the assistant's `tool_use` blocks — an interleaved
  image message splits the run and the model rejects the request with
  "`tool_use` ids were found without `tool_result` blocks immediately
  after" (observed live via LiteLLM → Bedrock, parallel `view-image`
  calls). One message at the end of the run keeps every `tool` message
  adjacent; its images are the run's images in tool-result order.
- Session files record the image in full base64 so a replay reconstructs
  exactly what the model saw (a screenshot is ~300–400 KB encoded —
  expect large JSONL lines). `/md` exports an `_attached image_` note
  instead of the payload.

### Session precedence note

Sessions always live in the **project scope** (`./.clanky/sessions/`);
there is no user-scope session store.

A session file is created **owner-only** (`0600`) and the plugin log
(`.clanky/logs/plugin-<name>.log`) likewise: both can carry the
unredacted conversation — tool output from a command like `env`, plugin
stderr — so they are not world-readable. The mode is set when the file is
created, not afterwards, so there is no window where it is not. An
*existing* file's permissions are left alone: tightening those is the
owner's call.

Sessions are recorded in **both** modes — the TUI and print mode (`-p`)
autosave alike. `--no-session` (or `session = false` in settings.toml;
the flag wins) turns recording off in every mode: no session file is
created, `--resume` is rejected (nothing to load into, nothing would be
saved), the TUI's `/name` and `/resume` commands report that sessions are
off, and the status line shows `(no session)`. `/md` still works: it
exports what the screen showed.

`--resume NAME` resumes a saved session in both modes (the TUI also opens
a picker of saved sessions when `NAME` is omitted): the transcript and the
full conversation history are restored, and the turn's records append to
the same file.

The restored history is exactly what the model saw, thinking included: a
round's reasoning blocks (the opaque `signature`/`redacted` payload a later
request passes back, see the provider notes) are stored on its `thinking`
record and folded back onto the assistant message of that same round on
resume, so continuing a resumed conversation sends the same passback
payload the live session would have. They are replayed **verbatim** — a
block is never repaired, reordered or invented, because the provider
verifies it and rejects an altered one. A block is an opaque payload (a
signature is often a kilobyte or two), so sessions that think get somewhat
larger JSONL lines; a round with no payload keeps the old record shape
exactly. Whether the restored payload actually rides the next request is
the [`thinking_passback`](#settings-toml) window's decision, exactly as in
a live session — the history always holds it; the window decides what is
sent.

> **A session file is trusted input.** Passed-back reasoning is
> model-authored text that the model treats as authoritative context, so a
> hand-edited session file (or a `/md --thinking` export edited and fed
> back) becomes an instruction channel the model will follow. Treat a
> session file you did not produce as untrusted: it can make the model do
> things its prompt did not ask for. The same applies to `/md --thinking`
> exports, which contain that text verbatim in fenced blocks.

### Settings records

Every session file starts with a `settings` record: provider, model, and
the merged settings a turn runs with (thinking, `[sampling]`,
`max_tool_rounds`, `max_retries`, `project`, `timeout_seconds`; unset
fields are elided). The session header carries only `version` and
`created` — provider/model moved into the settings records (old session
files with a provider/model header still resume fine). Whenever settings
change mid-session — `/model`, `/provider`, `/thinking`, `/sampling`,
`/timeout`, or a model default adopted from the plugin handshake — one
settings record is written, in the order the changes happen. Each record
is a full snapshot of the effective settings, so folding a session's
records in order (later records win per field, `[sampling]` per key)
reconstructs the settings state as of the end of that session.

On `--resume` the records never *set* values: the folded state is
compared against the settings you are resuming with and, when they
differ, one change record (a snapshot of the new active settings) is
appended — from the resumed session's perspective the settings changed
mid-session, in order.

`--name NAME` starts a session under a fixed name instead of the generated
timestamped one (same validation as `/name`, in both modes). An invalid
name is a **usage error that aborts the run** — the name is never quietly
replaced with a generated one, and no session file is created.
`--name` together with `--resume` is a usage error too — the resumed file
already has its name (`/name` can still rename it mid-session).

### Usage records and the cost indicator

Every completed chat round writes one `usage` record — `promptTokens`,
`completionTokens`, and, when the backend reports it, `cachedTokens` (the
part of the prompt the provider served from its prompt cache). Rounds
simply sum: each round is its own billed request, and a turn re-sends the
conversation every round.

`cachedTokens` is recorded because the status line's cost estimate prices
that portion at the provider's cache-read rate rather than the full input
rate. That rate is dramatically cheaper (on DeepInfra, $0.006/Mtok against
$0.20/Mtok for one current model), and a long agentic session serves the
bulk of each re-sent prompt from cache — so a resumed session that dropped
the field would re-price most of its prompt tokens at ~33× and show a
cost far above what the same session showed before it was quit.
`/resume` therefore restores the cached share along with the totals, and
the cost continues from the same number. Records written before the field
existed (absent, not null) load fine and simply carry no cached share.

The same `usage` records let you price finished sessions offline, in more
detail than the status line shows — see
[`session-cost.py`](#cost-reports-for-saved-sessions-session-costpy) below.

Sessions autosave as the conversation happens. When a turn is cut short —
a provider error mid-stream, `Esc` stopping the turn in the TUI, or
`ctrl+c` quitting while the answer is still streaming — the partially
streamed round (thinking and text) is consolidated and written anyway, so
no streamed content is lost:
`/resume` restores exactly what the terminal showed, and continuing the
conversation (e.g. "please continue") sends the full chat as context.
Partial tool calls (arguments that were still streaming) and tool results
that never completed are not kept; a tool call that a stop cut short keeps
its `[cancelled by user]` result, and calls that never ran get a result
saying so, so the message list stays a valid chat.

The transcript is printed straight to the terminal — no alternate
screen, no mouse capture — so scrolling and copy/paste are your
terminal's own (native scrollbar or wheel, native text selection), and
the conversation stays in the terminal after clanky quits. `ctrl+l`
erases the visible screen (scrollback is kept).

### Cost reports for saved sessions (`session-cost.py`)

`session-cost.py` (in the repository root; needs only `python3`) reads
session files and reports their usage — and, given prices, their cost —
broken down by where the tokens went:

```sh
./session-cost.py                                   # tokens, ./.clanky/sessions
./session-cost.py --pricing "$0.03 cached, $0.15 in, $0.50 out" tmp/*.jsonl
```

With no FILE arguments it reads `./.clanky/sessions`. Arguments are
session files or directories of them (`tmp/` reads `tmp/*.jsonl`).
Without `--pricing` the report is token counts; with it, dollar costs.

`--pricing` takes the prices exactly as DeepInfra's model page lists
them — `$0.03 cached, $0.15 in, $0.50 out / 1M` is accepted verbatim
(the `/ 1M` is understood; the labels `in`, `out` and `cached` are what
matter, in any order and any case). Prices are per million tokens. `in`
and `out` are required; `cached` may be omitted, in which case cached
prompt tokens are priced at the input rate — the same fallback the TUI's
status line uses when the catalog does not separate the two.

The report attributes billed usage to four categories:

- **Thinking** — the assistant's reasoning blocks.
- **Tools** — tool calls (their arguments) and tool results.
- **User** — the prompts you typed.
- **Agent** — the assistant's visible answers.

The session file records one `usage` record per chat round, which gives
prompt, completion and cached totals but not how they split by content
type. So `session-cost.py` splits each round's tokens by character count:
completion tokens go to the categories of that round's own output
(thinking, answer, tool-call arguments), and prompt tokens go to the
categories of everything recorded before it — so context is billed where
it was made.

**Thinking is both output and input.** It is billed as output when the
model produces it, and since M23 it is also *sent back*: a round's
reasoning rides the prompts of later rounds, so a later prompt is larger
than the visible records suggest. The reporter attributes that to
Thinking, using the cost model of whichever provider shaped the block —
the two are not the same, and using one ratio for both is wrong:

| provider | what is on the wire | measured input cost |
| -------- | ------------------- | ------------------- |
| Anthropic | the opaque `signature` (the text is not billed as input at all — measured identical `input_tokens` with the text emptied or padded by 8,000 chars) | ≈ **0.15 tokens per signature char** (0.13–0.20 over six blocks) |
| DeepInfra / DeepSeek | `reasoning_content`, i.e. the thinking *text* | ≈ **4.49 chars/token**, like any other text (~1,800 chars = +401 prompt tokens) |

The reporter tells them apart from the block itself: a block with a
`signature` (or a `redacted` block's `data`) is the Anthropic shape, one
with text and no signature is the OpenAI-compatible shape. Signature
characters are converted to the same character-equivalent units the other
rows use (0.15 × 4.49 ≈ 0.67), so the shares stay comparable.

How much reaches a prompt is the [`thinking_passback`](#settings-toml)
window, read from the session's own `settings` records. Each turn uses the
window that was in effect when it started, so a mid-session change (or a
trailing settings record with no prompt after it) affects only turns that
start after it. The default, `previous-turn`, keeps the current turn's
rounds — the tool loop — and drops earlier turns'. Measured over the
maintainer's own saved sessions
(73.3M prompt tokens), replaying the passback arithmetic at the measured
rates gives, per policy:

| policy | added prompt tokens | vs. no passback |
| ------ | ------------------- | --------------- |
| immediately previous round only | +0.98M | +1% |
| current turn only (the tool-loop rounds) | +40.6M | **+56%** |
| previous turn | +10.4M | +14% |
| all turns | +53.4M | +73% |

Two of those rows are not reachable by the knob. Only a prefix of whole
turns may be dropped (Anthropic 400s on a trimmed run), and the current
turn's rounds must keep theirs — intra-turn passback is correctness on
Anthropic and DeepSeek. So "immediately previous round only" would trim
the newest run and "previous turn" would drop the tool loop: what is left
is `previous-turn` (the default, which *is* "current turn only" —
**+56%**) and `all` (**+73%**), with `off` at zero. The intra-turn share
is 76% of the all-turns cost, which is the number that matters: the
expensive part is the tool loop, and there it is mandatory.

Two things keep that affordable — prompt caching still applies to the
passed-back prefix (the marginal cost is cache-read priced), and Anthropic
filters and bills only the blocks it keeps, so over-sending there is free.
DeepInfra/DeepSeek have no server-side filter: what you send is what you
pay for, which is why `thinking_passback = "off"` exists.
`--thinking-passback off|previous-turn|all` re-attributes the whole report
as a "what if" without re-running anything.

Shares are by characters, not tokens, so a category row is an estimate.
The rows always add up to the billed usage exactly, so the **Total** is
the real total — the same number as the session's `usage` records priced
at the given rates, which is what a provider bills. The system prompt
(AGENTS.md, skills, …) is not in the session file at all and is spread
across the categories in the same proportion. Images a tool result
carried are left out of the character counts, since their base64 length
says nothing about what the model was billed for them. Sessions recorded
before M23 carry no blocks, so they attribute nothing to Thinking on the
prompt side — which is what those sessions actually sent.

```text
summarize-ch-04-n5p2
====================
  Thinking:  $0.004891
  Tools:     $0.009124
  User:      $0.000183
  Agent:     $0.000237
  -------------------
  Total:       $0.0144

  zai-org/GLM-5.3-Flash · in 175,435 · out 12,212 · cached 149,888 · 12 rounds
```

The footer restates the billed totals and the round count. With more
than one session, a grand total follows the reports. A session that used
several models is priced entirely at the one `--pricing` given, with a
note on stderr. `--selftest` checks the attribution math against
built-in sessions (one blockless, one with passed-back reasoning) and
exits.

## Skills

Skills are reference material for the agent: each is a markdown file listed
(name, description, path) in the system prompt, and read into the
conversation only when a task matches its description. Drop them in
`~/.clanky/skills/<name>.md` (user scope) or `.clanky/skills/<name>.md`
(project scope; shadows the user one on a name clash). An optional YAML
front matter block may carry a `description:`.

Optional, ready-made skills live in this repository's `contrib/skills/` —
copy the ones you want into either scope. Current entries:

- `parallel-subagents` — when and how to fan work out to parallel Clanky
  subagents via `clanky-subagents` (see also
  [Parallel subagents](#parallel-subagents-clanky-subagents)).

## Provider plugins

Clanky core contains no provider-specific code. Every provider is a separate
executable named `clanky-provider-<name>` on `$PATH`, speaking a small JSONL
protocol over stdin/stdout (see `design-docs/provider-protocol.md`). This means:

- **Zero config.** Install `clanky` and `clanky-provider-deepinfra` (both from
  the same workspace) and Clanky finds the provider on `$PATH`:

  ```sh
  cargo install clanky clanky-provider-deepinfra
  ```

  (Both land in `~/.cargo/bin`, which is on `$PATH`.)

- **Any language.** A plugin is a process; the contract is JSON over stdio.
  There is a complete ~90-line Python example in
  [`examples/hello-world-provider/`](examples/hello-world-provider/).
- **Provider name comes from the handshake, not the filename.** The binary
  `clanky-provider-deepinfra` reports `name: "deepinfra"` when it starts, and
  Clanky registers it under that name (`--provider deepinfra`, sessions, and
  settings all keep working).
- **No settings table.** A plugin reads its own credentials from the
  environment, which it inherits from Clanky (`DEEPINFRA_API_KEY` /
  `DEEPINFRA_TOKEN` / `DEEPINFRA_URL`); Clanky never handles provider keys.
- **Isolation.** Each plugin is a long-lived subprocess (one per session,
  spawned lazily on first use). Its stderr goes to
  `./.clanky/logs/plugin-<name>.log` (created owner-only, `0600` — it can
  carry secrets the plugin echoed), never to the chat; a crash mid-turn
  surfaces an error and the plugin is respawned on the next turn.

The provider's default model (used when neither settings nor `--model` name
one) is advertised by the plugin at handshake, so Clanky keeps no hardcoded
per-provider table.

### DeepInfra

Reasoning models on DeepInfra (DeepSeek, GLM, Kimi, Ling, …) produce a
reasoning trace by default, which streams as Clanky's thinking. To disable
it, set `thinking = "off"` (or pass `--thinking off`): the provider sends
DeepInfra's documented `reasoning_effort: "none"`. Leaving `thinking` unset
does **not** disable it — DeepInfra's default is to reason.

A thinking budget is quantized onto DeepInfra's `reasoning_effort` ladder
(`none`/`minimal`/`low`/`medium`/`high`/`xhigh`/`max`, per the per-model
docs in DeepInfra's model browser — the chat-completions API reference
still documents only a subset): `0`→`none`, `<500`→`minimal`, `<1682`→`low`,
`<5661`→`medium`, `<19051`→`high`, `<64107`→`xhigh`, else `max`. A
`reasoning_effort` set in `[sampling]` wins over the derived value.

The reasoning is also passed back: each round's reasoning text goes back on
the next request as `reasoning_content` (measured live at ≈1 prompt token
per 4–5 characters — real context, not decoration, and prompt-cached like
the rest of the prefix). DeepInfra treats `reasoning` as an alias of that
field but silently ignores `thinking_blocks`, `reasoning_details` and
`thinking`, so Clanky sends `reasoning_content` and nothing else.

### Built-in providers

| Provider | Binary | Credentials |
| --- | --- | --- |
| DeepInfra | `clanky-provider-deepinfra` | `DEEPINFRA_API_KEY` (or `DEEPINFRA_TOKEN`), optional `DEEPINFRA_URL` |
| LiteLLM proxy | `clanky-provider-litellm` | `LITELLM_API_KEY`, optional `LITELLM_BASE_URL` |
| OpenRouter | `clanky-provider-openrouter` | `OPENROUTER_API_KEY`, optional `OPENROUTER_BASE_URL`, `OPENROUTER_HTTP_REFERER`, `OPENROUTER_TITLE` |
| Anthropic | `clanky-provider-anthropic` | `clanky-provider-anthropic login` (OAuth) — or `ANTHROPIC_API_KEY`; optional `ANTHROPIC_BASE_URL` |

All four ship from this workspace:

```sh
cargo install \
  clanky \
  clanky-provider-deepinfra \
  clanky-provider-litellm \
  clanky-provider-openrouter \
  clanky-provider-anthropic
```

The OpenAI-compatible plugins (DeepInfra, LiteLLM, OpenRouter) are built on a shared
library crate, `clanky-provider-openai`: the `ureq` backend, the SSE framer,
`Retry-After` parsing, the OpenAI stream-chunk types and accumulator, and the
message/tool serializers live there once. The Anthropic plugin uses the same
SSE framer and `Retry-After` parser. Each plugin keeps only what is its own —
URL joining, catalog parsing and hints, the error-envelope unwrapping, the
thinking→effort ladder, and the documented reasoning passback shape.

### OpenRouter

The OpenRouter plugin reaches every model on [OpenRouter](https://openrouter.ai/)
through its OpenAI-compatible `POST /api/v1/chat/completions`.

```sh
export OPENROUTER_API_KEY=sk-or-v1-...    # required
clanky --provider openrouter -p "say hi"
```

Optional:

```sh
export OPENROUTER_BASE_URL=https://openrouter.ai/api/v1   # the default; used verbatim
export OPENROUTER_HTTP_REFERER=https://your.app           # app attribution, sent as HTTP-Referer
export OPENROUTER_TITLE="Your App"                        # app attribution, sent as X-OpenRouter-Title
```

The two attribution headers change nothing functionally and are sent only when
you set them — no default title, no default referer.

The built-in default model is `deepseek/deepseek-v4.1-flash` (1M context,
tools, non-mandatory reasoning). Override it with `model` in settings or
`--model`. Clanky still defaults to the `deepinfra` provider, so an
OpenRouter-only setup also sets `provider = "openrouter"` (or passes
`--provider openrouter`).

Notes:

- **Thinking maps onto `reasoning.effort`, and the translation is lossy.**
  `--thinking <budget>` becomes a top-level `reasoning: {"effort": …}` object
  on the same ladder as DeepInfra/LiteLLM (`0`→`none`, `<500`→`minimal`,
  `<1682`→`low`, `<5661`→`medium`, `<19051`→`high`, `<64107`→`xhigh`, else
  `max`). Unlike DeepInfra, an OpenRouter effort is **a fraction of the
  request's output token limit**, not an absolute budget: `max`/`xhigh` ≈95%,
  `high` ≈80%, `medium` ≈50%, `low` ≈20%, `minimal` ≈10%. The budget keeps its
  meaning ("how hard to think"); the number itself does not reach the API. A
  `reasoning` (or `reasoning_effort`) entry in `[sampling]` wins over the
  derived object.
- **`--thinking off` is only reliable where the model allows it.** `none` is
  rejected by models whose catalog entry says `reasoning.mandatory: true`
  (53 of the 248 models a key sees, in the 2026-11 catalog), and it is absent
  from many models' `supported_efforts` lists. The plugin sends what you asked
  for and OpenRouter's 400 comes back verbatim. The catalog hint is not
  surfaced in the picker yet — `ModelInfo` v1 has no field for it — so check
  the model's OpenRouter page if `--thinking off` 400s. Nothing is ever
  silently upgraded from `none` to a higher effort.
- **Reasoning is passed back as `reasoning_details`.** Each round's finished
  blocks go back on its assistant message in OpenRouter's documented union:
  a readable block as `{"type":"reasoning.text","text":…,"signature":…}` and an
  encrypted one as `{"type":"reasoning.encrypted","data":…}`. Only `type` and
  the payload are sent; `id`/`format`/`index` are omitted, which live
  round-trips confirmed the API accepts. The payload itself goes back
  byte-exact, whatever the backend checks: an Anthropic-signed block is
  verified (an altered signature is a 400), while an OpenAI/Grok encrypted
  blob is accepted unchanged. Clanky does **not** send `reasoning_content`
  here: that field is an undocumented alias on OpenRouter's
  chat-completions schema.
- **What you see is not always what is passed back.** There are two reasoning
  shapes in the wild and they behave differently:

  | what the stream carries | what you see | what is passed back |
  | --- | --- | --- |
  | `reasoning.text` deltas (DeepSeek, most open models) | the text | the same text as `reasoning.text` |
  | `reasoning.text` with a `signature` (Anthropic) | the text | text **and** signature, merged into one block |
  | `reasoning.summary` deltas (OpenAI o-series/GPT reasoning, Grok) | the summary | **nothing from the summary** — the opaque `reasoning.encrypted` blob that follows is the payload |
  | `reasoning.encrypted` | nothing (it is opaque) | the blob, verbatim |

  A summary is a *description* of the reasoning, not the reasoning: passing it
  back as `reasoning.text` would forge a payload the model never produced. On
  those models Clanky therefore shows you the summary and sends back only the
  encrypted blob — which is why OpenAI/Grok rounds look like they have
  reasoning to show but carry no readable trace in the request.
- **A `200` is not a success.** OpenRouter reports mid-generation failures
  inside the stream — a chunk with a top-level `error` object, and/or a choice
  whose `finish_reason` is `"error"`. Both end the turn as an error carrying
  the provider's own text; a stream that stops with no `finish_reason` at all
  is reported as a cut-off answer, never as a successful `stop`.
- **`402` means two different things.** Credits or the key's own limit
  exhausted (`openrouter_credits`, `openrouter_key_limit`) is a hard stop and
  is not retried. The in-flight spending budget
  (`openrouter_in_flight_budget`) is transient — it is the only `402`
  OpenRouter sends a `Retry-After` with, so the plugin honors the hint and
  retries. `429` and `503` carry `Retry-After` too and back off the same way.
- **The picker lists what your key can actually call.** The model list comes
  from `GET /api/v1/models/user` (key-scoped), not the public `/models`
  (which also lists models the key cannot use). `:batch` entries are dropped
  (they are not served by the chat endpoint at all), and a model whose
  `supported_parameters` lacks `tools` is flagged so the `/model` picker hides
  it — Clanky is agentic, so a tool-less model is a dead end. `~` rolling
  aliases and `:free` variants stay: they are legitimate choices. `--model`
  can still name anything, and OpenRouter's own error answers.
- **Prices are the base tier.** `pricing.prompt` / `completion` /
  `input_cache_read` are per-token strings, scaled to dollars per Mtok. The
  `-1` (dynamic routers like `openrouter/auto`) and `0` (`:free`) values are
  sentinels, not prices: those fields are omitted so the status line and
  picker fall back to their no-pricing path rather than showing `$-1.00` or
  `$0.00`. Per-model `pricing.overrides` tiers (prompt-length or
  time-of-day pricing) are **not** represented — the displayed price is the
  base tier.
- **`stream_options.include_usage` is not sent.** OpenRouter documents it as
  deprecated and without effect (full usage is always returned), so the plugin
  omits it and relies on the usage always arriving.

### LiteLLM

The LiteLLM plugin talks to a [LiteLLM proxy](https://docs.litellm.ai/)'s
OpenAI-compatible `/v1` surface, so one key reaches every model the proxy is
configured to serve.

```sh
export LITELLM_BASE_URL=https://your-gateway.example.com   # default: http://localhost:4000
export LITELLM_API_KEY=sk-...                              # required
clanky --provider litellm -p "say hi"
```

Notes:

- **The model list is whatever your key can see.** `/v1/models` is
  key-scoped, and the richer metadata (context window, pricing, reasoning and
  tool support) comes from `/model/info`. That endpoint is *not* one of the
  LLM API routes, so a virtual key may be denied it (403); the plugin then
  falls back to the plain catalog and simply omits the hints — a listing
  never fails because of it. (The plugin calls the bare `/model/info` path,
  not the `/v1/model/info` alias: LiteLLM's virtual-key route allowlist names
  the bare form, so a restricted key can be denied the alias with a 403.)
- **Thinking maps to `reasoning_effort`.** Clanky's `--thinking <budget>` is
  translated onto LiteLLM's effort ladder (`none`/`minimal`/`low`/`medium`/
  `high`/`xhigh`/`max`); `--thinking off` maps to `none` (the proxy's
  documented "disable reasoning" value). Values pass
  through unconditionally and the proxy validates them: asking a model for
  thinking or tools it cannot handle surfaces the proxy's own error (which
  tells you to turn thinking off, or that tools are not supported) — nothing
  is silently dropped. The heterogeneous catalog is handled at the picker
  instead: the `/model` picker hides models whose `/model/info` says they
  cannot call tools (a deal breaker for the agentic loop), though `--model`
  can still name one and gets the server's answer.
- **Built-in default model.** The default model is `claude-haiku-4-5-20251001`,
  overridable with `model` in settings or `--model`. Clanky still defaults to
  the `deepinfra` provider, so a LiteLLM-only setup also sets
  `provider = "litellm"` in `settings.toml` (or passes `--provider litellm`).
- **Reasoning is shown as thinking.** The proxy returns reasoning in
  `delta.reasoning_content`, which the plugin surfaces as Clanky's thinking
  stream. (If the proxy is configured with
  `merge_reasoning_content_in_choices: true`, reasoning is instead merged into
  the visible content and cannot be separated — the plugin does not attempt
  to split it.)
- **Reasoning is passed back.** Each round's reasoning goes back on the
  next request as both `reasoning_content` (the concatenated text) and
  `thinking_blocks` (the finished blocks, the shape LiteLLM documents as
  required for an Anthropic-backed model through the proxy). A proxy
  fronting a model with no use for either ignores them.

### Anthropic

The Anthropic plugin talks to the Messages API and authenticates either way
your account allows:

**OAuth (subscription / enterprise accounts with no API key):**

```sh
clanky-provider-anthropic login   # once per machine; headless (SSH/container)
clanky --provider anthropic -p "say hi"
```

The `login` subcommand runs a PKCE flow with no browser: it prints an
authorize URL, you open it anywhere, and paste the code back. Credentials
live in `~/.clanky/providers/anthropic/credentials.json` (0600) and are
refreshed automatically before expiry — a running session included, since an
access token only lives about 8 hours: when it expires mid-session the next
request refreshes it rather than failing. If the API rejects a token anyway
(revoked, or expired server-side early), that 401 is taken as authoritative:
the token is replaced and the request retried once. The refresh token is
finite and rotates on every refresh — when it expires (weeks later),
requests start failing with an actionable `auth` error and you re-run
`login`. Re-running `login` works while Clanky is up: the next request picks
up the fresh credentials, no restart needed.

**API key (if your account has one):**

```sh
export ANTHROPIC_API_KEY=sk-ant-...
clanky --provider anthropic -p "say hi"
```

An explicitly set key wins over stored credentials (your choice, not the
program's). The key path sends the documented `x-api-key` headers and your
system prompts as-is; the OAuth path sends bearer headers, identifies as
Claude Code (the identity system block is prepended to your system
prompts), and is the only surface that needs that. Everything else —
streaming, tools, thinking — is identical through both.

Streaming is the default. Setting `stream = false` in your `sampling`
config takes the non-streaming path end to end: the request goes out with
`stream: false`, the whole response body is read at once, and it is
translated into the same streamed chunks every other provider emits —
so nothing downstream changes, only the wire shape to the API.

Long turns that Anthropic interrupts server-side (`pause_turn` stop
reason) resume automatically: the partial response is sent back as-is and
the request repeated, per Anthropic's continuation contract, until the
turn really finishes — the same round cap that bounds tool-call loops
bounds a runaway continuation.

Mid-stream failures are errors, not silent truncations: Anthropic reports
them as an `error` event after the HTTP 200 (an overload, for example), and
a stream that ends without `message_stop` is treated as a cut-off answer.
The provider's error message is surfaced, and whatever text already streamed
is kept in the partial round.

Notes:

- The default model is `claude-haiku-4-5-20251001` (from the live catalog;
  overridable with `model` in settings or `--model`).
- The model list comes from `GET /v1/models` on the authenticated account.
- Token usage counts the whole prompt: `promptTokens` is Anthropic's
  `input_tokens` plus cache reads (`cache_read_input_tokens`) and cache
  writes (`cache_creation_input_tokens`), and `cachedTokens` is the
  cache-read portion of it. Usage fields are merged across stream events,
  so an output-only `message_delta` keeps the prompt counts reported by
  `message_start`.
- `ANTHROPIC_BASE_URL` overrides `https://api.anthropic.com`.
- Thinking blocks are captured whole, signature included, and passed back
  verbatim on the next request: the round's blocks ride its assistant
  message as content blocks, first in the block list and unmodified (the
  API verifies the signature and answers any alteration with a 400). This
  keeps thinking enabled through tool loops — a history whose assistant
  messages lack their thinking blocks silently disables thinking on the
  `4-x`/`4-6` models, so the passback is a correctness fix there and a
  fidelity win elsewhere. An empty-text block is the normal case, not an
  error: the signature is the reasoning, and the text is a display
  convenience the API may withhold (see the next section).

#### Thinking: what you actually see, and how to see it

`thinking = "<budget>"` is sent to the Messages API as
`{"type": "enabled", "budget_tokens": <budget>}`. On the **`4-x`/`4-6`
family** that mode returns readable thinking text by default, so the
transcript shows it. On the **`5-5` family** (`claude-sonnet-5-5`,
`claude-haiku-5-5`, `claude-opus-5-5`) `enabled` runs thinking but returns
an **empty** `thinking` field with a populated signature — thinking is
working and being passed back, but there is no text to display. On those
models `display: "summarized"` is ignored under `enabled`; only `adaptive`
produces text:

| model family | request | readable thinking text |
| --- | --- | --- |
| `4-x` / `4-6` | `enabled` | yes (default) |
| `4-x` / `4-6` | `enabled` + `display: "omitted"` | no |
| `5-5` | `enabled` (+ any `display`) | **no** |
| `5-5` | `adaptive` + `display: "summarized"` | yes |
| `5-5` | `adaptive` (no `display`) | no |

Measured live against `api.anthropic.com`: on `5-5` under `enabled`, rounds
reported `output_tokens_details.thinking_tokens` in the 1100–1300 range
while the thinking text was empty — the reasoning ran and the signature
came back, but there was nothing to show.

To get visible thinking on a `5-5` model, set the thinking object yourself
in `[sampling]` (a `thinking` entry there wins over the budget-derived
one):

```toml
provider = "anthropic"
model = "claude-sonnet-5-5"
thinking = "32000"          # inert while [sampling] sets `thinking`

[sampling]
thinking = { type = "adaptive", display = "summarized" }
output_config = { effort = "xhigh" }
```

- **`display = "summarized"` is required** — `adaptive` alone also returns
  empty text.
- **`effort` is the dial on `5-5`, not the budget.** On the same prompt,
  `low` and `medium` returned no thinking text while `high`, `xhigh` and
  `max` did (155 / 309 / 552 characters). The budget setting is not sent
  in `adaptive` mode — `adaptive` + `budget_tokens` is a 400
  (`thinking.adaptive.budget_tokens: Extra inputs are not permitted`).
- **A `[sampling] thinking` entry overrides `thinking = "off"` too**, since
  the more specific setting wins. Don't set both.
- **Expect less text when tools are present.** The same prompt produced
  ~1900 characters of thinking with no `tools` array and ~180–210 with
  one: the model decides a tool call needs less deliberation. That is the
  model's choice, not a Clanky bug.

### Writing a provider plugin

A plugin is a program that:

1. Reads one JSON message per line from stdin and writes one per line to
   stdout (stderr is ignored except for logging).
2. Answers `hello` with its `name`, `capabilities`, and `defaultModel`.
3. Answers `listModels` with its catalog.
4. Answers `chat` with `chunk` events and exactly one terminal `done`/`error`.
5. Exits when stdin closes.

Reasoning models may hand a round's reasoning blocks back to the client as
`thinkingBlock` chunks (the opaque payload a later request must pass back —
a signature, or a redacted block's data); the client then puts them on the
assistant message's `thinking` field, and a plugin that understands them
sends them back **unmodified**. Both are optional and additive: a plugin
that emits none, and a plugin that ignores the field, behaves exactly as
before. The in-repo providers pass them back — Anthropic as content blocks
before the text, DeepInfra as `reasoning_content`, LiteLLM as both
`reasoning_content` and `thinking_blocks` — which is a working reference
for a new plugin's passback arm. The spec's §5 and §6 have the shapes.

See `design-docs/provider-protocol.md` for the full spec and
[`examples/hello-world-provider/clanky-provider-hello-world`](examples/hello-world-provider/clanky-provider-hello-world)
for a minimal working example. To try it:

```sh
export PATH="$PWD/examples/hello-world-provider:$PATH"
clanky --provider hello-world -p "say hi"
```

## TUI keys

| Key | Action |
| --- | --- |
| `Enter` | submit (queued while a turn is streaming) |
| `Esc` | stop the running turn: the streamed answer so far is kept, a running tool is killed (and reports what it printed), a retry backoff is cut short, and the queued prompts are dropped — each with a `cancelled queued prompt:` note. Does nothing while idle |
| `↑`/`↓` | move within the lines of a multi-line buffer; from the top row `↑` recalls previously submitted prompts (the first `↑` saves the current input as a draft; `↓` past the newest entry restores it) and from the bottom row `↓` steps forward through history |
| `Tab` | complete the file path at the caret: longest common prefix first, further `Tab` presses cycle candidates |
| `ctrl+a` / `ctrl+e` | move to the start / end of the current input line (`ctrl+e` at the end of the buffer opens `$EDITOR`) |
| `ctrl+j` | insert a newline in the input |
| `ctrl+e` | edit the prompt buffer in `$EDITOR` (the TUI suspends; an emptied buffer clears the input) |
| `ctrl+u` | clear the input from the cursor to the beginning of the line |
| `ctrl+c` / `ctrl+d` | quit |
| `ctrl+l` | clear the visible screen |
| `ctrl+t` | toggle showing streamed thinking (display only; the session file always records it) |
| mouse wheel, scrollbar | scroll (native terminal scrolling) |
| text selection | copy/paste (native terminal selection) |
| `/` (empty input) | command palette |
| `/system` | show the assembled system prompt (context files and skills, as sent to the model) |
| `/md [flags] [file]` | export the session as a Markdown file (asks for a filename in a modal when none is given) |
| *(at startup)* | the effective settings are shown once as a transcript note (`settings: …`) — the same merged values `/model` &c. edit and the session file records |

### Rendering notes

The transcript prints straight to the terminal's normal buffer (no
alternate screen, no mouse capture), so native scrolling, selection, and
post-quit history all work. Two details of that model are visible:

- The rightmost column of the terminal is never painted. Writing the
  last column puts the terminal into a pending-wrap state whose
  follow-up behaviors differ across terminals (and GNU `screen` defers
  displaying a character written there until the screen scrolls), so the
  renderer reserves it and the last column stays blank.
- Markdown tables render as boxes with box-drawing borders
  (`┌─┬┐`/`│`/`├─┼┤`/`└┴┘`) instead of plain pipe rows, with inter-row rules
  always drawn. Column widths are fitted to the transcript width (each
  column keeps at least its longest word; extra space is distributed
  proportionally), and cells word-wrap inside their column, so a wide
  table in a narrow terminal stays readable instead of tangling with
  the generic word-wrapper. A table is fitted to the width when it is
  printed; resizing does not rewrite scrollback.
- Resizing, returning from `$EDITOR`, and clearing redraw the bottom
  region in place; nothing is pushed into scrollback by a redraw.
- A `project` label (the `project` setting or `--project`) prints at the
  left of the
  input prompt: `project = "clanky"` renders the label before the
  prompt symbol (idle: `clanky` + two spaces + symbol; streaming: the
  dot is lit between them); unset, the prompt is unchanged.
  Display-only (print mode ignores it).
- Multi-line input (`ctrl+j`, paste, `$EDITOR`) renders as one row per
  line, indented under the prompt symbol, so every line starts at the
  same column; each row scrolls horizontally to keep the caret visible,
  and when the input outgrows the screen the rows around the caret are
  the ones shown. Bracketed paste is on: a paste is inserted whole at
  the caret (its newlines become input lines) and never submits — only
  a pressed `Enter` submits.
- A prompt submitted while a turn is streaming is queued: it shows as a
  `○ queued:` placeholder and is sent when that turn ends. Stopping the turn
  with `Esc` drops the queue instead — the placeholder lines stay printed
  (terminal history cannot be rewritten), and each dropped prompt gets one
  `cancelled queued prompt: …` note naming it.
- The status line de-contents gracefully as the terminal narrows:
  elements are dropped one at a time — provider, thinking budget,
  model, cost, session name, the word "queued" (leaving just the dot) —
  and finally the context percentage, so only the widest terminals show
  everything. When cost/context data is unavailable the hints
  (`/ commands · ctrl+c quit`) take their place on the right and are
  the last element to go.
- Pickers (`/model`, `/provider`, `/thinking`, `/resume`, `/` for the
  palette) list one row per option: a bold label and a dim detail line.
  The `/model` row leads with the model's display name (or its id when
  the provider names none) and puts the attributes — context window,
  thinking, prices — in the detail, so the id is not repeated beside a
  name that usually says the same thing. The id is still what the picker
  *filters* on, and what `/model <id>` and the `settings:` note take.

### `ctrl+t` — show/hide thinking

`ctrl+t` toggles whether streamed thinking is displayed. This is a
display-only switch: the session file records every thinking block, so
`/md --thinking` and `--all` still export the full text, and /resume
loads the full session including all thinking text.

On models that return no thinking text (Anthropic's `5-5` family under
`enabled`; see the [Anthropic notes](#anthropic)) there is nothing to show
or to toggle — the session file still records the round's block, signature
included, and it is still passed back. The toggle changes only what is
printed.

Because the transcript is printed straight to the terminal, it cannot be
rewritten to expand or collapse what is already on screen. The toggle
therefore affects text from that point on:

- While thinking is hidden, each new thinking block prints a single
  `Thinking...` line — interleaved with whatever comes around it (tool
  calls, results, assistant text) in the order things happen.
- The hidden text is deliberately discarded rather than stored, so
  turning the display back on cannot surface a block out of order.
- The toggle works mid-stream. Turning it off while thinking is
  streaming ends the block there and prints `Thinking...`; turning it on
  resumes printing from that delta — possibly mid-sentence, as a new
  block below what was already printed.

### `/thinking-passback` — how much reasoning is sent back

`/thinking-passback` with no argument reports the window in effect;
`/thinking-passback off|previous-turn|all` sets it, exactly like the
`thinking_passback` setting (it is the same knob, live). The window is
over *turns*, and only whole turns are ever dropped — a round's own
thinking run is never trimmed, because Anthropic rejects a modified run.
`off` is honored even on Anthropic, where it means thinking goes off
after the first tool round of a turn; that trade is the user's to make.
The cost of each window is measured in the
[cost report notes](#cost-reports-for-saved-sessions-session-costpy).

### `/timeout` — the default tool timeout

`/timeout` shows the current default tool timeout (as a transcript info
line), `/timeout N` sets it to `N` seconds, and `/timeout off` clears it
back to unbounded. The default applies to any tool call that passes no
`timeout_seconds` of its own (`bash`; the `edit` tool ignores it); a
per-call value always wins. Values past `Instant`'s range are rejected as
too large (same as the `timeout_seconds` setting or `--timeout-seconds`);
the TUI edit changes the live session (and is not
written back to any settings file).

### `/md` — export the session as Markdown

`/md` writes the current session to a Markdown file. The default export
contains the user prompts and the assistant's visible answers; two flags
add the rest, and combine freely:

| Flag | Adds |
| --- | --- |
| `--thinking` | the assistant's thinking blocks |
| `--tools` | tool calls (with their arguments) and their results |
| `--all` | both of the above |

A filename may be given on the command line; without one, a modal asks
for it (`Esc` cancels, `Enter` confirms). Relative paths resolve against
the working directory, parent directories are created as needed, and an
existing file is overwritten.

Authored text — user prompts and assistant answers — is exported
verbatim, so its Markdown (code blocks, headings, lists) renders exactly
as it did in the conversation. Thinking and tool output is raw
machine-produced text and is wrapped in fenced code blocks instead.

A `--thinking` export contains the model's reasoning verbatim, which is
model-authored text the model treats as authoritative context. Editing
such an export and resuming it makes the edit part of the conversation —
see the warning under `--resume` above. For example:

```text
/md session.md
/md --tools --thinking out/session.md
/md --all
```

The TUI only starts when stdin *and* stdout are terminals; piped input
falls back to plain one-shot mode.

## Print mode (`-p`)

When the TUI can't start (or `-p` is given), Clanky runs a single turn:
the agent's response goes to **stdout**, and activity — thinking, tool
calls, tool results, retry notices — to **stderr**, so
`clanky -p ... | grep` style pipes stay clean.

The trailing prompt is taken verbatim, even when it starts with a dash
(e.g. `clanky -p -q -- -dash leading prompt`); flags must still come
before it.

Every printed entry ends with exactly one blank line, so consecutive
entries read as units:

- The answer text streams to stdout as it arrives. When the block ends
  (a tool round starts, or the turn finishes) it is trimmed and closed
  with a blank line. Tool-round texts are each closed this way, so a
  multi-round turn prints one paragraph per round.
- Thinking blocks print the same way, on stderr, with each paragraph
  prefixed with `> ` so they read as quoted asides.
- Tool calls print as `● name {arguments…}` (arguments preview-capped).
- Tool results render like the TUI transcript, without the color: a
  `└─ name: …` header, continuation lines aligned under the first
  output character, newlines kept, and the preview capped at a few lines
  with a `… (+N more lines)` note.
- Retry notices print as `INFO: ↻ message — retrying in Ns
  (attempt/max)` — in `-q` mode too (they are diagnostics, not activity),
  and every attempt is recorded in the session file as a `retry` record
  (`attempt`, `maxRetries`, `delayMs`, `message`), so a session that ends
  in `error` shows how many retries were spent before the failure.
- A startup dump prints as `INFO: settings: …` — provider, model, and
  the merged settings (unset fields elided) — so a `-p` run's effective
  configuration is visible in a log with the session file's settings
  record next to it.

`-q` / `--quiet` (print mode only; rejected in TUI mode) prints just the
agent's response on stdout — no thinking, tool calls, or tool results.
Errors and retry notices still go to stderr, so a quiet run is never
silent about why it failed or slowed:

```sh
clanky -p -q "summarize this repo" > summary.txt
```

`-q` without `-p` is a usage error when the TUI would launch
(`--quiet is only available in print mode`); the redirected-stdin/stdout
fallback still counts as print mode, so `clanky -q < prompt` is fine.

If the **response** channel goes away mid-turn — `clanky -p … | head -1`
closes stdout after the first line — the turn is abandoned instead of
streaming into the void: the provider plugin is killed, so the in-flight
request fails and no further round is attempted (a tool call already
running in the current round finishes, but its result has nowhere to
print). The session file still gets its partial flush, and clanky exits
non-zero with `output stream is no longer writable …`. A lost **activity**
stream (stderr, `2>&-`) is not fatal: the answer is still arriving on
stdout, so the run continues and just stops writing activity.

Like the TUI, a print-mode run records a session file under
`.clanky/sessions/` — the same records a TUI run would leave, including
the partial flush when the turn is cut short by an error or ctrl+c, so
`clanky -p "count files in /tmp"` leaves a resumable session and
subagent jobs stay inspectable afterwards. Pass `--no-session` (or set
`session = false` in settings.toml) to run without recording anything.

`--resume NAME` works in print mode too: the named session is loaded, the
turn continues it with the full prior conversation as context, and its
records append to the same file. A one-line `INFO: resuming …` note goes to
stderr, keeping stdout a clean stream of the answer. There is no picker in
a pipe, so print mode requires a NAME (the TUI's bare `--resume` opens the
picker). `--name NAME` names the new session file in print mode too;
`--name` with `--resume` is rejected in both modes with the same usage
error.

## Parallel subagents (`clanky-subagents`)

The `clanky-subagents` binary (built from the same workspace; install it on
`$PATH` alongside `clanky`, e.g. `cargo install --path crates/clanky-subagents`)
runs multiple Clanky subagents **in parallel** and returns their outputs as one
JSON object. It is designed to be invoked through the `bash` tool, but works
from any shell.

It takes a JSON run description as its single argument, or on stdin (`-`
or piped):

```sh
clanky-subagents '{"jobs":[{"id":"a","instruction":"Find all uses of X"}]}'
clanky-subagents - < jobs.json
```

Input:

```json
{
  "defaults": { "model": "meta-llama/Meta-Llama-3.1-70B-Instruct", "thinking": "off" },
  "jobs": [
    { "id": "a", "instruction": "Find all uses of X and summarize." },
    { "id": "b", "instruction": "Run the test suite and summarize failures.",
      "model": "Qwen/Qwen2.5-72B-Instruct" }
  ],
  "max_parallel": 4,
  "timeout_secs": 600
}
```

- `jobs` (required): each needs a unique caller-chosen `id` and an
  `instruction`; everything else clanky resolves from settings as usual.
- Optional per-job overrides, passed to the subagent's `clanky -pq` command
  line verbatim: `provider`, `model`, `thinking`, `sampling` (string in the
  `--sampling` CLI format), `max_tool_rounds`, `max_retries`, and
  `no_session` (boolean → `--no-session`). The provider validates them,
  never the runner.
- `defaults` (optional): any of the same fields, applied to jobs that don't
  set them (job-level wins per field).
- `max_parallel` (optional): defaults to all jobs at once.
- `timeout_secs` (optional): per-job timeout. A timed-out job is sent TERM
  and given a short grace to stop its own running tool (the bash tool's
  command group) before its whole process group is killed; its partial
  output is kept. No default.

Output: one JSON object on stdout, jobs in **input order**:

```json
{
  "jobs": [
    { "id": "a", "exit": 0, "stdout": "…the subagent's response…", "stderr": "" },
    { "id": "b", "exit": 1, "stdout": "…", "stderr": "…" }
  ]
}
```

`exit` is the job's own exit code. A job that was **killed by a signal** —
your `kill`, the OOM killer, a crashed provider plugin — has no exit code of
its own, so it reports `128 + N` (the shell convention: `137` for SIGKILL,
`143` for SIGTERM) and the signal is named in that job's `stderr`, e.g.
`killed by signal 15 (Term)`. A signal death therefore always reads as a
failure, never as a missing or zero `exit`.

Each stream is kept up to 1 MiB (the tail, with a truncation marker). The
runner itself exits 0 whenever it ran the batch — per-job failures are in
the JSON — and nonzero only for bad input (malformed JSON, empty `jobs`,
duplicate ids, unknown keys; the offending key is named). If `clanky` is
missing from `PATH`, each job reports `"error": "spawn: …"`.

Jobs run in the caller's working directory, so subagents pick up the same
project `.clanky/` and `~/.clanky` as any `clanky -pq` run; sessions are
never shared — but each job now records its own session file (as any
`-pq` run does), so pass `"no_session": true` per job (or in `defaults`)
when the batch should leave no files behind. Each job is a full Clanky
turn with its own tool loop — a run of N jobs costs roughly N times a
single-turn run in tokens, so use it where parallelism earns that.

Design details: `design-docs/parallel-subagents-plan.md`.
