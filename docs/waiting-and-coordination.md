# Wait for a question, decision, or result

Use `action wait` or Glade's `wait_review` when an assignment is a pending
dependency. A native observer samples local evidence without invoking a model
for every heartbeat. It returns actionable changes, never periodic timeouts.
Cancelling the observer leaves the assignment and its skill-service owner running.
Issue one standalone wait after consuming other tool results. Glade delivers a
tool batch only after all its slots settle; batching indefinite waits can hide
one completed result behind another pending assignment.

```sh
agent-delegation action wait /absolute/action-store /absolute/wait.json
```

```json
{
  "action": {"version": 1, "operation": "<operation>", "key": "review", "kind": "start"},
  "subscription": "integration-owner",
  "signals": [
    {"name": "blocking-question", "path": "/absolute/QUESTIONS.md"},
    {"name": "review-ready", "path": "/absolute/CHECK-REQUEST.md"}
  ],
  "checkpointAt": "2026-12-03T21:00:00Z"
}
```

Glade exposes the action, optional `afterCursor`, and optional `checkpointAt` to
the model. `managedReviewTools(delegation, {subscription, signals})` supplies the
host-owned subscription and file paths. Omit the deadline when no scheduled
decision is useful. It is a one-time notification, never permission to cancel
the assignment or resend work.

## Delivery and recovery

A response contains `version: 1`, the original `action`, a `cursor`, a nonempty
`notifications` array, and the latest local `snapshot` (null when unavailable).
Each notification has `kind`, stable `key`, and small `data`. Kinds are `terminal`,
`attention`, `submission`, `owner-unavailable`, `observation-unavailable`, `signal`,
and `checkpoint`. Collect results through the original reference; read a named
question or review artifact before deciding what follows.

Pass the cursor as `afterCursor` on the next wait to acknowledge delivery. Keep
it in the caller's durable operation record. An interrupted wait recovers with
its original input; an unacknowledged notification replays with the same cursor.
Delivery is at least once: make external effects idempotent before acknowledging.
A returned cursor alone does not establish that another participant consumed a
handoff.

One observer holds a process-lifetime lock per action/subscription. A competing
observer fails explicitly; use the named owner rather than retrying in a loop.
Glade also holds a private stdin pipe to its observer. If the caller process
dies, the observer exits and releases its lock so recovery can resume. A wait
through deployment ingress passes scope validation, then releases the deployment
drain lease; existing read-only observation does not prevent a coordinated hold.
The observer writes separate `wait-*.json`/lock sidecars, leaving action journals
unchanged. It never dispatches, restores service, enrolls stores, or queries the
remote host. The subscription binds the store, action and declared file signals;
changing those needs a new subscription name. A later wait can set a new deadline.

Heartbeat timestamps, output progress, resource-read counts and file mtime
changes stay quiet. Attention digests distinguish replacement questions at the
same count. Older owners without a digest retain count/boolean-based detection;
upgrade them before relying on same-count replacement detection. Signals are
regular files, content-hashed, up to 1 MiB each and at most 32 per subscription.
Use them for blocking questions, ready artifacts and substantive reviews; keep
heartbeat logs elsewhere. Publish atomically and retain until consumed.

This observes retained state while a wait is pending. It cannot recover transient
questions that appeared and disappeared while no observer ran. A connected owner
does not establish provider health. Missing observation is an explicit exception;
a quiet interval alone does not establish failure.
Malformed diagnostic or signal files produce actionable exceptions without hiding
a valid retained terminal result. Checkpoint instants are normalized and remembered
after acknowledgement, including across waits that omit the deadline.

## Messages that move work forward

Name one monitoring owner and the recipients dependent on its result. Send a
message when it changes a recipient's decision, implementation, available work,
or responsibility: a question, technical finding, ready artifact, dependency
release, accepted ownership transfer, or failure requiring action.

Preserve substantive review and early corrections. A supported race, contract
mismatch, or invalid assumption belongs with the affected owner immediately;
it need not wait for a final report. A handoff carries its finding or artifact,
evidence, next action, and owner.

Acknowledge an ownership transfer once. Acknowledgement-only messages need no
reply. Suppress unchanged "still running", "no verdict", and "hold remains"
relays; the dependency record already carries that state. Answer a direct user
status request from current evidence.

Give each owner a complete bounded stage with prerequisites and acceptance
conditions. Let deterministic guards check routine prerequisites. Preserve
independent review and explicit controls for production switches, account changes,
and consequential lifecycle actions. Preparatory substeps within an authorized
stage do not each need another conversational approval.

Use an interruptible tool wait for pending dependencies. A user-facing update
cadence should not become periodic inference to announce unchanged state. If
the installed client lacks this capability, retain the existing operator and
state the observation boundary; do not claim a new subscription is running.

## Verification

Native tests advance thirty minutes of virtual time while heartbeat, observation,
output-progress and resource-read fields change. The wait remains pending and
returns when the exact result is retained. Tests also exercise replacement
questions, durable replay/acknowledgement, owner loss, missing evidence, content
handoffs, one-shot deadlines, competing observers and cancellation. Adapter tests
cover signal forwarding, original-input recovery and response validation.
This establishes tool-return behavior. Live billing savings require callers to
adopt the wait instead of wrapping it in model-driven polling.
