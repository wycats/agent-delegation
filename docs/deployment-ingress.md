# A coordinated deployment for existing callers

An imported Glade host can keep an absolute executable path long after the
`current` symlink changes. Its three-argument `NativeDelegation` instance also
predates `sharedControl`. A deployment ingress lets an operator update those
known entry points together while keeping their existing action references.
It is explicitly selected; the native client does not discover it from a home
directory, environment variable, store location, or a conversation.

```text
agent-delegation --deployment MANIFEST --entry ENTRY <original arguments...>
agent-delegation deployment update MANIFEST UPDATE
```

Each installed dispatcher names one entry in a private manifest. The entry
records the exact redirected path, a preserved original executable with its
digest, and either `current` or `f1` wire compatibility. The manifest pins the
candidate executable too. Staging a dispatcher is a separate installer task:
preserve original bytes, enumerate absolute aliases and hash-checking callers,
and prepare reversible replacements before changing any active entry point.
The native deployment command neither installs those dispatchers nor modifies
caller integrity manifests.

The manifest has three modes:

| Mode | Behavior |
| --- | --- |
| `passthrough` | Invoke the digest-verified preserved original with the original arguments. |
| `hold` | Allow local status, wait, result and original-action recovery reads; refuse preparation, joins, launches, reconciliation and all saved-receipt transport. |
| `active` | Use declared shared stores for managed actions; allow only explicitly declared saved receipt pairs. |

Invocations hold a shared deployment lease through validation. A read-only
`action wait` releases it before waiting, retaining its authorized observation
scope; it cannot dispatch or block a later hold. Other invocations retain the
lease through completion. A revisioned update needs
the exclusive lease and refuses while an invocation still holds it. Publishing
`hold` therefore closes both sides of a prepare/launch gap: a later launch
cannot send or even add a paused-refusal journal after the final capture.
Reconciliation is held because it can retain new evidence. `action recover`
here means local original-action recovery, not coordinator service recovery.
`action status`, `action wait`, `action result`, and `action recover` stay local. They do not
join a store, connect to an editor, or create another dispatch claim.

Detached owners already launched before the hold still exist independently.
The operator must drain them and other writers before capture. The ingress is
not a fence around unlisted executable paths or direct coordinator commands.
Preparation must identify those boundaries rather than claim global coverage.

## Explicit store policy

`stores` lists existing private stores. A populated store must be explicitly
enrolled by the coordinator before a deployed prepare, launch or reconciliation
can use it. Enrollment preserves journals and references; the deployment does
not repair missing declarations or fall back to captured editor instances.

`futureStores` declares specific roots for new private stores. Each scope also
declares the allowed targets, their route files and digests, and their exact
CLI/profile/provider/model affinity. A shared route explicitly uses
`runtime: "shared"` instead of captured CLI/profile fields. The old prepare
request must contain the original named target in `original.recordedInput`;
launch must name that same declared route. Unsupported original-input shapes
require explicit coordinator enrollment rather than inferred membership.

A new empty store joins only on an allowed prepare, under the deployment lease
and the shared control's gate. An unknown populated store is refused. Paths
cannot traverse symlinks or use `..` components. A missing control, incomplete
membership, changed pinned route, or mismatched target fails closed. Import,
local reads and reopening do not enroll anything.

## Compatibility and saved receipts

The exact installed `f1` decoder supports ordinary retained results and ignores
new optional service fields, but rejects the newer admission diagnostic enum.
For that declared compatibility mode only, status moves `owner.setupFailure`
with phase `admission` to `owner.deploymentSetupFailure` and records
`owner.deploymentCompatibility: "f1-admission-detail"`. The submission, refusal
reason, owner detail, accepted identity, recovery evidence and complete terminal
object remain unchanged. New adapters receive the current response unchanged.

Saved CLI targets and managed Glade targets are different populations even when
both are named `work-fable`. The manifest's `savedReceipts` policy is either
`{ "mode": "local-result-only" }` or `declared` with exact config/receipt pairs
and their session, chat, effective CLI/profile/workspace/provider/model identity.
The native operation checks that identity under its ordinary receipt and
migration locks, before opening a transport. Instance IDs and attempt/result
bytes may evolve through the independently coordinated saved-pair workflow.
All transport commands, including named-target check, inspect, watch, submit and
reconnect, are refused while held. Active transport requires a declared pair;
new receipt creation and low-level sends are not exposed through this ingress.
Local retained results remain readable. No read automatically reconnects,
resends, migrates, or changes a saved pair's account or profile.

Before activating declared pairs, the operator separately verifies their
receipt-preserving connection transition. Pin baseline bytes in rollout
evidence, not as a permanent prohibition on legitimate later result updates.
Saved pairs do not become shared action-store members.

## Activation and return

An update carries `expectedRevision` and the complete `next` manifest at the
following revision. Candidate, original entry identities and control stay fixed
through activation. Population and saved-pair policy changes require an existing
hold. Passthrough cannot jump directly to active. Set the one-way `activated`
latch while still held, before the first enrollment or binding/history change;
this disables unsafe rollback without briefly opening ingress. Once latched,
an old-binary passthrough is not an available rollback: preserve the
new ingress and use the shared runtime's verified latest-history return.

The initial transition from an older host without `recoveryIdentity` is a
bootstrap, not a successful strict checkpoint/switch. That bootstrap and its
rollback artifact need separate host-owner evidence. Enrollment alone does not
prove history transfer, remote idleness, queue emptiness, or exact terminal
recovery for an unresolved action.
