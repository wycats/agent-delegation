# Recover independent reviews through Glade

`author.ts` is the product author's example. It starts separate Fable and Neon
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
const fable = await reviews.start('fable', { target: 'work-fable', prompt: input.fable })
const neon = await reviews.start('neon', { target: 'work-neon', prompt: input.neon })
// Return both outcomes. On interrupted execution:
await delegation.recover(original)
// A later tool call needs only the accepted assignment:
await delegation.result(assignment)
```

These labels are supplied by this host and select new conversations on captured
routes. They do not change the installed CLI's saved-chat targets. Starts that
require a client-served plugin are rejected in this slice because that service's
execution lifetime still needs qualification.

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
