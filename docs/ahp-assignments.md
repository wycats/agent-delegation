# Full assignments on an existing AHP chat

Use these commands when an assignment needs a particular editor chat, model and reasoning level, or when the editor needs the client to serve skill files during the turn. The Rust executable owns the AHP 1.1 connection through completion. The only child process it runs is the configured VS Code CLI for local host discovery.

```sh
agent-delegation ahp check  "$config" "$receipt"
agent-delegation ahp submit "$config" "$receipt" "$prompt_file"
```

`check` uses a fresh observer identity and prints a summary without chat text. `submit` opens the existing session and chat recorded in the receipt, verifies the model and reasoning level against that session provider's catalog, and confirms that the configured plugin skills have loaded before starting the turn. The UTF-8 prompt file is passed through with its whitespace intact. Keep the process running if it reports `waiting`. It continues serving read-only plugin resources and observing the recorded turn.

## Reconnect after an editor restart

If `check` reports that the saved editor instance differs from the session host,
verify a replacement connection to the same saved chat:

```sh
agent-delegation ahp reconnect "$config" "$receipt"
agent-delegation ahp check     "$config" "$receipt"
# Or, for the saved named pair:
agent-delegation --target work-neon reconnect
agent-delegation --target work-neon check
```

`reconnect` uses the configured editor executable and profile to find the unique
host of the saved session. It ignores a shell's `VSCODE_IPC_HOOK_CLI`. A fresh
observer verifies the workspace, provider, saved chat membership, model catalog,
configured reasoning and context availability, and any reported turn model.
It does not adopt the assignment owner, activate plugins, select a model, create
a session, or send a prompt. An existing receipt owner lock blocks reconnect;
the command never removes another owner's lock.

On success it atomically writes one private `<receipt>.connection.json` sidecar.
The original configuration, receipt, progress/status files, transcripts and
archived results remain byte-for-byte unchanged on success and failure. The
summary reports the originally saved, previous effective, and newly verified
instance IDs, plus preservation information; it contains no chat text.

The sidecar contains `version: 1`, a `targetSha256` digest of the original saved
target JSON, the saved `session` and `chat`, the verified `instanceId` and
`provider`, and `verifiedAt`. It contains no endpoint credentials. Subsequent
`check`, `inspect`, `watch`, and `submit` validate that scope and use this instance
binding while retaining the original target. They still perform their ordinary
session validation and authorized assignment writes. If the editor restarts
again, they fail until an explicit reconnect verifies the replacement. A prior
valid sidecar remains untouched when verification fails. Malformed or mismatched
sidecars fail closed, including during explicit reconnect.

This command repairs a connection binding. `watch` remains the operation for
resuming observation of an existing turn with its saved owner and skills.
`result` stays fully offline and does not read the connection sidecar.

## Run by target name

Give the saved pair a name in the local target registry. The paths can be absolute or relative to the directory containing `targets.toml`.

```toml
[targets.work-neon]
backend = "ahp"
assignment = { config = "work/neon-config.json", receipt = "work/neon-receipt.json" }
```

```sh
agent-delegation --target work-neon check
agent-delegation --target work-neon submit "$prompt_file"
```

After an interrupted assignment, `--target work-neon inspect` and `--target work-neon watch` use the turn ID in the same receipt. Direct and named invocations share its lock and transcript. The prompt path is resolved from the caller's working directory.

## Local configuration

An existing operator's config and receipt can be used in place. For a new configuration, identify the exact CLI, profile, editor instance, workspace, provider and model using local VS Code discovery. To require a reasoning level, set `model.thinkingLevel` to a value advertised for the model. The client checks it before starting the turn. Omit the setting in both files to use the editor's default, including for models without a reasoning control.

```json
{
  "cli": "/absolute/path/to/code",
  "profile": "/absolute/path/to/editor-user-data",
  "instanceId": "EDITOR_INSTANCE_ID",
  "workspace": "/absolute/path/to/workspace",
  "provider": "SESSION_PROVIDER_ID",
  "model": {"id": "EXACT_MODEL_ID", "thinkingLevel": "high"},
  "pluginRoot": "/absolute/path/to/plugin",
  "pluginRevision": "installed-revision",
  "requiredSkills": ["review"]
}
```

The receipt is a private JSON object. Its `target` contains the same `cli`, `profile`, `instanceId`, `workspace`, `provider`, `model` and `pluginRoot` values. At the top level, set `session` and `chat` to the selected resource URIs and `clientId` to the operator's ID. A new owner gets a fresh UUID. Existing owners reuse their receipt, including the client and server sequences and any recorded attempt. Use one receipt path for the owner. Keep this file and its adjacent output files in a private directory.

For assignments that use the editor's own guidance, omit `pluginRoot`, `pluginRevision`, and `requiredSkills`. A configured `pluginName` overrides the name in the plugin manifest. To require a specific context window, put `maxContextWindow` in both the config and the receipt target.

## Completion and recovery

Stdout contains one JSON record per line. When `submit` or `watch` confirms a terminal turn, its record includes `outcome` (`complete`, `cancelled`, or `error`), `turnId`, `hasWrittenReply`, and `transcript`. A completed turn can contain only tool calls. `hasWrittenReply` tells you whether that exact turn contains any nonblank Markdown. To review the answer, open the returned private transcript and read the `turns` entry with the matching ID. A later follow-up has its own ID. While the process is running, `<receipt>.status.json` contains progress metadata.

The client records the turn ID, prompt hash, and client sequence in the receipt before dispatch. If the editor explicitly rejects that start, the client records `rejected` and prints the turn ID. This outcome has no transcript because the turn never started. A subsequent `watch` reports the saved rejection, and a new `submit` can start another assignment.

A disconnect before confirmation leaves delivery uncertain and blocks another submission. After the original process exits, inspect the saved state or reconnect to the recorded attempt.

```sh
agent-delegation ahp inspect "$config" "$receipt"
agent-delegation ahp watch   "$config" "$receipt"
```

`inspect` returns the editor's current snapshot in `<receipt>.inspect.json`. It can settle an unresolved receipt when the exact turn is present. The last confirmed `submit` or `watch` snapshot stays in `<receipt>.chat.json`, and an inspection preserves the recorded terminal outcome even if the editor's history changes. Each path holds the latest snapshot of its kind.

`watch` retrieves an already completed turn, recognizes a replayed rejection of the exact start dispatch, or resumes observation and skill serving for the recorded active turn. It never resends a prompt. An operational failure exits with code 2 and a diagnostic on stderr. If a process crashed and left a receipt lock, establish that the original operator has stopped before removing its lock.

### Distinct work after an unresolved attempt

If the old operator has stopped and the editor reports the saved chat idle, a
missing historical turn need not prevent distinct, deliberately requested work.
Keep the old receipt and create a separate one:

```sh
agent-delegation ahp new-receipt "$config" "$old_receipt" "$new_receipt"
agent-delegation ahp check "$config" "$new_receipt"
agent-delegation ahp submit "$config" "$new_receipt" "$new_assignment"
```

`new-receipt` takes the original operator lock and uses a fresh observer to
verify the same session/chat, workspace, provider, model and reasoning settings.
It refuses active or queued work and existing destinations. It does not send a
prompt, take over the chat, or change the predecessor's outcome. The original
receipt, connection sidecar, transcripts and results remain unchanged.

The new private receipt has a fresh client identity and no attempt. Its
`previousAssignment` records the predecessor's absolute receipt path, SHA-256
and original attempt. Its separate connection sidecar records the newly verified
editor. The target registry is unchanged; use the explicit new receipt for the
next assignment. This is not recovery or permission to repeat an uncertain
prompt. Recover the original result through its original receipt if exact
evidence becomes available later.

## Read a saved result offline

`agent-delegation ahp result "$receipt"` and `agent-delegation --target work-neon result` read private files on disk. The JSON output contains the recorded `turnId`, the `receiptOutcome`, the source file path in `transcript`, and the full saved `turn`. Its `id` and `state` are the values in that transcript. An editor can reconstruct a turn with a different ID or state after reloading. Keep the original receipt and its terminal transcript when the state at completion matters.

For an ordinary receipt, the command finds the unique terminal turn with that ID in `<receipt>.chat.json` and checks the chat and prompt digest. During a migration you can preserve an individual entry in `results/<sha256-of-receipt-turn-id>.json` beside the receipt. This archive takes precedence over the rolling transcript. Keep the `results` directory with archived receipts.

The archive has `session`, `chat`, `turnId`, and `promptSha256` from the receipt and a `turn` copied from the saved transcript. If the editor assigned a different ID to the stored turn, include `eventId` from the original session database's turn-to-event mapping. Match this ID to the transcript when creating the archive. Repeated prompts can belong to different assignments. The reader checks both identities and the prompt digest, including the case where the editor removed the final newline when it restored the message.
