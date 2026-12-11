---
name: agent-delegation
description: >-
  Delegate user-authorized work across Claude Code, Google Antigravity CLI
  (`agy`), and VS Code Agent Host Protocol (`ahp`) using the `agent-delegation`
  CLI and configured named targets. Supports bounded assignments, exact-session
  follow-ups, live steering where supported, ambiguity-safe recovery, and
  independent completion review.
---

# Agent Delegation

Use `agent-delegation` when the user authorizes delegating a bounded piece of
work across a **host, account, or model boundary** that the current session's
native subagents cannot cross (for example, delegating to Claude via a
first-party Claude.ai subscription, to Gemini via personal Google `agy`, or to
an existing VS Code Agent Host chat). For same-host parallel work, prefer the
current host's native subagents.

Delegation never expands the authorized task, files, tools, or external actions,
and never silently switches accounts, billing providers, or models.

## Separate three axes

Keep these choices independent:

1. **Host & account ownership** (`claude`, `google`, or `ahp`): which vendor
   CLI or editor host owns the conversation, tool permissions, and sign-in.
2. **Model ID**: opaque to routing (a Gemini model inside an AHP chat still
   routes through `ahp`, not `google`).
3. **Conversation identity**: fresh `--run-dir` with `--resume-from` for CLI
   targets (`claude`, `google`), or a saved VS Code session/chat URI for `ahp`.

## Discover targets and verify auth

Start by inspecting the machine's local named targets (`%APPDATA%\agent-delegation\targets.toml` on Windows; `~/.config/agent-delegation/targets.toml` on macOS/Linux):

```sh
agent-delegation targets
```

Verify first-party authentication for the chosen backend before the first run
in a new environment:

- **`claude`**: check `claude auth status` and expect `authMethod: "claude.ai"`
  and `apiProvider: "firstParty"`. The runner strips API-key env overrides from
  its child process and rejects silent API fallback.
- **`google`**: check `agy -p /usage` for personal Google sign-in and
  `agy models` for the exact slug.
- **`ahp`**: run `agent-delegation --target <name> check` (read-only). Never
  log, paste, or persist raw `code agent endpoints` output or connection tokens.

Do not extract or forward credentials. If auth is missing or the requested
model fails, report it and stop rather than silently substituting another model
or provider.

## Backend capabilities and limits

Capabilities differ genuinely across hosts; do not treat them as uniform:

| Backend | Target invocation | Model verification | Follow-up & steering | Notes |
| --- | --- | --- | --- | --- |
| `claude` | `--target <name> run \| status \| steer \| wait \| review \| reconcile` | Init + every assistant turn | Exact-session `--resume-from`; verified tool-boundary `steer` (`next` priority) | Safe mode + strict empty MCP; default `Read,Write`; pass `--background-tasks disabled` if background servers might block exit. |
| `google` | `--target <name> run \| status \| review \| reconcile` | Init (`host-selected`) only | Exact-UUID sequential `--resume-from`; **no live steering** | Experimental; requests sandbox + review permission mode; keep the initial `--run-dir` intact for follow-ups. |
| `ahp` | `--target <name> check \| submit \| inspect \| watch` (or direct `ahp chats \| models \| status \| send \| steer`) | Verified against session provider catalog on `submit` | `watch` reconnects without resending; low-level `send` / `steer` | Local named pipe (Windows) or Unix socket (macOS/Linux); keep `submit` / `watch` running while `waiting` so configured skills remain served. |

See [docs/claude.md](../../docs/claude.md), [docs/google.md](../../docs/google.md),
and [docs/ahp-assignments.md](../../docs/ahp-assignments.md) for full flag and
configuration details.

## Frame and dispatch the assignment

Write the assignment to a UTF-8 file. State:

- the intended outcome and concrete acceptance criteria (what behavior or
  evidence establishes success),
- exact source files, specimens, and existing work to preserve,
- allowed operations, tool bounds, and declared output files (`--expect`),
- any required project instructions or skill paths (CLI runners disable project
  skills/hooks by default).

### CLI targets (`claude` and `google`)

Use a fresh, empty absolute `--run-dir` for every invocation (relative
`--expect` paths resolve against `--cwd`):

```sh
agent-delegation --target fable run \
  --cwd /abs/path/to/workspace \
  --task /abs/path/to/assignment.txt \
  --run-dir /abs/path/to/run-01 \
  --expect review.md
```

Resume a terminal run into a **new** run directory (inherits exact session,
workspace, model, and tool configuration; to change models, start a fresh run
with an explicit handoff):

```sh
agent-delegation --target fable run \
  --resume-from /abs/path/to/run-01 \
  --task /abs/path/to/followup.txt \
  --run-dir /abs/path/to/run-02
```

Redirect an active `claude` run at a tool boundary with an explicit UUID (reuse
the same UUID + identical content if you need to re-check a receipt; never reuse
a UUID with changed content):

```sh
agent-delegation --target fable steer \
  --run-dir /abs/path/to/run-01 \
  --task /abs/path/to/redirect.txt \
  --id <new-uuid> \
  --replace-expect redirected.md
```

### AHP targets (`ahp`)

```sh
agent-delegation --target work-neon check
agent-delegation --target work-neon submit /abs/path/to/assignment.txt
```

## Wait honestly and recover without duplicating work

- **Do not poll-loop** with `sleep` + `status`. Stay attached to `run` /
  `submit`, or use a single bounded `wait` / `watch`. A `wait` timeout (exit
  code `3`) leaves the owner running; it does not mean the task failed.
- **Do not claim background monitoring** unless an actual host-supported wakeup
  or scheduled check is active. A receipt file or child process cannot wake an
  idle chat by itself.
- **Never blindly resend after a timeout or disconnect.** Delivery may have
  succeeded before the disconnect. Inspect `status` (CLI) or `inspect` / `watch`
  (AHP) and the workspace artifacts first.
- **Dead-owner recovery (CLI):** After verifying the owner and child process
  have actually exited, settle the stale lock explicitly with `reconcile`:

  ```sh
  agent-delegation --target fable reconcile \
    --run-dir /abs/path/to/run-01 \
    --note "Confirmed owner exited and checked workspace state."
  ```

## Carry completion through independent review

Keep epistemic states strictly separate:

- `queued`, `sent`, `replayed`, `answered`, `transportConnected`, and a
  nonempty `--expect` file do **not** establish that the model followed
  instructions, that an existing file actually changed, or that the result is
  correct.
- Read `completion.json`, `final.txt`, `stderr.txt` (or the terminal turn in
  the AHP transcript), and the actual files, diffs, or tests produced.
- Record your independent assessment for CLI runs:

  ```sh
  agent-delegation --target fable review \
    --run-dir /abs/path/to/run-01 \
    --note "Inspected review.md against source; verified findings and noted open items."
  ```

Reviewing a failed run records assessment of the failure; it does not convert a
failed run into success. Keep run directories, receipts, and transcripts in a
location private to your account.
