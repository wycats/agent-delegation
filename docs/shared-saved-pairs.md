# Saved conversations in one shared runtime

An ordinary saved receipt keeps its original target, session, chat, client,
attempt and results. Explicit membership lets its next operation reach the same
committed transport as managed Glade actions. A replacement may change the CLI,
profile and editor instance without changing those original identities.

The existing enrollment request accepts an additional population:

```json
{
  "version": 1,
  "scopeId": "isolated-rehearsal",
  "expectedRevision": null,
  "stores": ["/fixture/managed-store"],
  "runtime": {
    "cli": "/fixture/replacement-cli",
    "profile": "/fixture/replacement-profile",
    "instanceId": "exact-observed-instance"
  },
  "savedPairs": [{
    "config": "/fixture/original-config.json",
    "receipt": "/fixture/original-receipt.json",
    "configSha256": "<exact current config SHA-256>",
    "receiptSha256": "<exact current receipt SHA-256>",
    "provider": "fixture"
  }],
  "retainedSavedPairs": []
}
```

Run `ahp admission enroll CONTROL REQUEST` only as the coordinator. Existing
controls require their current paused revision. Membership grows; omitting a
previous member from a later enrollment does not remove it. The runtime is the
same one used by managed stores, not a second per-receipt connection registry.
Enrollment is local preparation and does not prove that a destination has the
history or that the old host is drained. An initial older-host bootstrap still
requires the independently verified complete capture and destination comparison.

Enrollment validates and locks every pair before publishing declarations. Each
receipt receives `.shared-runtime-required.json` and `.shared-runtime.json`
sidecars. They bind the exact original config and conversation scope to the
central control. A partial batch stays unavailable until the same coordinator
finishes it; it cannot fall back to the original editor. Existing legacy
`.migration.json` evidence is refused rather than replaced. Original receipts,
configs, connection sidecars, transcripts and saved results are not edited.

Ordinary `check`, `submit`, `watch` and `inspect` keep a shared invocation lease
and resolve the same transport and generation. The existing native assignment
code continues to serve skills from the original config. A coordinator cannot
publish a new generation underneath one of those operators. `reconnect` and
successor receipt creation are refused for shared members; any such change must
be explicitly coordinated. Offline `ahp result RECEIPT` remains independent of
connection and membership health.

For installed deployment entries, mark each enrolled saved pair
`"sharedRuntime": true`. The deployment then requires that pair to resolve
through its exact declared `control`, even if both local declarations disappear.
The deployment's saved identity continues to name the original CLI/profile;
the explicit shared membership supplies its current transport. Passthrough
mode and unenrolled legacy pairs retain their previous behavior.

The existing `checkpoint` and `switch` commands cover saved members too. A
checkpoint pins their current artifact population and asks the host for the
complete passive `recoveryIdentity` of every distinct chat. Later same-chat
work is included even when an original receipt is already complete. Missing or
unsupported comparison capability refuses the checkpoint. Current membership
must agree with both its declarations and its committed generation evidence;
removing a pair cannot silently produce a smaller rollback population.

An unresolved saved attempt needs an exact, reviewed acknowledgment in both
enrollment and each new checkpoint:

```json
{
  "retainedSavedPairs": [{
    "receipt": "/fixture/original-receipt.json",
    "receiptSha256": "<current receipt SHA-256>",
    "reason": "The specific accepted uncertainty being preserved"
  }]
}
```

This acknowledgment preserves uncertainty. It does not establish a terminal
result or remote idleness. Rollback is the ordinary shared switch using a fresh
checkpoint of the current generation and latest history. A changed receipt,
new result file, missing member, stale checkpoint or destination missing later
work blocks that switch. Native does not copy histories, restore old snapshots,
change accounts or send prompts to test a destination.
