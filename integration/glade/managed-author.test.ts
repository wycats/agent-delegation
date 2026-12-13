import assert from "node:assert/strict";
import { test } from "node:test";
import type { ProductToolInvocation } from "@vercel/glade/products";
import { ZodError } from "zod";
import { managedReviewTools } from "./managed-author.ts";
import { NativeDelegation } from "./native.ts";

test("inspection separates connected transport from unknown provider health and unchanged turn evidence", async () => {
  const reference = {
    version: 1,
    operation: "saved",
    key: "review",
    kind: "start",
  };
  const status = {
    submission: {
      status: "accepted",
      action: reference,
      assignment: reference,
    },
    owner: {
      state: "running",
      connected: true,
      transportConnected: true,
      skills: "serving",
      pid: 123,
      updatedAt: "2026-11-30T12:01:00Z",
      detail: null,
      resourceReads: 2,
      lastResourceReadAt: "2026-11-30T12:00:30Z",
    },
    provider: { state: "unknown", reason: "no-provider-health-signal" },
    observation: {
      state: "active",
      source: "host-snapshot",
      observedAt: "2026-11-30T12:00:59Z",
      lastChangedAt: "2026-11-30T12:00:00Z",
      turnId: "original-turn",
      terminalState: null,
      pendingApprovals: 0,
      inputNeeded: false,
    },
  };
  class SavedStatus extends NativeDelegation {
    override async invoke<T>(): Promise<T> {
      return status as T;
    }
  }
  const inspect = managedReviewTools(
    new SavedStatus("/unused", "/unused", {}),
  ).find((tool) => tool.declaration.name === "inspect_review")!;
  const result = await inspect.execute(
    { input: { action: reference } } as ProductToolInvocation,
    undefined as never,
  );
  assert.equal(result.output.type, "json");
  const value = (result.output as { value: any }).value;
  assert.equal(Object.hasOwn(value.owner, "connected"), false);
  assert.equal(Object.hasOwn(value.owner, "pid"), false);
  assert.equal(value.owner.transportConnected, true);
  assert.equal(value.owner.skills, "serving");
  assert.deepEqual(value.submission, status.submission);
  assert.deepEqual(value.provider, status.provider);
  assert.deepEqual(value.observation, status.observation);
});

test("model declarations give closed, complete reference schemas", () => {
  const tools = managedReviewTools(
    new NativeDelegation("/must/not/be/executed", "/unused", {}),
  );
  function closedObject(schema: any, optional: string[] = []) {
    assert.equal(schema.type, "object");
    assert.ok(schema.properties, "Provider must see named object fields");
    assert.deepEqual(
      [...schema.required].sort(),
      Object.keys(schema.properties).filter((key) => !optional.includes(key)).sort(),
    );
    assert.equal(schema.additionalProperties, false);
    for (const child of Object.values(schema.properties) as any[])
      if (child.type === "object") closedObject(child);
  }
  for (const tool of tools) {
    const schema = tool.declaration.inputSchema as any;
    closedObject(schema, tool.declaration.name === "wait_review" ? ["afterCursor", "checkpointAt"] : []);
    if (tool.declaration.name === "start_review") continue;
    const field =
      tool.declaration.name === "collect_review" ? "assignment" : "action";
    const reference = schema.properties[field];
    assert.deepEqual(reference.required, [
      "version",
      "operation",
      "key",
      "kind",
    ]);
    assert.deepEqual(reference.properties.version, {
      type: "number",
      enum: [1],
    });
    assert.deepEqual(reference.properties.operation, { type: "string" });
    assert.deepEqual(reference.properties.key, { type: "string" });
    assert.deepEqual(reference.properties.kind, {
      type: "string",
      enum: ["start"],
    });
  }
});

test("later inspection and collection retain local failure without replacing the accepted review", async () => {
  const assignment = {
    version: 1,
    operation: "saved",
    key: "review",
    kind: "start",
  };
  const localSettlement = {
    version: 1,
    reason: "configuration-failure",
    abortAcknowledgement: "timed-out",
    remoteOutcome: "unconfirmed",
    sessionReuse: "quarantined",
  };
  const terminal = {
    status: "terminal",
    assignment,
    session: "saved-session",
    chat: "saved-chat",
    turnId: "original-turn",
    localSettlement,
    turn: {
      id: "original-turn",
      state: "error",
      message: { text: "original", model: { id: "fable" } },
      responseParts: [{ kind: "markdown", content: "Useful partial review" }],
    },
  };
  const status = {
    submission: { status: "accepted", action: assignment, assignment },
    owner: {
      state: "stopped",
      pid: null,
      connected: false,
      transportConnected: false,
      skills: "unavailable",
    },
    provider: { state: "unknown", reason: "no-provider-health-signal" },
    observation: {
      state: "terminal",
      terminalState: "error",
      turnId: "original-turn",
      localSettlement,
    },
  };
  const calls: { verb: string; request: unknown }[] = [];
  class RetainedDelegation extends NativeDelegation {
    override async invoke<T>(verb: string, request: unknown): Promise<T> {
      calls.push({ verb, request });
      assert.ok(verb === "status" || verb === "result");
      return (verb === "status" ? status : terminal) as T;
    }
  }
  const tools = managedReviewTools(
    new RetainedDelegation("/unused", "/unused", {}),
  );
  for (const name of ["inspect_review", "collect_review"]) {
    const tool = tools.find((tool) => tool.declaration.name === name)!;
    const input =
      name === "inspect_review" ? { action: assignment } : { assignment };
    const call = { input, recordedInput: input } as ProductToolInvocation;
    const first = await tool.execute(call, undefined as never);
    const reopened = await tool.recover!({
      original: call,
      reference: { runId: "later", stepId: "reopen" },
      startedAt: 0,
      signal: new AbortController().signal,
    });
    assert.deepEqual(reopened, first);
    const value = (first.output as { value: any }).value;
    if (name === "inspect_review") {
      assert.deepEqual(value.submission.assignment, assignment);
      assert.deepEqual(value.observation.localSettlement, localSettlement);
      assert.deepEqual(value.provider, status.provider);
    } else assert.deepEqual(value, terminal);
  }
  assert.deepEqual(calls, [
    { verb: "status", request: { action: assignment } },
    { verb: "status", request: { action: assignment } },
    { verb: "result", request: { assignment } },
    { verb: "result", request: { assignment } },
  ]);
});

test("collection preserves submission refusals and uncertainty learned by reconciliation", async () => {
  const reference = {
    version: 1 as const,
    operation: "saved",
    key: "review",
    kind: "start" as const,
  };
  for (const submission of [
    { status: "not-dispatched", action: reference, reason: "Setup refused" },
    {
      status: "rejected",
      action: reference,
      code: "host-rejected",
      reason: "Turn refused",
    },
    { status: "not-recorded", action: reference },
    { status: "uncertain", action: reference, reason: "Not observed yet" },
  ]) {
    const calls: string[] = [];
    const unknown = {
      status: "unknown",
      reason: "No retained terminal result",
    };
    class ReconciledDelegation extends NativeDelegation {
      override async invoke<T>(verb: string): Promise<T> {
        calls.push(verb);
        return (verb === "result" ? unknown : submission) as T;
      }
    }
    const collect = managedReviewTools(
      new ReconciledDelegation("/unused", "/unused", {}),
    ).find((tool) => tool.declaration.name === "collect_review")!;
    const result = await collect.execute(
      { input: { assignment: reference } } as ProductToolInvocation,
      undefined as never,
    );
    assert.deepEqual(result.output, {
      type: "json",
      value: { ...unknown, submission },
    });
    assert.deepEqual(calls, ["result", "reconcile"]);
  }
});

test("reference tools preserve exact references and reject malformed input before native calls", async () => {
  const calls: { verb: string; request: unknown }[] = [];
  const reachedNative = new Error("Reached native boundary");
  class RecordingDelegation extends NativeDelegation {
    override async invoke<T>(verb: string, request: unknown): Promise<T> {
      calls.push({ verb, request });
      throw reachedNative;
    }
  }
  const tools = managedReviewTools(
    new RecordingDelegation("/must/not/be/executed", "/unused", {}),
  );
  const reference = {
    version: 1,
    operation: "original-operation",
    key: "review",
    kind: "start",
  };
  const call = (input: unknown) =>
    ({ input, recordedInput: input }) as ProductToolInvocation;
  for (const tool of tools.filter(
    (tool) => tool.declaration.name !== "start_review",
  )) {
    const collect = tool.declaration.name === "collect_review";
    const field = collect ? "assignment" : "action";
    const verb = collect
      ? "result"
      : tool.declaration.name === "inspect_review"
        ? "status"
        : tool.declaration.name === "wait_review"
        ? "wait"
        : "reconcile";
    for (const invalid of [
      {},
      null,
      { ...reference, version: 2 },
      { ...reference, kind: "follow-up" },
      { ...reference, operation: 123 },
      { ...reference, key: null },
      { ...reference, unexpected: true },
      ...Object.keys(reference).map((missing) =>
        Object.fromEntries(
          Object.entries(reference).filter(([key]) => key !== missing),
        ),
      ),
    ]) {
      await assert.rejects(
        tool.execute(call({ [field]: invalid }), undefined as never),
        ZodError,
      );
      assert.equal(calls.length, 0);
    }
    await assert.rejects(
      tool.execute(
        call({ [field]: reference, unexpected: true }),
        undefined as never,
      ),
      ZodError,
    );
    assert.equal(calls.length, 0);
    for (const execute of [
      () => tool.execute(call({ [field]: reference }), undefined as never),
      () =>
        tool.recover!({
          original: call({ [field]: reference }),
          reference: { runId: "observer", stepId: "recovery" },
          startedAt: 0,
          signal: new AbortController().signal,
        }),
    ]) {
      await assert.rejects(execute(), (error) => error === reachedNative);
      assert.deepEqual(calls.splice(0), [
        { verb, request: { [field]: reference } },
      ]);
    }
  }
});

test("reopening a recorded start reads its original result without restarting work or its service", async () => {
  const reference = {
    version: 1 as const,
    operation: "original-operation",
    key: "review",
    kind: "start" as const,
  };
  const original = {
    reference: { runId: "original-run", stepId: "original-step" },
    submissionId: "original-submission",
    callId: "original-call",
    recordedInput: { target: "work-fable", prompt: "Original review" },
  } as ProductToolInvocation;
  for (const submission of [
    { status: "accepted", action: reference, assignment: reference },
    { status: "uncertain", action: reference, reason: "No acknowledgement" },
    { status: "not-dispatched", action: reference, reason: "Admission paused" },
  ]) {
    const calls: string[] = [];
    class SavedStart extends NativeDelegation {
      override async invoke<T>(verb: string): Promise<T> {
        calls.push(verb);
        assert.equal(verb, "recover");
        return { review: submission } as T;
      }
    }
    const tool = managedReviewTools(new SavedStart("/unused", "/unused", {}, "/shared"))[0]!;
    const result = await tool.recover!({
      original,
      reference: { runId: "later-run", stepId: "later-step" },
      startedAt: 0,
      signal: new AbortController().signal,
    });
    assert.deepEqual(result.output, { type: "json", value: submission });
    assert.deepEqual(calls, ["recover"]);
  }
});

test("wait recovery uses the exact recorded input and host-owned signal configuration", async () => {
  const action = { version: 1 as const, operation: "saved", key: "review", kind: "start" as const };
  const recordedInput = { action, afterCursor: "opaque", checkpointAt: "2026-12-03T12:00:00Z" };
  const calls: { request: unknown; signal: AbortSignal | undefined }[] = [];
  class WaitDelegation extends NativeDelegation {
    override async invoke<T>(verb: string, request: unknown, signal?: AbortSignal): Promise<T> {
      assert.equal(verb, "wait");
      calls.push({ request, signal });
      return { version: 1, action, cursor: "next", notifications: [{ kind: "checkpoint", key: "k", data: null }], snapshot: null } as T;
    }
  }
  const tool = managedReviewTools(new WaitDelegation("/unused", "/unused", {}), {
    subscription: "reviewer", signals: [{ name: "ready", path: "/host/ready" }],
  }).find((entry) => entry.declaration.name === "wait_review")!;
  assert.match(tool.declaration.description!, /one standalone wait/);
  assert.match(tool.declaration.description!, /only after every call finishes/);
  const first = new AbortController().signal;
  const recovery = new AbortController().signal;
  const call = { input: recordedInput, recordedInput, signal: first } as ProductToolInvocation;
  const initial = await tool.execute(call, undefined as never);
  const resumed = await tool.recover!({ original: call, reference: { runId: "later", stepId: "wait" }, startedAt: 0, signal: recovery });
  assert.deepEqual(resumed, initial);
  const request = { ...recordedInput, subscription: "reviewer", signals: [{ name: "ready", path: "/host/ready" }] };
  assert.deepEqual(calls, [{ request, signal: first }, { request, signal: recovery }]);
  await assert.rejects(tool.execute({ ...call, recordedInput: { ...recordedInput, signals: [{ name: "bad", path: "/arbitrary" }] } }, undefined as never), ZodError);
});
