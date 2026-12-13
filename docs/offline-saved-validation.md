# Validate a pinned saved-chat reply

The initial adoption of an older host can use a separately trusted reader over
an immutable capture. That reader's saved-chat DTO must still satisfy the same
scope, recovery-identity and accepted-turn rules as live reads. An operator can
validate the literal reply against the original action journal:

```text
agent-delegation action validate-saved /private/action-store /private/request.json
```

```json
{
  "version": 1,
  "action": { "version": 1, "operation": "<original operation>", "key": "review", "kind": "start" },
  "recordSha256": "<exact journal file digest>",
  "reply": { "path": "/private/literal-saved-chat.json", "sha256": "<exact reply file digest>" }
}
```

This command reads the request, journal and reply directly. It does not acquire
store locks, create sidecars, open an editor, retain new evidence or change a
terminal. It validates the journal's original identity and digests, then reuses
`nominated`, `recovery_identity` and `resolve`. The output binds the three exact
input hashes and reports only identities, accepted-turn status, terminal evidence
presence and any conflict with a locally retained terminal. No prompt or answer
text is printed.

`terminalComparison` distinguishes `exact`, `copilot-model-projection`,
`conflict`, and `not-compared` (when either terminal is absent). Copilot can
project `thinkingLevel` to `reasoningEffort` for a non-editor client while its
checkpoint retains the original spelling. The projection classification uses
the existing provider-specific model matcher on both snapshots and requires
every non-model field to compare exactly. It does not tolerate numeric drift or
normalize outcomes, response parts, tools, usage, or recovery identities.
`rawSnapshotsDiffer` reports whether the parsed, otherwise unmodified terminal
values differ, or null when they were not compared. It is not a byte comparison
or a comparison of the original JSON number spellings. The original native
result and host snapshot remain unchanged even when their model spellings are
equivalent.

Successful validation is not adoption approval. `unresolved`, `ambiguous` and
`terminalConflict: true` can all appear with exit zero. The external coordinator
must reject conflicts and explicitly preserve uncertainty. A recorded terminal
is never reconstructed from a replay state, partial text, EOF or missing mapping.
The command does not establish decoder trust, old-host capabilities, complete
population coverage, source capture integrity, drain or destination equality.

The existing scope check canonicalizes the logical workspace path. That path
must remain resolvable; a capture's physical location is not an implicit workspace
substitution. Actions without a recorded chat remain explicit population entries
with their original state and do not use this chat validator. Ordinary saved
receipt pairs remain a separate validation population.
