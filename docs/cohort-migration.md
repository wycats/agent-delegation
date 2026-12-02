# Qualifying a separate editor without changing saved receipts

This candidate interface moves a reviewed cohort to one explicit editor CLI,
profile, and instance. It does not install software, copy editor history, sign
in, start a session, submit a prompt, adopt a saved AHP client, or change an
original receipt. Keep the old editor and all original saved artifacts available.
A candidate qualification is not authorization to migrate production.

The coordinator must pause admissions across the selected callers from source
capture through the stopped-writer history copy and apply. Capture observes an
idle source; it does not freeze remote writers. In particular, older installed
binaries do not understand these gates or overlays. Enumerate their callers and
move them to the qualified binary before a later production cutover. Arbitrary
private copies of route files do not follow a different route path's overlay.

## Request and source capture

Use absolute paths. The pair config and receipt remain the original files.
Candidate fresh routes must preserve all original route settings except CLI,
profile, and instance. Each must be covered by a saved pair with the same
workspace, provider, model, plugin/skill configuration, and `sessionPolicy`.
A fresh route requesting full approval also needs a covering saved pair whose
source capture reports both configured `autoApprove` and `effectiveApprovalMode`
as `autoApprove`. A matching configuration declaration is not sufficient.
Candidate verification must preserve those observed values before activation.

```json
{
  "version": 1,
  "candidate": {
    "cli": "/private/candidate/bin/code",
    "profile": "/private/candidate/profile",
    "instanceId": "explicit-candidate-instance"
  },
  "sourceSnapshot": "/private/qualification/source-capture.json",
  "pairs": [{
    "config": "/private/original/neon-config.json",
    "receipt": "/private/original/neon-receipt.json",
    "retainUnresolved": false,
    "acknowledgeUnknownQueue": true
  }],
  "freshRoutes": [{
    "name": "neon",
    "fromConfig": "/private/current/routes/neon.json",
    "toConfig": "/private/candidate/routes/neon.json"
  }],
  "actionStores": ["/private/qualification/actions"],
  "retainedActions": []
}
```

While the original host is still available:

```sh
agent-delegation ahp migration capture REQUEST.json /private/qualification/source-capture.json
```

Capture checks the exact source binding, session/chat, provider, model, reasoning,
idle state and local required-skill content. Missing queue data remains `null`;
`acknowledgeUnknownQueue` explicitly accepts that uncertainty for this qualification,
and never means that the queue is empty. A receipt with an unresolved attempt
requires `retainUnresolved`; capture preserves its uncertainty.

The immutable capture stores original artifact hashes and full-turn history
hashes, including messages, tools, response parts, IDs, states and ordering. It
also stores per-field hashes to diagnose discrepancies without printing chat
contents. There is currently no normalization of replay differences. A differing
ID/state fails closed even if a later independent review might establish context
equivalence. Context continuity and the exact original receipt result are separate
claims; this migration never rewrites either to make a comparison pass.

Source capture does not contact the future candidate, so its instance can be
filled into the request after the stopped-writer copy and isolated candidate
launch. The capture binds the source, not that future identity. Preserve the
capture file. If source artifacts change, take a new reviewed capture under a new
path; overwriting capture evidence is not supported.

## Plan, verify and apply

```sh
agent-delegation ahp migration plan REQUEST.json PLAN_DIR
agent-delegation ahp migration verify PLAN_DIR
agent-delegation ahp migration apply PLAN_DIR
agent-delegation ahp migration status PLAN_DIR
```

Plan freezes the selected inputs, candidate executable and managed-action
inventory. Verify observes each candidate chat with a fresh observer identity and
requires its full-turn history to match source capture before first apply. It
checks local skill content, but does not claim an actual provider skill load.
The separate Glade acceptance supplies that live evidence.

The declared plugin manifest and required `SKILL.md` files remain pinned to their
qualification baseline on every verification and new-instance reconnect, even
when `pluginRevision` is unchanged. This includes `plugin.json` being absent or
present, the selected primary/fallback skill path, and the resolved plugin/file
identities. Drift present at the start fails before observing the candidate; a
second check follows observation. Neither refusal replaces central state or
routes. Restoring the original qualified files permits verification.
These checks do not freeze receipt evidence, retained results, or the drained
action-store inventory; those may legitimately evolve after the first apply.

New source captures retain this selection evidence inside the already checksummed
capture JSON; the plan and pointer format remains version 1. Older captures remain
usable when their existing file hashes identify an unambiguous canonical root and
selected files. An unrecorded optional `plugin.json` means qualified absence.
Older aliased or ambiguous selections fail closed when they lack sufficient
identity evidence; no old capture or plan is rewritten to invent that evidence.
The gate covers the declared manifest and required skill files, not every resource
that a skill might reference, and does not change the running skill service.

Every declared managed-action key is inventoried, including keys with a live
owner that have not yet recorded an action. Live owners and unreviewed unresolved
actions block cutover. A known historical unresolved action may be retained with
its exact store, operation, key, `recordSha256`, and nonempty `reason`; a live owner
cannot be excluded this way. The journal is never modified by migration.

Apply holds exclusive receipt and action-store admission gates, stages inert
pointers, writes immutable validation, then activates the whole cohort with one
atomic state replacement. An interrupted staging can be retried: no route is
active until that checkpoint. Repeating apply on any committed generation is
read-only and does not revert a newer instance. Repeating plan with the exact
request can recover a missing initial prepared-state file after interruption.
An empty directory without a completed plan cannot be adopted automatically.
Process-local gate scopes explicitly unlock on release, including error paths;
a child briefly inheriting an open descriptor before exec cannot extend that
scope. Independently acquired shared leases remain independent. Missing central
state after any pointer staging or validation fails closed; plan retry cannot
reset a previously committed migration to an inert prepared state.

The original receipt, connection sidecar, transcript, result and config remain
unchanged. `<receipt>.migration.json` and `<route>.migration-route.json` identify
one checksummed central plan. New native action claims through those fixed route
paths consume its active overlay only in registered action stores. Unregistered
stores fail closed. Already captured action routes and accepted action references
remain immutable. Existing older binaries ignore these new overlays and gates;
this is why an explicit coordinated admission hold is still required.

## Restart and rollback

```sh
agent-delegation ahp migration reconnect PLAN_DIR NEW_EXPLICIT_INSTANCE
agent-delegation ahp migration rollback PLAN_DIR
```

Central reconnect keeps CLI/profile fixed and rechecks the entire cohort before
publishing the new instance for both saved receipts and fresh routes together.
Every saved chat's full-turn history must exactly match its last qualified
validation, including messages, response/tool parts, IDs, states and ordering.
Existing validation artifacts already contain these scoped hashes; no receipt or
old validation is rewritten to establish the comparison.

This conservative check also refuses legitimate new same-chat turns that occurred
since the last qualification. This saved-receipt migration has no fresh
pre-restart capture. Managed action stores do: a
[shared runtime](shared-recovery.md#checkpoint-and-switch) takes a fresh
checkpoint of current history before each switch, and can include saved pairs'
chats in it. That checkpoint verifies history; it does not move a migrated
pair's routing, which stays with `migration reconnect`. A changed history therefore needs separate
review; reconnect leaves the entire old binding in place instead of treating a
same-ID chat as proof of continuity. Offline original results remain available
independently of that refusal. Per-field hashes identify differences without
printing transcript contents.

Reconnect is not an automatic retry or owner takeover. New action claims cannot
race that checkpoint in registered stores. Saved-chat operations hold their
receipt gate through actual dispatch, not merely command parsing.

Rollback requires unchanged original saved artifacts, drained/explicitly retained
actions, both exact source and candidate hosts available and idle under the
request's queue acknowledgment, and identical current full-turn history. It
records that comparison in a new immutable validation checkpoint before disabling
the overlays. If the candidate has newer context, or the original host is no
longer available, routing remains committed and rollback reports that continuity
is unqualified. Post-use history reconciliation is deliberately not implemented.
A rolled-back plan is closed and cannot be reapplied. A new reviewed migration
would need a new source capture and plan. Additive enrollment of action stores
is a [shared runtime](shared-recovery.md#enrolling-stores-in-a-shared-runtime)
operation, separate from these plans.

Per-receipt reconnect refuses an active centrally migrated pair and points to
central reconnect. `new-receipt` also refuses before creating a successor: same-chat
successors for uncertain migrated receipts are not yet supported, and central
reconnect does not enable them. Settled follow-ups and independent fresh Glade
assignments remain available through the qualified routes. This is a cutover
limitation that must be considered separately from provider-recovery acceptance.

All proof and validation files are private local summaries and hashes. They do
not contain endpoint tokens or full chat transcripts. Unix files/directories are
flushed after publication; Windows power-loss durability remains unqualified.

The present isolated candidate uses a sequential authentication handoff. Its old
launcher is sealed after copying the stopped profile, so the dual-live rollback
precondition is intentionally unavailable there. The controlled-peer rollback
tests do not qualify a stopped-source or restarted-source rollback. A real reverse
handoff would require a fresh candidate capture, latest history transfer back,
verification of the returned source instance, and an explicit central source
binding; that lifecycle is a separate production rollout gate.
