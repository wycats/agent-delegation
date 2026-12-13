# Shared runtime, service recovery and saved evidence

A managed action outlives three things that used to be tied together: the
process that dispatched it, the process that serves its skills, and the editor
instance it was dispatched through. This document describes how the native
client keeps the action usable when the last two are replaced.

The rule underneath every operation here is that three lifetimes stay apart:

| What | Lifetime | Where it lives |
| --- | --- | --- |
| Accepted work | Durable. Never rewritten. | The journal: `<store>/<operation>/record.json` |
| Service ownership | Replaceable by explicit recovery | The action's lifetime lock and `owner-*.json` |
| The editor connection | Replaceable by explicit switch | The store's registration and the control directory |

An `ActionRef` addresses the first. Nothing in this document changes a
reference, a request, a route digest, the original client and turn identity, or
a retained result. Dispatch authority is created once by the original claim
and is never reconstructed, so no operation here can create a session or send
a prompt.

All coordinator operations take the control directory used by
[admission control](action-wire.md#coordinator-admission-control):

```text
agent-delegation ahp admission enroll     CONTROL request.json
agent-delegation ahp admission checkpoint CONTROL request.json
agent-delegation ahp admission switch     CONTROL request.json
agent-delegation ahp admission recover    CONTROL request.json
agent-delegation ahp admission status     CONTROL
```

Each prints one JSON value. Exit 2 means the request was refused and nothing
was committed. Paths are absolute. The four author tools reach none of these.

## What native cannot do

These limits are reported in results, not hidden:

- **Older processes are not fenced.** A binary that predates these gates
  ignores the registration and keeps using each route's captured editor
  instance. Enrollment, checkpoint and switch results carry
  `legacyProcessesRespectGate: false`.
- **Other writers are not frozen.** A pause stops registered callers from
  creating sessions and sending prompts. It does not stop a person typing in a
  chat. Checkpoints carry `remoteWritersFrozen: false`.
- **Cached activity is incomplete.** Checkpoints read exact session summaries
  through fresh initialize snapshots and block known active work in every
  recorded chat, including later work of settled actions. Missing cache or
  status stays unknown; remote queues stay `unreported`.
- **History is not transferred.** A switch verifies that a destination holds
  the checkpoint's histories. Moving history between hosts belongs to the host
  owner. Switch evidence records `historyTransfer: "not-performed-by-native"`.
- **Service without a recorded plugin baseline is not recovered.** An owner
  started by an older binary recorded no plugin content digest. Its action
  stays accepted and collectible, and recovery refuses to serve it.
- **Resource recovery does not establish turn liveness.** An accepted,
  unsettled journal and a cached active chat permit restoring the original
  resource service under its exclusive lease. Chat activity does not identify
  the running turn. Recovery uses only root/session initialize snapshots and
  passive accepted-turn reads, including during skill loading and reconnect;
  it never subscribes to or prepares a chat. Initial session subscriptions
  still affect residency and may allow later lifecycle events on disconnect.
- **A fixture is not a host.** The tests use a controlled peer that behaves as
  the saved-chat contract describes. They show native keeps its own promises.
  They do not show how a real editor routes plugin reads after recovery.

## Enrolling stores in a shared runtime

A registered store resolves its editor connection through one committed
binding: a CLI, a profile and an instance, with a generation number. The
binding lives in the control directory's `control.json`. Each member store
holds three declarations pointing at that control:

| File | Meaning |
| --- | --- |
| `.admission-required.json` | This store requires admission control |
| `.admission.json` | Where its control is |
| `.runtime-required.json` | Its connections resolve through the shared runtime |

Losing or damaging any one of them fails closed. An enrolled store never
reverts to an action's captured instance, and never selects a replacement.

### Populated stores: explicit enrollment

```json
{
  "version": 1,
  "scopeId": "reviews",
  "expectedRevision": null,
  "stores": ["/absolute/existing-store"],
  "runtime": {
    "cli": "/absolute/bin/code",
    "profile": "/absolute/profile",
    "instanceId": "the-instance-existing-work-is-on"
  },
  "retainedActions": []
}
```

`expectedRevision` is `null` to create the control, which then starts paused
at revision 0 exactly as `configure` does. To extend an existing control,
supply its current revision; the control must be paused. Membership only
grows. The response is the admission summary plus `stores`, `runtime`,
`enrolled`, the validated `inventory`, reported `blockers`,
`recordsUnchanged: true` and `legacyProcessesRespectGate: false`.

Enrollment validates every journal and owner lifetime in every member store
and writes only the declarations above and files in the control directory.
Journal bytes are compared before and after. It refuses when:

- unfinished work was captured against a different editor than `runtime`.
  A reviewed historical exception is named exactly in `retainedActions`, in the
  same form [cohort migration](cohort-migration.md) uses: store, operation,
  key, `recordSha256` and a reason;
- an original owner is still preparing a dispatch;
- a store is a link, overlaps another store or the control, or already
  belongs to another scope;
- the revision is stale, the scope is open, or `runtime` differs from the
  committed binding.

Declarations are written before the control state that names their store. An
interrupted enrollment therefore leaves a marked store refusing admission and
connections until the same request completes. Repeating a request whose reply
was lost returns the committed result.

### New stores: joining on first use

A caller configured with the control joins on its first start. The bridge
passes `sharedControl` in the `prepare` request:

```json
{"original": {}, "keys": ["review"], "sharedControl": "/absolute/control"}
```

A new, empty store is added to the scope under the control's gate, before the
operation is recorded. A populated store is refused and needs explicit
enrollment. Nothing joins on import, inspection, reconciliation or collection.

Joining is allowed during a pause. The store becomes a member, so its first
start is refused as `not-dispatched` like any member's. Joining advances the
revision, which makes an earlier checkpoint stale instead of leaving the new
store outside it.

### Routes

On an enrolled store the committed binding is the only transport. A route file
may declare it instead of naming an editor:

```json
{"runtime": "shared", "workspace": "/absolute/workspace", "provider": "copilotcli",
 "model": {"id": "provider/model", "thinkingLevel": "high"}}
```

A route file that still names `cli`, `profile` and `instanceId` keeps working:
those fields are replaced by the committed binding when the action is claimed,
so a stale per-chat instance is never used. The journal records the binding the
action was captured through. Workspace, provider, model, reasoning, session
policy and plugin fields are untouched and are checked as before.

Outside a shared runtime, `"runtime": "shared"` is a durable `invalid-route`
rejection. A damaged registration is unavailable storage: the start fails
without occupying its action address.

## Checkpoint and switch

A switch moves every enrolled store to another endpoint in one atomic
replacement of `control.json`. No reader sees some stores on the old endpoint
and some on the new. It requires a checkpoint of the current source.

```json
{"version": 1, "expectedRevision": 4, "retainedActions": []}
```

`checkpoint` requires a paused scope with complete registration. It covers
every chat the registered stores record, settled or not. It is written only
when the registered journals are drained and every chat can be compared:

- no live owner and no unreviewed unfinished action. An exact
  `retainedActions` entry keeps a reviewed uncertainty as it is;
- the committed runtime produced its complete comparison for every chat.
  A chat without one is a `chat-comparison-unavailable` blocker.
- no recorded chat is known active in the cached session summaries. This
  includes later work in a chat whose managed action already finished.

"Drained" describes the registered journals plus the available cached activity.
Ordinary session and chat subscriptions can restore provider state, so a fresh
observer initializes with only root and the exact session channels. It retains
the returned `{resource, state, fromSeq}` snapshots. An absent snapshot or chat
status remains unknown, not idle, and this surface does not report remote queues:

```json
{"remoteActivity": {"observed": true, "basis": "initialize-session-cache", "chats": [{"activity": "unknown", "turnActive": null, "queue": "unreported"}], "queue": "unreported", "lifecycleEffectsPossible": true}}
```

Known activity produces a `recorded-chat-active` blocker; reviewed unresolved
journals cannot override it. The coordinator and host owner retain responsibility
for unavailable activity and queue uncertainty. Initial subscriptions affect
session residency even though they do not restore missing provider sessions.
Any resulting lifecycle changes remain part of the complete history comparison.

Each chat is read through the host's passive `vscode/readSavedChat`, and the
checkpoint stores the host's `recoveryIdentity` for it. Native does not hash
turns or normalize IDs. A host that does not advertise
`_meta['vscode.readSavedChat.recoveryIdentity'] === 1`, or cannot produce the
comparison for a chat, cannot be checkpointed. There is no exclusion for a chat
that can no longer be read.

A ready response is
`{"ready": true, "checkpoint": {"file", "sha256"}, "generation", "revision", "chats", "blockers": [], "remoteActivity"}`.
Otherwise `ready` is `false`, `checkpoint` is `null` and `blockers` says why.

The checkpoint record holds one entry per chat: its session, chat, the
actions that refer to it, the host's `recoveryIdentity` and saved identity,
and a turn count. It holds no chat content. The complete reads behind those
entries are kept beside it as `reads-<uuid>.json`, which the record names by
file and digest.

```json
{
  "version": 1,
  "expectedRevision": 4,
  "expectedGeneration": 1,
  "checkpoint": {"file": "checkpoint-….json", "sha256": "…"},
  "destination": {"cli": "/absolute/bin/code", "profile": "/absolute/profile", "instanceId": "next"},
  "purpose": "replace"
}
```

`switch` commits only when all of these hold:

- the revision and generation match (compare-and-swap);
- the checkpoint describes exactly this paused revision and generation. Any
  resume, enrollment, join or earlier switch makes it stale;
- the registered journals are unchanged since the checkpoint;
- the destination is the exact instance named, and its `recoveryIdentity` for
  every checkpointed chat equals the checkpoint's.

When a check fails the response is `{"committed": false, "checks": [...]}` and
nothing is published. On success the summary reports the new generation and
`committed: true`. The scope stays paused; the coordinator resumes it.

Checkpoints, switches and enrollments are immutable, uniquely named files in
the control directory. Each names the record before it, so earlier evidence
stays reachable from `control.json`. The record that justified the committed
generation is part of the binding: if that file is missing or no longer has
its recorded digest, every enrolled store's binding is unavailable.

**Rollback is the same switch.** Returning to an earlier endpoint needs a fresh
checkpoint of the current source and a destination that equals it. An old
instance being reachable is not evidence that it holds the latest history.
`purpose` is recorded and changes nothing.

Explicitly enrolled [saved receipt pairs](shared-saved-pairs.md) share this
population, checkpoint and switch while retaining their original configs,
receipt identities and results. Unenrolled pairs keep their existing
`ahp migration` and `ahp reconnect` operations; shared members use this
coordinator to replace their runtime.

## Service recovery

When a managed owner dies, its action stays accepted and
`owner.state` becomes `needs-recovery`. Inspecting, reconciling and collecting
never repair that. Only the coordinator does:

```json
{"version": 1, "actions": [{"store": "/absolute/store", "action": {}}]}
```

Omit `actions` to consider every action in the registered stores. For each
action needing a service, `recover` starts one detached worker with the same
mechanics as `launch` and reports:

| `decision` | Meaning |
| --- | --- |
| `restored` | A new service generation is connected and serving |
| `starting` | A replacement holds the lifetime lock and is checking the host; it is not yet serving |
| `running` | An owner or service is already alive. It was left alone |
| `not-needed` | A result is retained, or the action was refused or closed |
| `not-managed` | The action never had a managed owner |
| `uncertain` | No exact evidence of acceptance. Unserved; never resent |
| `refused` | See `reason` |
| `needs-recovery` | The worker did not finish in time |

A worker takes the action's lifetime lock before doing anything else. If
another owner or service holds it, the worker exits and nothing is replaced.
Repeated and concurrent requests therefore yield at most one service. Under
the journal guard it publishes its own PID with `recovery.outcome: "checking"`
and clears the prior process's connection, skill and turn-observation flags.
Status reads take the same guard, so they cannot attribute a replacement's
held lifetime lock to the old PID. The previous `service` generation, sequence
and readiness timestamps, plus resource-read counters and timestamps, remain
historical while checking; they do not establish the new worker's readiness.
No new generation is reserved yet. The worker releases the journal guard before
host reads or retry waits. With the lifetime lock held, it resolves the store's binding and, with a
fresh read-only identity, establishes that:

- the exact session and chat are the conversation the action captured;
- the original action remains accepted and unsettled, and its exact chat's
  cached status reports activity. This does not establish which turn is active;
- the session reports the approval policy the route requested;
- every entry in the session's `activeClients` is the original client. A
  disconnected client stays listed through the host's grace period, so the
  original client's own entry is expected. A session that does not report the
  array has not shown it is free;
- no other client publishes the plugin, and the original client's entry, if
  present, names the captured URI and nonce;
- the plugin's manifest and required skill files have the digest the original
  owner recorded.

A passive accepted-turn lookup first retains any exact host-recorded terminal
result. A missing cache or unreported ownership refuses resource recovery without
restoring a provider session. Replay EOF and chat status never manufacture a
terminal result, even when later work runs in the same chat.

Then it saves a new service generation and action sequence, and only after
that connects as the original client. The host sends new resource reads to
that client's newest connection, so reconnecting is what moves service to the
replacement. The plugin URI and nonce never change. The plugin is republished
with `session/activeClientSet` only when the session no longer holds it, as
after the host's disconnect grace has expired.

The recovered service keeps answering reverse resource reads while polling the
passive accepted-turn lookup every three seconds. It retains only the original
accepted ID's host checkpoint and skips rewriting an unchanged successful saved
read. Its connection and skill readiness do not claim exact-turn progress. On
reconnect it rechecks the original resource-service predicate; it never restores
an absent chat to make that check pass.

The host permits two connections under one client ID. The lifetime lock is
what keeps them from overlapping, which is why it is taken first and held for
the life of the service.

Loaded skills show that the session holds the plugin. They do not show that a
read reaches the replacement: a host may answer an unchanged URI and nonce
from its plugin cache without reading anything. `owner.resourceReads` counts
reads this action's processes actually answered.

`refused` reasons: `turn-unobserved`, `terminal-unconfirmed`,
`unrelated-active-client`, `ownership-unverified`, `skill-binding-changed`,
`approval-policy-changed`, `plugin-content-changed`,
`plugin-content-unrecorded`, `skills-unavailable`, `binding-unavailable`,
`host-unavailable`, `session-mismatch`.

Owners started by a binary older than this one recorded no plugin content.
Recovery always refuses them with `plugin-content-unrecorded`. Nothing is
compared with today's files in place of the missing record. The accepted
action and its reference are unchanged, and its result stays collectible.

Recovery never serves work that was not accepted. A send intent without exact
evidence stays `uncertain`. A claim that never reached its send intent stays
uncertain too: only its original owner could say it was not sent. Neither can
be resent.

`action status` reports the service apart from the submission:

```json
{"owner": {"state": "running", "skills": "serving", "bindingGeneration": 2,
  "service": {"generation": 1, "startedAt": "…", "readyAt": "…", "pluginBaseline": "original"},
  "recovery": {"at": "…", "outcome": "restored"}}}
```

These keys appear only when there is something to report. A recovered
service that fails leaves the action accepted and `needs-recovery` again.
Collecting a result later reports `stopped`; it does not claim the service was
repaired.

## What a saved chat can establish

The journal records the turn ID this client sent. A host replaying a saved
chat can return that turn under another public ID, and can present an
interrupted turn as cancelled, failed or complete. So a replayed turn is
neither identity nor a result. The host states both separately through the
accepted-turn lookup on `vscode/readSavedChat`, advertised as
`_meta['vscode.readSavedChat.acceptedTurn'] === 1`.

| Host answer | What native does |
| --- | --- |
| `unresolved`, `ambiguous`, or no capability | Nothing. The action is unchanged |
| `match`, `terminalEvidence: unconfirmed` | Settles acceptance. No result |
| `match`, `recorded-accepted-terminal` | Settles acceptance and retains the recorded turn as the result |

A match is validated for exactly one action: the nominated session, chat,
provider and workspace; the queried accepted ID; exactly one returned turn;
closed provenance. `direct` requires the returned turn to carry the accepted ID
itself. `root-event` requires `eventId` to be the returned turn's ID; that ID
may or may not equal the accepted one, and equality does not turn the relation
into `direct`. `child-event` is never accepted for a managed action, which is
recorded on its own session's root chat. Text, order, timing
and metadata are never identity. Malformed or off-scope data is an error and
changes nothing.

The recorded terminal turn is the original accepted turn as the host captured
it. It carries the accepted ID and passes the same exact-turn checks as a
directly observed result, so it fills the journal's single terminal slot. A
result retained earlier stays. The replay turn and the host's answer are kept
verbatim in `<operation>/evidence-<key-hash>.json`, tied to the action's
session, chat, request and route digests, and the binding it was read through.

### When a terminal state is trusted

On a host that records terminal evidence, a terminal state is retained from an
ordinary chat snapshot only by a process that dispatched the turn or watched it
running on that same editor instance. Any other observer, including
reconciliation and a recovery worker's first look, treats a terminal-looking
turn as identity and asks the host for its recorded evidence. A host without
the lookup keeps the original behavior.

### What authors see

`action result` is unchanged for a directly retained result. When the result is
the host's recorded turn it adds `evidence`:

```json
{"status": "terminal", "turnId": "accepted", "turn": {"id": "accepted", "state": "complete"},
 "evidence": {"source": "recorded-accepted-terminal", "digest": "…", "replayTurnId": "replay-7",
  "provenance": {"kind": "root-event", "eventId": "replay-7"},
  "terminalEvidence": "recorded-accepted-terminal", "replayState": "cancelled"}}
```

`turn.id` is always the accepted ID. `replayState` shows how the saved replay
reads, which can differ from the result.

When the turn is identified but unconfirmed, there is no result:

```json
{"status": "unknown", "reason": "…",
 "savedReplay": {"replayTurnId": "replay-7", "provenance": {"kind": "root-event", "eventId": "replay-7"},
  "terminalEvidence": "unconfirmed", "replayState": "cancelled", "turn": {"id": "replay-7"}}}
```

`savedReplay.turn` is the unmodified replay with any partial output. It is an
observation, not a finished review, and not a reason to send again.

`action reconcile` adds `observed` when it read through a shared binding or
asked the host about the accepted turn:

```json
{"status": "accepted", "observed": {"binding": {"shared": true, "generation": 2}, "acceptedTurn": "match"}}
```

`acceptedTurn` is `direct`, `match`, `recorded-terminal`, `unresolved`,
`ambiguous`, `unsupported`, `unavailable`, `invalid`, `unretained` or `null`.
`action status` reports the retained relation at `observation.acceptedTurn`.
