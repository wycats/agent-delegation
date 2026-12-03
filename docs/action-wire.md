# Native action recovery wire interface

`action wait` observes local evidence and returns actionable notifications with
durable acknowledgement cursors. See [waiting and coordination](waiting-and-coordination.md)
for the request/response contract and recovery behavior.

This slice starts independent assignments through AHP 1.1 against a selected
local editor route. `start` is synchronous and rejects client-served plugin
routes. `launch` opts into a detached native owner that serves required skills
and observes the exact turn after its caller exits. Live qualification is
recorded separately from the controlled acceptance tests.
Existing `ahp submit/watch/result` commands and saved-chat targets are unchanged.

Managed `launch` also accepts a journaled `continue` contribution, described
below. It uses the host's queued-message operation. It never starts a direct
turn over an existing conversation.

```
agent-delegation action <prepare|start|launch|status|recover|reconcile|result> <store-directory> <request.json>
```

Each command prints one JSON value. Exit 0 includes uncertain and rejected outcomes;
exit 2 means an invalid request, identity conflict, or unavailable/corrupt storage. The
host owns authorization to the private store. References are addresses within
that store, not bearer credentials. The CLI is not a multi-user service.

Prepare, start and recover identify the original Glade operation with this object:

```json
{"reference":{"runId":"run","stepId":"step"},"submissionId":"submission","callId":"call","recordedInput":{"fable":"Review Fable","neon":"Review Neon","note":null}}
```

The object is called `original` below. Only reference/submissionId/callId form
the lookup address. Recorded input and action requests are validated at that
address. Rust canonicalizes JSON objects by sorted keys. Supported numbers are
safe integers (-9007199254740991 through 9007199254740991); floating point values
are rejected, so JS/Rust serialization cannot silently change identity. Null and
absent fields differ. The bridge must not compute its own digest.

## Requests

Prepare, before either delegate starts:

```json
{"original":{},"keys":["fable","neon"]}
```

Replace `{}` with the complete original object. Response:
`{"operation":"<stable hash>","keys":["fable","neon"]}`.

Start or launch (same request; config is read and captured only when this key has
no action yet):

```json
{"original":{},"key":"fable","kind":"start","target":"work-fable","config":"/absolute/route.json","prompt":"Review Fable"}
```

The route config uses the existing AHP fields `cli`, `profile`, `instanceId`,
`workspace`, `provider`, `model` and optional `sessionPolicy`. In a store
enrolled in a [shared runtime](shared-recovery.md#routes) the three editor
fields may be replaced by `"runtime":"shared"`; either way the committed
binding is captured and used. A supplied
`sessionPolicy` must be an object; its optional `autoApprove` value must be
exactly `default`, `assisted`, or `autoApprove`. Invalid policies are rejected
before setup. For `start`,
`pluginRoot` must be absent/null and `requiredSkills` empty. For `launch`,
`pluginRoot` may name a local directory, with nonempty `pluginRevision` and an
optional list of `requiredSkills`. The owner sends customizations inline in
`createSession.activeClient` and verifies the plugin URI, ID, client ID, nonce,
loaded state and required child names before sending the prompt. Its nonce
combines the configured revision, the unique action client ID and the resource
format version `resource-base64-v1`; the owner
keeps that nonce across reconnects. Plugin content is not frozen by this slice.
When the route explicitly requests `sessionPolicy.autoApprove:"autoApprove"`,
the created session must report both `config.values.autoApprove:"autoApprove"`
and `config.values.effectiveApprovalMode:"autoApprove"` before dispatch. Missing
or restricted effective policy closes without sending, with
`verify-session`/`approval-policy-unavailable`. The client does not override an
editor restriction. Routes without that explicit request keep their existing
default behavior. This is a setup gate, not a claim that no host can request
input later; status continues to expose pending input for the exact turn.
The config path and its later contents are not used for an existing action.
Target is a stable caller label, not a second lookup into a target registry.
`config` may be `null` when the host has no route for that label. Unsupported
capabilities, absent/unreadable route files, and invalid route configurations
produce a durable rejection at this action's key, before any dispatch claim.
They do not prevent a sibling's accepted result from being returned.

`launch` hands the request to the same native executable over private stdin.
Only that detached child acquires a dispatch claim. The launcher returns the
saved single-key outcome once acceptance/refusal is known, the child exits, or
40 seconds elapse. An uncertain launch is recovered by its original reference;
repeating launch for a recorded action never sends again or replaces its owner.
The 40-second wait bounds the caller's handoff, not completion of owner setup.
The owner allows 45 seconds for a `createSession` reply so it can retain the
editor's managed-settings refusal after the editor's own 30-second deadline;
other RPC replies have a 30-second deadline. Discovery and subsequent setup
checks can also outlast the launcher's wait. An uncertain return leaves the
original owner running and does not authorize another send.
The child holds a separate OS lifetime lock, detaches its process group and
stdio, and continues serving and observing until an exact terminal result is
retained. No `action` command restarts an owner, cancels work or adopts a
session. A dead owner's service is restored only by the coordinator's
`ahp admission recover`, which takes that same lifetime lock as a service-only
lease and cannot dispatch. See [shared recovery](shared-recovery.md#service-recovery).

Recover (offline; returns every expected key):

```json
{"original":{}}
```

If a caller lost a start child's outcome, it can also require that the saved
action matches the exact attempted request:

```json
{"original":{},"expectedStart":{"key":"neon","request":{"kind":"start","target":"work-neon","prompt":"Review Neon"}}}
```

The original input, manifest membership, request validity, and any retained
action or rejection digest are checked under one journal lock before returning
outcomes. A conflicting request fails even if the native child died before it
could report that conflict. An unrecorded key remains `not-recorded` and carries
its action reference; recovery does not claim it. That reference is usable by
status, reconcile, and result even before a detached owner has recorded its
claim. These reads return `not-recorded`/unknown until the owner advances; they
never send, claim, or recreate its authority. Config paths are excluded because
existing actions retain their original route. The ordinary recovery form remains
valid.

Response:

```json
{"fable":{"status":"accepted","action":{"version":1,"operation":"<hash>","key":"fable","kind":"start"},"assignment":{"version":1,"operation":"<hash>","key":"fable","kind":"start"}},"neon":{"status":"uncertain","action":{"version":1,"operation":"<hash>","key":"neon","kind":"start"},"reason":"Acceptance has not been established."}}
```

Start and launch return the corresponding single-key outcome. A valid manifest with a key
never started returns `{"status":"not-recorded","action":<reference>}`. If the original owner closes
its claim after failed preflight, before either mutation, the outcome is
`{"status":"not-dispatched","action":<reference>,"reason":"The original owner closed before dispatch after preflight failed."}`.
This is a closed action, not authorization to reuse that address. A rejected
route returns, for example:

```json
{"status":"rejected","action":{"version":1,"operation":"<hash>","key":"neon","kind":"start"},"code":"unsupported-capability","reason":"start requires an independently owned skill service; plugin routes are unsupported in this controlled slice"}
```

Route rejection codes are `unsupported-capability` and `invalid-route`. Route rejection is
stored with the original logical request and its digest, without an owner,
session, or turn. Repeated start, recover, and reconcile return the saved
rejection even if the route is later changed or removed. A deliberate new action
needs a new address; changing the prompt, target label, kind, or original input
at an existing address remains a fatal conflict. Failed storage publication never
returns an uncommitted rejection.

A managed owner that cannot verify session setup or required skills closes as
`not-dispatched`. Session creation may already have happened, but no prompt was
sent. After the send intent, only an explicit host refusal matched to the
original client ID, client sequence and turn ID yields a durable
`rejected`/`host-rejected` outcome. That refusal keeps the captured route,
session, chat and turn in the journal. A socket failure or absent turn remains
uncertain. Once acceptance is committed it cannot be replaced by a later
contradictory refusal or replay.

These five statuses (`accepted`, `uncertain`, `not-recorded`, `not-dispatched`,
`rejected`) are exhaustive.
No command automatically retries a recorded action, including a prepared action
whose owner died. A claim whose owner may still advance remains uncertain even
before a mutation intent has been recorded.

Reconcile (read-only toward AHP; it may commit newly verified evidence locally):

```json
{"action":{"version":1,"operation":"<hash>","key":"neon","kind":"start"}}
```

It returns the single-key outcome. When it read through a shared binding, or
asked the host about the accepted turn in saved history, it also returns
`observed`. A legacy store on a host without that lookup returns exactly what
it did before. See [what a saved chat can establish](shared-recovery.md#what-a-saved-chat-can-establish).

Status takes the same reference and reads the local journal and owner health:

```json
{"submission":{"status":"accepted","action":{"version":1,"operation":"<hash>","key":"fable","kind":"start"},"assignment":{"version":1,"operation":"<hash>","key":"fable","kind":"start"}},"owner":{"state":"running","connected":true,"transportConnected":true,"skills":"serving","pid":123,"updatedAt":"2026-11-30T00:00:00Z","detail":null,"resourceReads":3,"lastResourceReadAt":"2026-11-30T00:00:00Z"},"provider":{"state":"unknown","reason":"no-provider-health-signal"},"observation":{"state":"active","source":"host-snapshot","observedAt":"2026-11-30T00:00:00Z","lastChangedAt":"2026-11-29T23:59:00Z","turnId":"exact-turn","terminalState":null,"pendingApprovals":0,"inputNeeded":false}}
```

Owner state is `running`, `stopped` after terminal/refusal, `needs-recovery` when
a managed nonterminal owner is gone, or `not-managed` for the old synchronous
path. Liveness comes from the lifetime lock, never a saved PID. A disconnected
but still running owner reports `transportConnected:false`, `skills:"unavailable"` when
skills were required, and an unknown observation. A dead owner's stale health
cannot claim it still serves skills. Accepted work remains accepted regardless
of owner health. `skills` is `not-required` for routes without a plugin.

The native `connected` field is a compatibility alias for `transportConnected`;
the Glade tool omits that alias. Both describe only the outer AHP transport.
Available skill service and a cached active snapshot do not establish inner
provider health. `provider` therefore reports `unknown` with
`reason:"no-provider-health-signal"`. Status makes no diagnostic request that
could start or reconfigure the shared provider.

`owner.updatedAt` is the local publication heartbeat. Exact-turn evidence has
its own source (`host-snapshot` or `retained-result`), `observedAt`, and
`lastChangedAt`. Repeated identical snapshots advance observation time without
advancing content-change time. Older health files have null evidence timestamps.
A separately retained terminal result receives null timestamps unless it matches
the owner's sampled exact-turn evidence; an active sample's time is not borrowed.

Observation state is `active`, `terminal`, or `unknown`. `pendingApprovals` is
the count of `toolConfirmation` entries for the exact chat and turn;
`inputNeeded` also includes chat input/authentication requests. These are null
when no current observation exists, rather than an invented zero. Resource
read diagnostics include no file bytes, endpoint tokens or chat excerpts.
If managed setup closes before sending, `owner.setupFailure` contains a local
typed diagnostic: `phase` (`admission`, `create-session`, `verify-session`, or `load-skills`),
`code`, and an optional numeric `rpcCode`. The submission reason and owner detail
use fixed local wording. Only the exact known editor managed-settings timeout
message maps to `managed-settings-timeout`; a local response timeout maps to
`client-timeout`. Unknown host refusals remain `host-refused`. Raw remote error
messages and data are never retained in this setup diagnostic. This diagnostic does not retry session
creation or make the closed action dispatchable again.
Status does not contact AHP. Reconcile is the explicit read-only refresh and
never serves, publishes, adopts or unloads the owner's plugin.

Result (offline; retained exact terminal result, or an unknown value):

```json
{"assignment":{"version":1,"operation":"<hash>","key":"fable","kind":"start"}}
```

Response when terminal:

```json
{"status":"terminal","assignment":{"version":1,"operation":"<hash>","key":"fable","kind":"start"},"session":"ahp-session:/...","chat":"ahp-chat:/...","turnId":"...","turn":{"id":"...","state":"complete","message":{"text":"Review Fable"},"responseParts":[{"kind":"markdown","content":"review"}]}}
```

Otherwise: `{"status":"unknown","reason":"No retained terminal result."}`.
A terminal result that is the host's recorded turn also carries `evidence`, and
an unknown result for a turn the host identified but did not confirm carries
`savedReplay`. Both are described in [shared recovery](shared-recovery.md#what-authors-see).
`turn.id` always equals `turnId`.
The server's exact turn is checked with the existing saved-result verifier;
result does not discover an editor or consult a mutable target/configuration.
An accepted active turn may have no retained terminal result yet. Call reconcile
to observe its captured route, then result again; neither command sends a prompt.

## Continuing a conversation

Prepare a new operation/key, then launch a new contribution with the predecessor
assignment's reference in the **same store**:

```json
{"original":{},"key":"revision","kind":"continue","target":"work-fable","predecessor":{"version":1,"operation":"<prior-operation>","key":"fable","kind":"start"},"prompt":"Revise the proposal for the user's changed requirement."}
```

The adapter's stable `requestKey` maps to `original` and `key`, exactly as for
an independent start. It is not an additional native field. Repeat the same
logical request to recover; use a new address to authorize new work. Changing
the predecessor, prompt, target, kind or original input at an occupied address
conflicts. `config` must be absent or null. Target must equal the predecessor's
captured label. The continuation inherits the exact route, model, reasoning,
plugin declaration and approval policy; it does not read today's route file.
The shared runtime may supply a newer editor connection, without changing those
semantic fields. Plugin manifest/required-skill bytes must still match the
predecessor owner's recorded fingerprint; missing baselines or changed bytes
refuse before enqueueing. This does not freeze resource files against later
external edits during execution.

Only managed `launch` supports continuation. Synchronous `start` records a
`continuation-unavailable` rejection. The new assignment reference has
`kind:"continue"`; status, wait, reconcile, result and a later predecessor all
accept it. `recover.expectedStart.request` includes the same `kind:"continue"`
and `predecessor`, alongside target and prompt. Even before a detached owner
claims it, recovery with that expected request and status with that reference
preserve the continuation kind.

The predecessor's exact terminal must already be retained. Its original result
and reference remain authoritative even when the editor later presents history
with different turn IDs. A continuation never changes the predecessor's result.
An OS conversation reservation spans the shared scope's registered stores and
saved-pair operators. Prior native owners and recovered services must have
released their lifetime locks, including owners that retained a terminal but
have not exited. Active, uncertain and quarantined actions, or unresolved saved
assignments in the session, block a new claim. An accepted or uncertain successor
consumes its predecessor: continue that successor instead of branching from the
old reference. A definitive closed/no-send or explicit refusal permits a new
request key against the predecessor; the old rejected request still replays its
original outcome.

The predecessor anchors the **local contribution chain**, not the latest remote
message. The host may unload an idle conversation and restore it with different
public turn IDs or missing historical model settings. User or peer contributions
may also have occurred between rounds. Neither is used to identify, replace, or
reconstruct the original retained result. This deliberately permits pre-existing
outside history, separately from the lack of compare-and-swap at dispatch. It
does not prove that the host preserved every prior context item.

Setup verifies the exact captured session/chat/provider/workspace, writable idle
chat state, empty queue, no pending input, effective requested approval policy,
and no foreign client or colliding plugin service. It refreshes session readiness
after chat subscription, which may restore the chat and prepare input. It waits
briefly for **only** the retired predecessor
client's normal disconnect cleanup; it never removes another client. Its own
new active client is registered additively. It rechecks before queueing and
continues serving required skills while the contribution waits and runs.

The host may retain the predecessor's merged plugin declaration after removing
that client from active ownership. Native tolerates only that exact declaration:
plugin type, both ID and URI, original client ID, and original client-specific
nonce must match. The held lifetime lease and plugin fingerprint checks still
apply. Cached old load status never establishes successor readiness: its own
new client and nonce must load the required skills before enqueueing. Foreign,
ownerless or changed declarations still refuse.

Current approval verification supports the still-default chat without its own
configuration schema. Nondefault chats and schema-bearing chats refuse with
`approval-policy-unreported`. Mismatched or insufficient approval evidence also
refuses; setup does not guess which policy the host will apply.

These checks do not constitute a host compare-and-swap. The AHP host's direct
`chat/turnStarted` path can replace active-turn state, so continuation deliberately
uses `chat/pendingMessageSet` with `kind:"queued"`. If an outside turn wins the
race after the last check, that turn may run before the new contribution. Native
does not overwrite it, steer it, cancel it, or claim the conversation stayed
unchanged. Shared admission still fences the queue write and prevents dispatch
while paused; it cannot retract a message already accepted by the host queue.

Offline capabilities declare `predecessorAuthority:"retained-local-chain"` and
`remoteHistory:"may-include-outside-contributions"`. Continuation setup failures
retain a safe typed diagnostic instead of remote error text. These distinctions
do not weaken the exact consumption/model check for the **new** contribution.

A new durable pending-message ID exists before enqueueing. A queue acknowledgement
is **not** acceptance of a turn:

```json
{"status":"uncertain","action":{"version":1,"operation":"<new-operation>","key":"revision","kind":"continue"},"delivery":{"state":"queued","pendingMessageId":"<pending-id>","turnId":null}}
```

`delivery.state` is `pending` before a verified acknowledgement, `queued` after
that acknowledgement, and `consumed` after the exact host-origin
`chat/turnStarted` event for the same chat and `queuedMessageId` is durably
retained. The event supplies the host-generated turn ID. Prompt/model validation
is an additional safeguard, never the source of correlation. Only that event
changes submission to `accepted`; `delivery.turnId` then names the actual turn.
The existing exact-terminal collection and saved-turn evidence rules apply.
Delivery describes retained observations, not proof that an acknowledged message
still occupies today's queue.

If interruption loses the consumption event and the host's bounded reconnect
replay no longer has it, the assignment remains uncertain. A missing queue item
or a same-prompt transcript turn cannot resolve it. No command re-enqueues it.
An owner lost while pending also cannot be recovered through the existing
accepted-turn-only service recovery; the unresolved record stays visible and
blocks further native continuation. This limitation is explicit rather than a
claim of durable queue-to-turn lookup that the host does not provide.

## Terminal response completion

`status:"terminal"` means the exact turn ended and is retained. It does not
establish that the requested work finished. Results additionally expose
`completion`; inspection exposes the same value at `observation.completion`,
and terminal wait notifications include it in `data.completion`:

```json
{"status":"interrupted","evidence":{"source":"legacy-bridge-diagnostic","code":"byok-stream-interrupted","partIndex":46}}
```

The raw `turn.state` and inspection's `terminalState` remain unchanged. In this
case they may still be `complete`: older BYOK bridges close an interrupted
stream that way to suppress automatic replay of partial work. The projection
recognizes only a retained `complete` turn whose final response part is markdown
ending exactly in the bridge's diagnostic:

```text
\n\n_Response interrupted: the model stopped before finishing. Try again._
```

This is explicitly text-derived evidence. It does not authenticate the author
of that suffix, identify the underlying provider failure, or authorize another
submission. Prompts, tool output, earlier parts, fuzzy matches, and quoted or
closed code examples are not searched. A deliberately identical terminal suffix
is inherently ambiguous without structured producer metadata. All original
text, numeric values, identities and journals remain unchanged.

Otherwise retained terminal states produce `status:"complete"`, `"error"`, or
`"cancelled"`, with `evidence:{"source":"host-state","state":<raw state>}`.
Error and cancellation take precedence over legacy text. Without a retained
terminal, result and inspection completion report `status:"unknown"` and
`evidence:{"source":"unavailable"}`. `complete` is a host response status,
never approval of the result or its claims. Check the requested artifact and
validation independently. Recovery and continuation eligibility are unchanged;
the diagnostic's “Try again” text is not an automatic retry instruction.

This projection does not migrate journals or wait cursors. A previously saved
wait delivery can predate this additive field; collect its retained result for
current completion evidence. A newly enriched terminal notification can be
delivered after an older notification was acknowledged.

## Local host settlement

Terminal results include nullable `localSettlement`; status includes the same
projection at `observation.localSettlement`. The raw exact terminal turn is
retained unchanged, including the original error, partial output, and unknown
fields. Acceptance remains `accepted`. A terminal host error does not establish
remote cancellation, and provider health remains `unknown`.

The projection is recognized only on an exact turn with `state:"error"`, inside
an error response part whose `resumable` is absent or explicitly false. The
host's `createErrorResponsePart(error, false)` omits that field by design:

```json
{"kind":"error","error":{"errorType":"original-type","message":"original failure","_meta":{"vscode.copilot.localSettlement":{"version":1,"reason":"configuration-failure","abortAcknowledgement":"timed-out","remoteOutcome":"unconfirmed","sessionReuse":"quarantined"}}}}
```

The metadata object has exactly these five fields. `abortAcknowledgement` is
`received`, `timed-out`, or `failed`; all other values are fixed as shown.
Even `received` reports `remoteOutcome:"unconfirmed"`. Identical valid instances
may agree. Any recognized malformed or conflicting instance, unsupported
version, or an explicit `resumable` value other than false yields a null
projection. In particular, null and nonboolean values do not mean the default.
Old records and turns without this evidence also yield null. Metadata inside
tools or arbitrary nested content is not evidence. Inspection and collection
use the same parser and never reinterpret the retained raw result.

## Coordinator admission control

Admission is an explicit operator capability, separate from the model's review
tools and from provider observation. It covers every route used through each
registered store. It does not rewrite routes, receipts, or accepted action
records and does not infer a pause from silence or a failure.

```text
agent-delegation ahp admission configure CONTROL scope.json
agent-delegation ahp admission status CONTROL
agent-delegation ahp admission pause CONTROL pause.json
agent-delegation ahp admission resume CONTROL resume.json
```

Configure only new empty stores, before launching any callers. Populated
stores join with [`enroll`](shared-recovery.md#enrolling-stores-in-a-shared-runtime),
which also gives the scope a shared runtime. All paths are absolute. The scope
file is:

```json
{"version":1,"scopeId":"shared-provider-qualification","stores":["/absolute/fable-store","/absolute/neon-store"]}
```

Configuration starts paused at revision 0 and returns:

```json
{"version":1,"scopeId":"shared-provider-qualification","state":"paused","revision":0,"pause":{"id":"generated-pause-id","reason":"Initial registration requires coordinator resume."}}
```

Resume with `{"expectedRevision":0,"pauseId":"generated-pause-id"}`. It verifies
complete registration and returns open revision 1 with `pause:null`. To pause:

```json
{"expectedRevision":1,"pauseId":"operator-chosen-unique-id","reason":"Explicit containment qualification"}
```

Success returns paused revision 2 with that ID and reason. Resume requires that
same pause ID and revision. A repeated identical current pause is idempotent;
stale revisions or mismatched releases fail without changing state. The pause
survives coordinator exit and never expires or resumes automatically.

Each original owner checks admission locally before editor discovery or
connection, releasing that preflight lease immediately. Paused or unavailable
admission therefore refuses without touching the editor. The owner checks again
before recording either creation or send intent. Its mutation lease lasts through the bounded socket write, and ends
before waiting for a remote reply. Pause uses an exclusive lease. A busy gate
returns an error without acknowledging a pause; the coordinator may explicitly
retry. Owners tolerate brief exclusive coordinator operations by retrying a
contended shared lock for up to 250 ms, in intervals of at most 10 ms. They read
the resulting open/paused state only after acquiring it. Persistent contention
reports unavailable; it never waits indefinitely. Coordinator requests are
parsed before taking the exclusive lease. Acknowledged pause prevents subsequent create/send writes through these
registered callers. Previously written requests can still reach the host or
settle later; pause does not drain remote queues or cancel accepted work.
Failed or timed-out sends destroy their transport before releasing the lease,
so later observation cannot flush an old buffered prompt. After send intent,
the original action stays uncertain or accepted according to exact evidence.

If pause wins before creation or between creation and send, the original owner
permanently closes that action as `not-dispatched`. Managed status reports
`owner.setupFailure` with `phase:"admission"`, `rpcCode:null`, and
`code:"admission-paused"` or `"admission-unavailable"`. Reopening the reference
or resuming admission never starts that action. Already accepted owners keep
serving skills and observing; offline result/status and read-only reconciliation
remain available. Existing migration drain gates retain their separate purpose.
Managed refusal diagnostics publish before the closed outcome becomes visible.
If publishing the diagnostic fails, the owner stops before dispatch and the
occupied action address remains uncertain; reopening cannot acquire a new owner.

Stores retain both an immutable `.admission-required.json` declaration and an
`.admission.json` locator. Losing or corrupting either artifact independently
fails closed; open admission also checks the other registered stores' coverage.
Missing or corrupt central state denies admission. Legacy compatibility applies
only where neither store artifact exists. Deleting both artifacts is therefore
outside the retained-registration guarantee. These are cooperating local callers,
not a protection boundary against arbitrary filesystem writers or old binaries.

Registration across separate directories is not atomic. Configuration keeps the
central state paused while publishing registrations and resume verifies every
member. An interrupted configuration must be completed before launching callers;
a store not yet marked cannot infer the intended registration. Enrollment of
populated stores writes its declarations before the control state, so an
interrupted enrollment fails closed. Automatic session replacement and provider
generation management are outside this client.

## Scripted AHP host requirements

Discovery calls the configured CLI as `agent endpoints --user-data-dir PROFILE`.
Return `{"endpoints":[{"type":"editor","instanceId":"...","endpoint":{"type":"socket","path":"..."},"connectionToken":"fixture-only"}]}`.
No `agent ps` lookup is needed to create the new session.

The client opens the local authenticated WebSocket and sends initialize with
protocolVersions `["1.1.0"]`, subscribes `ahp-root://` to validate the selected
provider/model/reasoning, and sends createSession with a client-selected session
URI, provider, workingDirectories, config and activeClient. It subscribes the
session for defaultChat and verifies workingDirectories/provider, then subscribes
the verified chat before dispatch so an immediate refusal is observable. It sends
`dispatchAction` with `chat/turnStarted`, a pre-recorded turnId/clientSeq and exact
prompt/model. The fixture can return the exact turn in
`turns` with terminal state and message (including model), or activeTurn with the
same id/message (active turns have no terminal `state`). Acceptance requires that
exact turn, prompt, model and reasoning configuration; an empty chat
is uncertain. To exercise lost acknowledgement, close the socket after recording
the turnStarted action. Reconcile initializes a fresh observer and only subscribes
the recorded session/chat; it never creates a session or sends an action.

For `copilotcli`, VS Code projects the requested `model.config.thinkingLevel`
as `model.config.reasoningEffort` to non-editor clients. Evidence comparison
accepts that documented spelling with the exact same value; it still requires
the same model ID and every other selection field. Missing/different effort,
malformed values and contradictory dual keys are rejected. The captured request
and observed turn are retained unchanged, so read-only reconciliation can
recover a previously uncertain action without resending or rewriting its turn.

For managed routes, the peer may issue reverse `resourceRead`, `resourceList`
and `resourceResolve` requests during any RPC or while the owner waits. Request
methods are handled before response-ID matching. Read replies include
`encoding:"base64"`; omitted encoding means UTF-8 in the host protocol. The
service is restricted to its selected plugin directory, with an 8 MiB read cap.
Resource writes and paths escaping that directory are rejected.
AHP chat snapshots may arrive as one large WebSocket frame. Both the frame and
whole-message receive limits are 64 MiB; the message budget has not increased.
An oversized snapshot reports that bound without payload data or endpoint
tokens. Editor discovery parse failures report only whether session or endpoint
stdout was empty, incomplete JSON, or malformed JSON; they are not silently
retried or treated as a different editor.
The same format-version nonce is used by saved-receipt assignments on restore,
so upgrading invalidates incorrectly materialized caches from older resource
replies without editing existing configs or receipts. Restoring skills checks
that exact nonce and client ID before allowing a prompt.

An interrupted owner connection reconnects with the same client ID, last seen
server sequence and recorded session/chat subscriptions. Only host error
`-32008` permits an initialize fallback with that same ID. Reconnect verifies
the original session and required skills; it never creates a session, sends
the prompt again, or republishes customizations. If the host has forgotten its
service, status remains disconnected/unavailable. A new process recovers the
old owner's service only through the coordinator's service recovery, never
through an `action` command. Retained exact terminal evidence allows the owner
to exit even if an observer collected it while the owner was offline.

Store layout: `<store>/<operation>/record.json`, protected by a separate OS lock
file. The manifest includes the action map; the server can inspect it to assert
that each mutation is preceded by a committed typed intent. The record contains
no endpoint tokens. A storage lock releases on crash, but cannot recreate an
action's single dispatch claim.

Managed status lives alongside the journal as `owner-<key-hash>.json`; its
separate `owner-<key-hash>.lock` is held for the service lifetime. Private
diagnostics go to `owner-<key-hash>.log`. Saved accepted-turn evidence, when
the host supplied it, is `evidence-<key-hash>.json`. These files never grant
dispatch authority. The owner request is passed through a private pipe, not a request
file that must outlive the Glade caller.

Checkpoints flush the file and publish it atomically. Directory flushing is
implemented on Unix; Windows power-loss durability is not qualified by this
slice. The acceptance tests exercise process interruption and recovery.
Detached process behavior is qualified on Unix; Windows detach flags are
implemented, but Windows runtime and power-loss behavior require their own
acceptance run.

Reconcile and result resolve references without the original Glade call, so later
tool calls can collect Fable independently. The host controls access to the store.
