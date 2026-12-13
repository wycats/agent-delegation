import { z } from "zod";
import type { ProductTool, ProductToolOutcome } from "@vercel/glade/products";
import { NativeDelegation } from "./native.ts";

const reference = z.strictObject({
  version: z.literal(1),
  operation: z.string(),
  key: z.string(),
  kind: z.literal("start"),
});
const startInput = z.strictObject({ target: z.string(), prompt: z.string() });
const actionInput = z.strictObject({ action: reference });
const waitInput = z.strictObject({
  action: reference,
  afterCursor: z.string().optional(),
  checkpointAt: z.string().optional(),
});
const collectionInput = z.strictObject({ assignment: reference });
// The model and runtime receive the same closed shape. This target uses enum
// for literals and no schema dialect marker, including for nested references.
const inputSchema = (schema: z.ZodType) =>
  z.toJSONSchema(schema, {
    target: "openapi-3.0",
  }) as ProductTool["declaration"]["inputSchema"];
const outcome = (value: unknown): ProductToolOutcome => ({
  output: { type: "json", value: JSON.parse(JSON.stringify(value)) },
  isError: false,
  contributions: [{ format: "delegation-v1", value }],
  interactions: [],
});

/** Host-managed reviews. Product authors hold references, never owner processes. */
export function managedReviewTools(
  delegation: NativeDelegation,
  options: { subscription?: string; signals?: readonly { name: string; path: string }[] } = {},
): ProductTool[] {
  async function wait(input: unknown, signal: AbortSignal) {
    const request = waitInput.parse(input);
    return outcome(await delegation.wait({
      ...request,
      ...(options.subscription === undefined ? {} : { subscription: options.subscription }),
      ...(options.signals === undefined ? {} : { signals: options.signals }),
    }, signal));
  }
  async function inspect(input: unknown) {
    const status = await delegation.status(actionInput.parse(input).action);
    const { pid: _pid, connected: _connected, ...owner } = status.owner;
    return outcome({ ...status, owner });
  }
  async function collect(input: unknown) {
    const { assignment } = collectionInput.parse(input);
    const saved = await delegation.result(assignment);
    if (saved.status === "terminal") return outcome(saved);
    if (saved.status !== "unknown")
      throw new Error("Invalid collection response");
    const submission = await delegation.reconcile(assignment);
    if (submission.status !== "accepted")
      return outcome({ ...saved, submission });
    return outcome(await delegation.result(assignment));
  }
  async function reconcile(input: unknown) {
    return outcome(await delegation.reconcile(actionInput.parse(input).action));
  }
  return [
    {
      declaration: {
        type: "function",
        name: "start_review",
        description:
          "Start an independent review. Its host keeps skills available after this caller moves on. A coordinator admission pause can refuse new work as not-dispatched; reopening or resuming does not retry that action.",
        inputSchema: inputSchema(startInput),
      },
      executionMode: "parallel",
      async execute(call) {
        const request = startInput.parse(call.input);
        const review = delegation.forCall(call);
        await review.prepare(["review"]);
        return outcome(await review.launch("review", request));
      },
      async recover({ original }) {
        const saved = await delegation.recover(original);
        if (!Object.hasOwn(saved, "review"))
          throw new Error("Recovery omitted review");
        return outcome(saved.review);
      },
    },
    {
      declaration: {
        type: "function",
        name: "inspect_review",
        description:
          "Read saved transport, skill-service, and exact-turn evidence without taking over or making a fresh remote query. Prefer wait_review while waiting for a meaningful change. owner.state concerns the local service process; owner.updatedAt is only local publication. observation.observedAt is the last matching turn snapshot and lastChangedAt is its last content change. An active snapshot or connected transport does not prove inference is running. Provider health stays unknown without a direct signal. owner.state needs-recovery is repaired only by the host's coordinator; owner.service and owner.recovery report what it did. observation.acceptedTurn is how saved history replays the accepted turn, not a result.",
        inputSchema: inputSchema(actionInput),
      },
      executionMode: "parallel",
      execute: ({ input }) => inspect(input),
      recover: ({ original }) => inspect(original.recordedInput),
    },
    {
      declaration: {
        type: "function",
        name: "wait_review",
        description: "Wait quietly for actionable review changes. Issue one standalone wait only after consuming other tool results; do not batch indefinite waits together or with immediate work, because the model receives a tool batch only after every call finishes. Pass the returned cursor as afterCursor on the next wait to acknowledge notifications. A checkpointAt timestamp requests a one-time checkpoint. Collect the review when it is terminal.",
        inputSchema: inputSchema(waitInput),
      },
      executionMode: "parallel",
      execute: (call) => wait(call.recordedInput, call.signal),
      recover: ({ original, signal }) => wait(original.recordedInput, signal),
    },
    {
      declaration: {
        type: "function",
        name: "reconcile_review",
        description:
          "Read the original remote turn to resolve uncertain acceptance. Returns the same action and an assignment reference if accepted; never starts, adopts, or resends work, and never restores a skill service. observed, when present, says which shared runtime generation was read and what the host knows about the accepted turn in saved history.",
        inputSchema: inputSchema(actionInput),
      },
      executionMode: "parallel",
      execute: ({ input }) => reconcile(input),
      recover: ({ original }) => reconcile(original.recordedInput),
    },
    {
      declaration: {
        type: "function",
        name: "collect_review",
        description:
          "Collect one exact review, including a result retained after its owner exits. If no result is available, includes any unresolved or refused submission learned during reconciliation. An error with localSettlement closes the host turn while remote outcome remains unconfirmed and session reuse is quarantined; preserve partial output and do not resend. An unknown result with savedReplay shows the accepted turn as saved history replays it, including partial output: the host recorded no terminal evidence, so it is not a finished review and not a reason to resend.",
        inputSchema: inputSchema(collectionInput),
      },
      executionMode: "parallel",
      execute: ({ input }) => collect(input),
      recover: ({ original }) => collect(original.recordedInput),
    },
  ];
}
