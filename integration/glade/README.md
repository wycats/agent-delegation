# Delegate independent reviews through Glade

Use `wait_review` for pending dependencies: actionable notifications and resumable
cursors replace periodic model wake-ups. See [waiting and coordination](../../docs/waiting-and-coordination.md)
for host-supplied signals, recovery, cancellation, and messaging rules.

Use `managedReviewTools` to let a Glade caller start a review, move on, inspect it
from another conversation, and collect its exact result later. The native host
owns the delegate connection and skill service until the result is retained.
Independent starts use independent conversations, including when they select the
same model. No caller has to release a shared chat or keep a process handle alive.

`index.ts` exports the host adapter and tools. A product author registers them
through Glade's provided-tools contribution:

```ts
import { NativeDelegation, managedReviewTools } from './delegation/index.ts'
import { defineProduct } from '@vercel/glade/products'

const delegation = new NativeDelegation(binary, privateStore, {
  'work-fable': fableRoute,
  'work-neon': neonRoute,
})

const reviewProduct = defineProduct()(
  { id: 'review', label: 'Independent reviews' },
  () => ({
    skills: null,
    tools: {
      base: 'engine-default' as const,
      capabilities: [],
      provided: managedReviewTools(delegation),
    },
  }),
)
```

The model can call `start_review({ target, prompt })`, retain the returned
outcome, and use `inspect_review({ action })`, `reconcile_review({ action })`, or
`collect_review({ assignment })` from this or another authorized caller. Each
start creates an independent conversation; the target supplies execution settings,
not a shared saved chat. A native owner serves the captured plugin route while
that assignment works. The caller may finish and close its Glade session without
owning the delegate's process lifetime.

`inspect_review` keeps acceptance separate from service health. An accepted
assignment can have a live owner, a retained terminal result, or a skill service
that needs recovery. Inspection does not adopt the conversation or restart its
owner. Collection retains the offline-first exact-turn behavior. Neither a lost
caller response nor service failure authorizes another start.

The author supplies instructions describing the four calls:

```text
Call start_review({ target: "work-fable", prompt: "Review the proposed API." }).
Keep the returned outcome, then continue the surrounding work.
For accepted work, keep its assignment reference.
For uncertain work, keep its action; do not assume acceptance or resend.
For not-recorded work, keep its action too; its detached owner may still start.
Call inspect_review({ action: theReturnedAction }) when checking progress.
Call reconcile_review({ action: theReturnedAction }) to resolve uncertainty.
If reconciliation returns accepted, use that returned assignment reference.
Call collect_review({ assignment: theReturnedAssignment }) for the exact result.
If collection is still unknown, inspect its submission before deciding to wait.
If that submission is rejected or not-dispatched, report the refusal.
Otherwise collect the same reference later; never resend to resolve uncertainty.
Start an independent Neon review with target "work-neon" and its own prompt.
```

Uncertainty is an ordinary product outcome. The caller can finish with the action
retained, then use `reconcile_review` in a later turn. This reads the original
remote turn and may retain acceptance or a terminal result; it neither starts
another review nor replaces the service owner. Its recovery callback repeats only
that observation. A still-uncertain outcome remains available for another check.
`not-recorded` also retains the original action: the owner may not have claimed
it yet. Inspection and reconciliation can read that address without launching
anything. Collection returns any unresolved or refused submission learned while
checking an unavailable result, instead of reducing it to a generic wait.

`inspect_review` separates three kinds of evidence. `owner.transportConnected`
reports the connection to the outer AHP host, and `owner.skills` reports whether
the owner can serve skills. Neither establishes that the inner model provider is
available or currently doing inference. The provider is explicitly
`{ state: "unknown", reason: "no-provider-health-signal" }` because these AHP
observations expose no direct provider-health signal. The Glade result omits the
native compatibility alias `owner.connected`.

`observation.state: "active"` means the host snapshot contains the exact active
turn. A host can continue returning that snapshot after its inner provider fails.
`observation.observedAt` records the last matching turn snapshot the owner read;
`lastChangedAt` records when it last saw different exact-turn content. Repeated
snapshots can advance the first time while leaving the second unchanged.
`observation.source` distinguishes `host-snapshot` from `retained-result`.
Unknown timestamps are `null`, including old owner records without this evidence
and retained results that do not match the owner's last sampled turn.

`owner.state` describes the local service process, and `owner.updatedAt` is only
the local status-publication time. It is not a turn progress timestamp.
Inspection reads saved evidence without querying the editor;
collection can make a read-only remote observation when no result is retained.
An owner reconnecting to the editor reports `state: "running"`,
`transportConnected: false`, and `skills: "unavailable"`; a dead owner reports
`state: "needs-recovery"`. Neither result is remote cancellation or permission to
resubmit. Pending approvals remain visible without moving the original ownership.
These tools can observe and collect work after an owner dies, but they do not
restart its skill service. `needs-recovery` must remain visible to the host;
collecting a result or reconciling a reference does not repair that service.
The host's coordinator restores it with `ahp admission recover`, outside the
model's tool catalog, and `inspect_review` then reports `owner.service` and
`owner.recovery`. The bridge refuses every native operation that is not one of
the author verbs, so no tool can reach recovery, enrollment or a switch.

## Sharing one runtime across callers

Several callers can resolve their editor connection through one shared binding
that the coordinator owns. Pass the coordinator's control directory as the
fourth constructor argument:

```ts
const delegation = new NativeDelegation(binary, privateStore, routes, sharedControl)
```

A caller's new, empty store then joins the shared runtime on its first
`start_review`. Nothing joins when the product is imported, inspected,
reconciled or collected. A store that already holds work is enrolled by the
coordinator instead. Route files can declare `"runtime": "shared"` in place of
`cli`, `profile` and `instanceId`; a route that still names an instance keeps
working and uses the committed binding.

Original references stay valid when the coordinator replaces the editor or
restores a service. Two results gain optional detail:

- `collect_review` returns `evidence` when the result is the original turn the
  host recorded as it ended. `turn.id` is still the accepted turn.
- `collect_review` returns `savedReplay` with an `unknown` status when the host
  identified the accepted turn in saved history but recorded no terminal
  evidence for it. The replay has its own ID and may hold partial output. It is
  not a finished review and not a reason to start another.

Saved replay reads persisted history. Text still streaming in the editor may
not have reached that history yet, so a missing partial does not mean the
review produced no output. When the host records a terminal checkpoint,
collection returns that original terminal snapshot, including the partial
output the host retained if the review ended in an error.

`reconcile_review` returns `observed` when it read through the shared binding
or asked the host about the accepted turn. See
[shared recovery](../../docs/shared-recovery.md) for the coordinator's
operations and every field.

Fresh review routes explicitly capture the requested session policy:

```json
{
  "sessionPolicy": {
    "isolation": "folder",
    "mode": "interactive",
    "autoApprove": "autoApprove"
  }
}
```

This requests full approvals for that new conversation. The native owner checks
the created session's effective policy before sending the prompt. This setting
belongs to the private fresh-conversation route; it does not alter global editor
settings or the saved-chat targets. Host restrictions can still prevent the
requested policy; that stops the assignment before dispatch rather than silently
using a more restrictive mode.

Setup failures retain a specific `not-dispatched` reason. `inspect_review` also
returns `owner.setupFailure` with a bounded `phase`, `code`, and numeric `rpcCode`
(or `null`), such as `create-session` / `managed-settings-timeout`. Raw host error
messages and data are not returned. A setup failure does not authorize a resend.

When the host explicitly settles a configuration failure, inspection and
collection expose `localSettlement`. It records the abort acknowledgement as
`received`, `timed-out`, or `failed`, while `remoteOutcome` stays `unconfirmed`
and `sessionReuse` stays `quarantined`. This closes the accepted host turn as an
error and retains its partial answer; it does not claim that remote work was
cancelled or its effects undone. The original assignment reference remains
usable for collection. Unsupported or conflicting evidence produces `null`;
older clients can omit the field. The full raw terminal remains retained.

The coordinator can pause new submissions across a configured set of private
stores. This is a host operation, outside the model's four-tool catalog:

```sh
agent-delegation ahp admission configure /absolute/control /absolute/scope.json
agent-delegation ahp admission status /absolute/control
agent-delegation ahp admission resume /absolute/control /absolute/resume.json
agent-delegation ahp admission pause /absolute/control /absolute/pause.json
```

`scope.json` contains `{ "version": 1, "scopeId": "reviews", "stores": [...] }`
with absolute paths to new empty stores. Configure starts paused at revision 0;
resume supplies the returned `pause.id` as `pauseId` and `revision` as
`expectedRevision`. A later pause supplies the current revision, a new `pauseId`,
and a short reason. A stale release cannot reopen a newer pause. The coordinator
must finish registration and verify all stores before launching callers. Existing
unregistered stores remain compatible and are outside this pause's scope until
the coordinator enrolls them with `ahp admission enroll`.

Pause is acknowledged only with exclusive access to the dispatch boundary. If a
socket write holds it, pause reports busy without changing the state; the
coordinator may explicitly retry. An acknowledged pause prevents later creation
and prompt writes. Earlier writes can still have uncertain outcomes, so a pause
is not a remote drain or cancellation. Accepted owners keep serving skills and
collecting results. A blocked new action closes as `not-dispatched` with
`owner.setupFailure.phase: "admission"` and code `admission-paused` or
`admission-unavailable`; reopening or resuming never sends its prompt.

Registered stores keep an admission requirement separately from their binding;
losing either artifact fails closed. Their control and scope coverage must also
remain valid. A directory without either artifact is an unregistered legacy
store, outside this guarantee.
Registration spans separate directories: a crash can leave not-yet-bound stores
unregistered, so it is not an atomic production-wide switch. The qualification
completes configuration before callers use any member store.

For local use, install the native executable and copy the four runtime files into
the host's source tree, where its Glade and Zod dependencies resolve normally:

```sh
mkdir -p /absolute/path/to/host/delegation
cp integration/glade/{index.ts,native.ts,managed-author.ts,package.json} /absolute/path/to/host/delegation/
```

A caller of a shared runtime needs a native binary that supports `prepare` with
`sharedControl`. Pair the binary and these files as one version.

Use Node 24 or a TypeScript-aware bundler. This is a local source integration, not
a published npm package. Hosts typechecking the copied `.ts` imports need
`allowImportingTsExtensions` in their TypeScript configuration. It requires a built Glade checkout with the product-tool
recovery API (PR #27, qualified at `44064baad17c6c370dfaee8255c8138929df42be`);
that dependency is not claimed to be in the published Glade release. The host
supplies private absolute paths; none belong in published product instructions.
The native binary must
support `action launch` and `action status`. Existing saved-chat targets and
`ahp submit/watch` continue using their existing receipts.

Qualify and distribute the native executable and these copied runtime files as
one versioned integration. The bridge accepts older responses with absent optional
evidence, but deliberately rejects unsupported normalized settlement variants.
A newer binary that adds such a variant therefore needs a matching bridge update
and recovery check before adoption. Keeping raw terminal data is separate from
understanding its normalized meaning; compatibility must not invent that meaning
or turn a validation failure into permission to start again. Retain old assignment
references and stores across the paired update.

The controlled owner proof runs separately from the original ten recovery
scenarios:

```sh
cargo build --locked --bin agent-delegation --example managed_host
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence caller-killed
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence caller-killed-mid-launch
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence owner-killed
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence host-disconnected
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence missing-required-skill
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence create-session-refused
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence approval-policy-unavailable
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence uncertain-reconcile
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence uncertain-observer
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence bad-evidence
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence health-write-failure
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence reconnect
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence provider-failed
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence pause-before-create
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence pause-before-send
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence host-local-settlement
node integration/glade/run-owned.ts /path/to/built/glade /path/to/evidence quiet-active
```

Two real Glade caller processes use the same model in distinct remote
conversations. Each caller exits before its owner is asked for skill contents
created only after that exit. An independent observer leaves the original active
client unchanged, and another review starts while the first owner continues.
Both owners retain exact terminal results and exit; reopening and offline
collection send nothing. The negative traces preserve acceptance while surfacing
an unavailable owner, with no late skill response or invented terminal result.
Killing the first caller's whole process group also leaves its native owner
serving. That crash fixture moves only the confirmed exited caller's Glade writer
marker before reopening; automatic Glade writer recovery is not claimed. A
separate mid-launch crash holds the session-creation reply, kills the caller
while `start_review` is pending, and resumes through Glade's actual recovery
callback. Recovery reads the same action while its detached owner continues;
it never launches again. A disconnected owner stays alive and reports unavailable
skills while reconnecting;
a killed owner reports that recovery is needed. A pending remote approval is
visible to the second caller without transferring ownership. This pending-approval
case is deliberately injected to test visibility under possible host restrictions,
even though the captured route explicitly requests full approvals.
A loaded plugin missing a required skill produces `not-dispatched` through the
actual Glade tool, with no prompt sent; reopening preserves that outcome.
A refused `createSession` exposes its typed setup diagnostic to the actual Glade
caller, with zero sessions created and zero prompts; reopening does not retry it.
A host that returns a lower effective approval policy also produces a typed
`not-dispatched` outcome before any prompt, even though it created the session.
The peer also applies VS Code's Copilot model projection: a sent
`thinkingLevel: "high"` is saved as `reasoningEffort: "high"`. The original send
and normalized exact result are checked independently. In `uncertain-reconcile`,
the first caller records uncertainty and exits normally, its owner still serves a
late skill, then that owner is killed. A later Glade turn reconciles the revealed
original result, obtains its accepted reference, and collects it offline. There
is one creation and one prompt throughout, with no adoption or owner replacement.
`uncertain-observer` hands that original outcome to a fresh observer, preserves
the original caller byte-for-byte, collects a still-pending result, and later
collects the exact terminal result online and offline.

The service-recovery cases keep the same owner through mismatched active model
evidence, a blocked health-file publication path, and a dropped connection.
Each requires a reverse skill read after the fault and caller exit, then exact
terminal retention without another prompt. Bad evidence produces an unknown
observation with unknown approval fields while the service stays available.
Health publication failure emits a bounded diagnostic and continues serving.
Reconnect keeps the original client identity and subscriptions; it does not
create another session or adopt one.

`provider-failed` first observes partial response content, then stops the
controlled inner provider while keeping the outer host and cached active turn
available. Two actual Glade inspections see advancing observation times but the
same content-change time, explicit unknown provider health, and the original
accepted reference. A successful late skill read proves the service remains
usable while the provider cannot finish. Reconciliation and reopening do not
send another prompt. Restoring the controlled provider lets the ordinary trace
retain the exact result; this fixture does not claim to recover a real provider.

The admission traces pause across two registered stores, retain the first
accepted review and its late skill service, and refuse another action before
creation or before its prompt write. Later collection and reopening do not
resend either action. `host-local-settlement` preserves a partial answer and
explicit local error with an unconfirmed remote outcome, including offline
collection. `quiet-active` keeps a quiet accepted turn usable without inferring
provider failure. These controlled peers qualify native/Glade consumption;
the real host's timeout, quarantine and late-event containment need separate
owning-source tests.

Exact-turn identity remains required during reconciliation. A replay that
replaces the original turn ID remains uncertain even when its prompt matches;
the model-configuration alias does not relax turn identity. Only the host's own
accepted-turn mapping, where the host supports it, can say which saved turn the
accepted ID became.
These are controlled AHP checks; live skill consumption and real editor behavior
need their own evidence.

`owned-fixture.ts` also supports a private live caller setup. Invoke it with
`PHASE ROOT BINARY`, where `ROOT/route.json` is the private fresh-session route and
optional `ROOT/caller-input.json` supplies `{ target, prompts: { first, second } }`.
Phases `first`, `second`, `reconcile-first`, `collect`, `reopen-first`, `reopen-second`, and
`offline-first` exercise the same product tools. The second caller receives the
first reference in a recorded user-message handoff. The runner's scripted model
controls the test sequence; it does not stand in for the delegated model's actual
skill use.

For a caller created with the older three-tool catalog, `recover-first` opens a
fresh local `caller-observer` with only inspection, reconciliation, and collection
tools. It hands off the original recorded start outcome from `tool-results.jsonl`
(or an explicit `recovery-handoff.json`) and reconciles then attempts collection.
`collect-recovered` checks the retained assignment later; `reopen-observer`
reopens without submitting work. The original caller stays unchanged. Glade
records a conversation's tool declarations, so adding the fourth tool is not
silently treated as a migration of an existing caller in this slice.

## Retained start/recovery baseline

`author.ts` preserves the earlier start/recovery example. It starts separate Fable and Neon
reviews, returns each acceptance independently, and collects a review using only
its saved assignment reference. Its recovery callback reads the original call's
native journal. The host owns the executable, private journal directory, and
route configuration; authors do not reconstruct conversation IDs or receipt files.
An unsupported or unconfigured target returns its own durable `rejected` outcome,
so a sibling's accepted reference is still delivered. Identity conflicts and
unavailable/corrupt journal storage remain fatal rather than being reported as
ordinary rejection. Changing a rejected route does not retry that action; a new
submission needs a new call or action key.

If a native start child closes after a signal or fails to spawn, the host bridge
reads that same action back from the journal. It validates the exact attempted
request as well as the original Glade input, so a conflicting request cannot be
mistaken for an earlier acceptance. Native nonzero exits, malformed replies, and
journal errors still propagate. The bridge waits for the child's `close` event
before this fallback; it never retries the start.
Here, a fatal journal or protocol error becomes a Glade tool error; it does not
block the entire conversation. This slice preserves partial references for
confirmed start interruption and ordinary rejection. It does not hide arbitrary
journal or protocol failures. A deliberate new `start_reviews` call has a new
identity and can send new prompts; no error authorizes automatic retry.

The bridge validates each verb's response shape before returning it. It preserves
the terminal turn's fields and response-part variants. Only an explicit `unknown`
result permits collection to reconcile; an exit-zero `{}` reply is a protocol
error, not evidence that the delegate is still working.

Collection reads a retained result first. When the delegate is still working,
it observes the captured route and reads again. A still-unknown result can be
collected later. Interrupted collection uses the original recorded assignment in
its recovery callback, which repeats only observation and local result reads.

```ts
const reviews = delegation.forCall(call)
await reviews.prepare(['fable', 'neon'])
const fable = await reviews.start('fable', {
  target: 'work-fable',
  prompt: input.fable,
})
const neon = await reviews.start('neon', {
  target: 'work-neon',
  prompt: input.neon,
})
// Return both outcomes. On interrupted execution:
await delegation.recover(original)
// A later tool call needs only the accepted assignment:
await delegation.result(assignment)
```

These labels are supplied by this host and select new conversations on captured
routes. They do not change the installed CLI's saved-chat targets. The original `start` command still rejects routes that require a client-served
plugin. Use the host-managed `launch` flow above when skills must remain available
after the caller exits.

## Run the acceptance test

Use Node 24 and a built Glade checkout with the product-tool recovery API
(PR #27, qualified here at `44064baad17c6c370dfaee8255c8138929df42be`). Install and
build that checkout using its own instructions. This repository adds no global
Node installation and writes nothing into the Glade checkout.

```sh
cargo build --locked --example glade_host
cargo build --locked
node integration/glade/run.ts /absolute/path/to/built/glade /optional/evidence/directory
```

The runner copies these TypeScript files into a private temporary package,
links the supplied Glade build and its dependencies, typechecks all integration
sources, and launches separate Glade processes. It starts a controlled Rust AHP
peer over a Unix socket. No editor, account, external model, or production target
is used. The injected Glade model chooses its collection call from the actual
recovered tool result; the assignment reference is not hardcoded into the script.
The bridge also validates the supported JSON domain before serialization and
decodes native output as a UTF-8 stream. Its tests split a multibyte character
between process-output chunks and reject values JSON would silently change.

The controlled peer accepts Fable and retains its exact terminal response. It
receives Neon's prompt but disconnects before acknowledgement and initially hides
the resulting turn. Glade then exits before committing the product-tool result.
Each peer mutation checks the native journal's committed pre-send intent, and an
independent wire log records the actual session creations and turn submissions.

The runner stops the peer and removes/changes the source routes before reopening:

- Glade recovers Fable acceptance and Neon uncertainty under the original call ID.
- A subsequent Glade tool collects only Fable's reference and exact response.
- Reopening again reuses the committed recovery without calling recovery again.
- An interrupted recovery itself can be retried without either prompt being sent.
- Missing, corrupt, or mismatched journals block the Glade turn without execution.
- Repeated native starts return saved outcomes despite missing or changed routes.
- Restoring the peer and revealing Neon's exact turn permits read-only
  reconciliation using the originally captured route, without another mutation.

Two additional ordinary-execution cases reject Neon (unsupported plugin route or
unconfigured target) after Fable accepts. The actual Glade model receives both
outcomes and collects Fable immediately, without relying on interruption recovery.
Reopening preserves the completed result and sends no additional prompt.

The `partial-later` trace starts with Fable accepted as an active turn. The peer
holds Neon's connection after recording its prompt and checking the committed
send intent; the runner kills only that real native child. Glade receives Fable's
accepted reference and Neon uncertainty in the original tool result. Two Glade
collections, separated by reopening, remain unknown while Fable works. After the
peer finishes Fable, a later collection is interrupted before Glade commits its
result. Reopening recovers that collection from its original input; further
reopening and collection preserve the exact result without resending either
prompt. Every collection reference comes from Glade's actual model context.
Fable's distinctive reply is supplied only at completion. A fresh repeated
collection runs with the peer stopped and performs only an offline result read.
Neon's hidden turn is reconciled and then revealed without another send.

The `start-corrupt` trace damages the journal before Neon's native start. The
native error reaches Glade without fallback recovery or collection, and reopening
does not send another prompt. Bridge tests also exercise real failed spawns and
signal termination, domain/protocol failure propagation, and request conflicts
during interruption recovery.
The `malformed-result` trace returns exit zero with `{}` from the result process.
Glade receives a collection tool error before reconciliation; reopening preserves
that outcome without another send. The bridge tests reject malformed responses
for every native verb and preserve structured non-markdown terminal parts.

Unexpected mutations—including session adoption—and protocol assertion failures
terminate the controlled host and fail the runner. Every ordinary execution is
counted before guards run, and negative recovery cases verify their specific
journal error, so an accidental re-execution cannot masquerade as safe failure.

`acceptance.json`, Glade operation records, native records, and `wire.jsonl` are
retained as evidence. Full records contain fixture prompts only. The runner keeps
its temporary evidence on failure as well as success.
The summary distinguishes completed recovery, retained failed recovery, and
ordinary completed-result reuse, with `null` when recovery or collection did not occur.

## Qualification limits

This is a controlled Mac/Linux acceptance test, not a live provider test or a
Windows socket test. It qualifies the author's start/recover/collect path. It
implements neither steering nor follow-up messages. It deliberately moves only
Glade fixture writer locks after observing their owning child process exit; it
does not claim automatic production recovery of those locks. The native store's
kernel lock release after process death is separately tested.

The bridge's references are addresses in a host-authorized private store, not
bearer credentials. The executable and journal must be trusted by that host.
Existing receipts, targets, and the installed `ahp submit/watch/result` path are
unchanged. See [the native wire contract](../../docs/action-wire.md) for the
supported JSON values and outcome meanings.
