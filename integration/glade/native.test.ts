import assert from "node:assert/strict";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { test } from "node:test";
import type { ProductToolInvocation } from "@vercel/glade/products";
import {
  NativeDelegation,
  NativeProcessInterrupted,
  encodeRequest,
  originalCall,
} from "./native.ts";

test("bridge rejects lossy values before invoking the executable", async () => {
  const native = new NativeDelegation("/must/not/be/executed", "/unused", {});
  const cycle: Record<string, unknown> = {};
  cycle.self = cycle;
  const accessor = Object.defineProperty({}, "note", {
    enumerable: true,
    get() {
      throw new Error("Must not invoke getters");
    },
  });
  for (const value of [
    NaN,
    Infinity,
    -Infinity,
    -0,
    undefined,
    1.5,
    Number.MAX_SAFE_INTEGER + 1,
    1n,
    () => {},
    new Date(),
    new Map(),
    Symbol("x"),
    cycle,
    accessor,
    [, 1],
    { [Symbol("x")]: 1 },
    {
      toJSON() {
        return null;
      },
    },
    "\ud800",
  ]) {
    await assert.rejects(
      native.invoke("prepare", { original: { note: value } }),
      /Delegation request/,
    );
  }
  assert.equal(encodeRequest({ note: null }), '{"note":null}');
  assert.equal(encodeRequest({}), "{}");
  const input = {
    text: "Fable: café 🦊 — 東京",
    integers: [Number.MIN_SAFE_INTEGER, 0, Number.MAX_SAFE_INTEGER],
    flags: [true, false, null],
  };
  assert.deepEqual(JSON.parse(encodeRequest(input)), input);
});

test("failed spawn is an interruption only after the child closes", async () => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "delegation-spawn-"));
  try {
    const native = new NativeDelegation(path.join(root, "missing"), root, {});
    await assert.rejects(
      native.invoke("start", {}),
      (error) =>
        error instanceof NativeProcessInterrupted &&
        "spawnError" in error.interruption &&
        (error.interruption.spawnError as NodeJS.ErrnoException).code ===
          "ENOENT",
    );
  } finally {
    await fs.rm(root, { recursive: true, force: true });
  }
});

for (const verb of ["start", "launch"] as const) {
  for (const mode of ["signal", "domain", "protocol", "shape"] as const) {
    test(`${verb} ${mode}: only process interruption recovers the same action`, async () => {
      const root = await fs.mkdtemp(
        path.join(os.tmpdir(), "delegation-boundary-"),
      );
      try {
        const executable = path.join(root, "fixture.cjs");
        await fs.writeFile(
          executable,
          `#!/usr/bin/env node
const fs = require('node:fs')
const [verb, store, file] = process.argv.slice(3)
const request = JSON.parse(fs.readFileSync(file, 'utf8'))
fs.appendFileSync(store + '/calls.jsonl', JSON.stringify({ verb, request }) + '\\n')
if (verb === 'recover') {
  process.stdout.write(JSON.stringify({ neon: { status: 'uncertain', reason: 'saved', action: { version: 1, operation: 'saved', key: 'neon', kind: 'start' } } }))
} else if (${JSON.stringify(mode)} === 'signal') {
  process.kill(process.pid, 'SIGKILL')
} else if (${JSON.stringify(mode)} === 'domain') {
  process.stderr.write('operation identity or recorded input differs from journal')
  process.exit(2)
} else if (${JSON.stringify(mode)} === 'shape') {
  process.stdout.write('{}')
} else {
  process.stdout.write('invalid protocol output')
}
`,
          { mode: 0o700 },
        );
        const native = new NativeDelegation(executable, root, {});
        const call = {
          reference: { runId: "original-run", stepId: "original-step" },
          submissionId: "original-submission",
          callId: "original-call",
          recordedInput: { fable: "ownership", neon: "recovery" },
        } as ProductToolInvocation;
        const start = native
          .forCall(call)
          [verb]("neon", { target: "work-neon", prompt: "recovery" });
        if (mode === "signal") assert.equal((await start).status, "uncertain");
        else
          await assert.rejects(
            start,
            mode === "domain"
              ? /identity or recorded input differs/
              : mode === "shape"
                ? /returned an invalid response/
                : SyntaxError,
          );
        const calls = (
          await fs.readFile(path.join(root, "calls.jsonl"), "utf8")
        )
          .trim()
          .split("\n")
          .map((line) => JSON.parse(line));
        assert.deepEqual(
          calls.map((call) => call.verb),
          mode === "signal" ? [verb, "recover"] : [verb],
        );
        assert.deepEqual(calls[0].request.original, originalCall(call));
        if (mode === "signal")
          assert.deepEqual(calls[1].request, {
            original: originalCall(call),
            expectedStart: {
              key: "neon",
              request: {
                kind: "start",
                target: "work-neon",
                prompt: "recovery",
              },
            },
          });
      } finally {
        await fs.rm(root, { recursive: true, force: true });
      }
    });
  }
}

test("bridge preserves a multibyte review split between stdout chunks", async () => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "delegation-unicode-"));
  try {
    const executable = path.join(root, "fixture.cjs");
    await fs.writeFile(
      executable,
      `#!/usr/bin/env node
const value = { status: 'terminal', assignment: { version: 1, operation: 'saved', key: 'fable', kind: 'start' }, session: 'ahp-session:/saved', chat: 'ahp-chat:/saved', turnId: 'turn', turn: { id: 'turn', state: 'complete', message: { text: 'review', model: { id: 'fixture-fable' } }, responseParts: [{ kind: 'markdown', content: 'Fable: café 🦊 — 東京' }] } }
const bytes = Buffer.from(JSON.stringify(value))
const split = bytes.indexOf(Buffer.from('🦊')) + 1
process.stdout.write(bytes.subarray(0, split))
setTimeout(() => process.stdout.write(bytes.subarray(split)), 50)
`,
      { mode: 0o700 },
    );
    const native = new NativeDelegation(executable, root, {});
    const result = await native.invoke<{
      turn: { responseParts: { content: string }[] };
    }>("result", {});
    assert.equal(
      result.turn.responseParts[0]!.content,
      "Fable: café 🦊 — 東京",
    );
  } finally {
    await fs.rm(root, { recursive: true, force: true });
  }
});

for (const interruption of ["signal", "spawn"] as const) {
  test(
    `${interruption} fallback validates the attempted request against real native evidence`,
    {
      skip: !process.env.AGENT_DELEGATION_BINARY,
    },
    async () => {
      const root = await fs.mkdtemp(
        path.join(os.tmpdir(), "delegation-request-"),
      );
      try {
        const binary = process.env.AGENT_DELEGATION_BINARY!;
        const interrupted = path.join(
          root,
          interruption === "signal" ? "signal.sh" : "missing",
        );
        if (interruption === "signal")
          await fs.writeFile(interrupted, "#!/bin/sh\nkill -KILL $$\n", {
            mode: 0o700,
          });
        const call = {
          reference: { runId: "run", stepId: "step" },
          submissionId: "submission",
          callId: "call",
          recordedInput: { prompt: "saved prompt" },
        } as ProductToolInvocation;
        const native = new NativeDelegation(
          binary,
          path.join(root, "store"),
          {},
        );
        const actions = native.forCall(call);
        await actions.prepare(["neon"]);
        const saved = await actions.start("neon", {
          target: "work-neon",
          prompt: "saved prompt",
        });
        assert.equal(saved.status, "rejected");
        class InterruptedStart extends NativeDelegation {
          override invoke<T>(verb: string, request: unknown): Promise<T> {
            if (verb === "start")
              return new NativeDelegation(interrupted, this.store, {}).invoke(
                verb,
                request,
              );
            return super.invoke(verb, request);
          }
        }
        const closed = new InterruptedStart(binary, native.store, {}).forCall(
          call,
        );
        const mutable = { target: "work-neon", prompt: "saved prompt" };
        const reading = closed.start("neon", mutable);
        mutable.prompt = "mutated after invocation";
        mutable.target = "mutated target";
        assert.deepEqual(
          await reading,
          saved,
          "Fallback must use the exact snapshotted request",
        );
        for (const request of [
          { target: "work-neon", prompt: "different prompt" },
          { target: "different target", prompt: "saved prompt" },
        ])
          await assert.rejects(
            closed.start("neon", request),
            /action request differs at this address/,
          );
        assert.deepEqual(await native.recover(originalCall(call)), {
          neon: saved,
        });
      } finally {
        await fs.rm(root, { recursive: true, force: true });
      }
    },
  );
}

test("bridge validates every response shape and preserves valid turn fields", async () => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "delegation-shape-"));
  try {
    const executable = path.join(root, "fixture.cjs");
    await fs.writeFile(
      executable,
      `#!/usr/bin/env node
const fs = require('node:fs')
process.stdout.write(fs.readFileSync(process.argv[4] + '/reply.json'))
`,
      { mode: 0o700 },
    );
    const native = new NativeDelegation(executable, root, {});
    const reference = {
      version: 1,
      operation: "saved",
      key: "fable",
      kind: "start",
    };
    const accepted = {
      status: "accepted",
      action: reference,
      assignment: reference,
    };
    const status = {
      submission: accepted,
      owner: {
        state: "needs-recovery",
        connected: false,
        transportConnected: false,
        skills: "unavailable",
        pid: 123,
        updatedAt: "2026-11-30T00:00:00Z",
        detail: null,
        resourceReads: 1,
        lastResourceReadAt: "2026-11-30T00:00:00Z",
      },
      provider: { state: "unknown", reason: "no-provider-health-signal" },
      observation: {
        state: "unknown",
        source: "host-snapshot",
        observedAt: "2026-11-30T00:00:00Z",
        lastChangedAt: "2026-11-29T23:59:00Z",
        turnId: "turn",
        terminalState: null,
        pendingApprovals: null,
        inputNeeded: null,
      },
    };
    const setupFailure = {
      phase: "create-session",
      code: "managed-settings-timeout",
      rpcCode: -32603,
    };
    const valid = {
      status: "terminal",
      assignment: reference,
      session: "ahp-session:/saved",
      chat: "ahp-chat:/saved",
      turnId: "turn",
      turn: {
        id: "turn",
        state: "complete",
        message: {
          text: "review",
          model: { id: "fixture-fable", config: { thinkingLevel: "high" } },
          origin: { kind: "user" },
        },
        responseParts: [
          {
            kind: "markdown",
            content: "review",
            annotations: [{ note: "preserved" }],
          },
          {
            kind: "toolCall",
            content: {
              name: "example",
              result: ["preserved", { structured: true }],
            },
          },
        ],
        providerData: { extension: ["kept", 1.5] },
      },
    };
    const settlement = {
      version: 1,
      reason: "configuration-failure",
      abortAcknowledgement: "timed-out",
      remoteOutcome: "unconfirmed",
      sessionReuse: "quarantined",
    };
    const localError = {
      ...valid,
      localSettlement: settlement,
      turn: {
        ...valid.turn,
        state: "error",
        responseParts: [
          ...valid.turn.responseParts,
          {
            kind: "error",
            resumable: false,
            error: {
              errorType: "assistedApprovalInstructions",
              message: "Original configuration failure",
              _meta: { "vscode.copilot.localSettlement": settlement },
            },
          },
        ],
      },
    };
    const settledStatus = {
      ...status,
      observation: {
        ...status.observation,
        state: "terminal",
        terminalState: "error",
        localSettlement: settlement,
      },
    };
    const cases = [
      ...[
        { ...settlement, version: 2 },
        { ...settlement, remoteOutcome: "cancelled" },
        { ...settlement, sessionReuse: "safe" },
        { ...settlement, abortAcknowledgement: "unknown" },
        { ...settlement, reason: "quiet-turn" },
        { ...settlement, extra: "inferred" },
        { version: 1 },
      ].flatMap((localSettlement) => [
        { verb: "result", value: { ...localError, localSettlement } },
        {
          verb: "status",
          value: {
            ...settledStatus,
            observation: { ...settledStatus.observation, localSettlement },
          },
        },
      ]),
      { verb: "result", value: { ...valid, localSettlement: settlement } },
      {
        verb: "status",
        value: {
          ...settledStatus,
          observation: { ...settledStatus.observation, state: "active" },
        },
      },
      {
        verb: "status",
        value: {
          ...settledStatus,
          observation: {
            ...settledStatus.observation,
            terminalState: "cancelled",
          },
        },
      },
      ...[
        "prepare",
        "start",
        "launch",
        "recover",
        "reconcile",
        "result",
        "status",
      ].map((verb) => ({
        verb,
        value: {},
      })),
      {
        verb: "prepare",
        value: { operation: "saved", keys: ["fable", "fable"] },
      },
      { verb: "start", value: { status: "accepted", action: reference } },
      { verb: "launch", value: { status: "not-recorded" } },
      {
        verb: "recover",
        value: { neon: { status: "not-recorded", action: reference } },
      },
      {
        verb: "start",
        value: {
          status: "accepted",
          action: reference,
          assignment: { ...reference, key: "neon" },
        },
      },
      {
        verb: "recover",
        value: {
          neon: { status: "uncertain", action: reference, reason: "waiting" },
        },
      },
      {
        verb: "reconcile",
        value: {
          status: "rejected",
          action: reference,
          reason: "bad",
          code: "unknown-code",
        },
      },
      { verb: "result", value: { status: "unknown" } },
      {
        verb: "result",
        value: { ...valid, turn: { ...valid.turn, id: "another-turn" } },
      },
      {
        verb: "result",
        value: { ...valid, turn: { ...valid.turn, state: "active" } },
      },
      {
        verb: "result",
        value: { ...valid, turn: { ...valid.turn, responseParts: [{}] } },
      },
      ...[
        { ...status, owner: { ...status.owner, connected: "false" } },
        {
          ...status,
          owner: { ...status.owner, transportConnected: "false" },
        },
        { ...status, owner: { ...status.owner, transportConnected: true } },
        { ...status, owner: { ...status.owner, skills: "available" } },
        { ...status, owner: { ...status.owner, resourceReads: -1 } },
        { ...status, observation: { ...status.observation, inputNeeded: 0 } },
        {
          ...status,
          observation: { ...status.observation, pendingApprovals: -1 },
        },
        { ...status, provider: { state: "healthy", reason: "connected" } },
        {
          ...status,
          provider: { ...status.provider, available: true },
        },
        {
          ...status,
          provider: { state: "unknown", reason: "snapshot-is-active" },
        },
        {
          ...status,
          observation: { ...status.observation, source: "provider-health" },
        },
        {
          ...status,
          observation: { ...status.observation, observedAt: 123 },
        },
        {
          ...status,
          observation: { ...status.observation, lastChangedAt: {} },
        },
      ].map((value) => ({ verb: "status", value })),
      ...[
        { ...setupFailure, phase: "arbitrary-host-phase" },
        { ...setupFailure, code: "arbitrary-host-message" },
        { ...setupFailure, rpcCode: "-32603" },
        { ...setupFailure, detail: "private-host-diagnostic" },
        { phase: "admission", code: "host-refused", rpcCode: null },
        { phase: "create-session", code: "admission-paused", rpcCode: null },
        { phase: "admission", code: "admission-unavailable", rpcCode: -32603 },
      ].map((setupFailure) => ({
        verb: "status",
        value: { ...status, owner: { ...status.owner, setupFailure } },
      })),
    ];
    for (const { verb, value } of cases) {
      await fs.writeFile(path.join(root, "reply.json"), JSON.stringify(value));
      await assert.rejects(
        native.invoke(verb, {}),
        new RegExp(`Delegation ${verb} returned an invalid response`),
      );
    }
    await fs.writeFile(path.join(root, "reply.json"), JSON.stringify(valid));
    assert.deepEqual(await native.invoke("result", {}), valid);
    await fs.writeFile(path.join(root, "reply.json"), JSON.stringify(status));
    assert.deepEqual(await native.invoke("status", {}), status);
    // Null and absent projections are compatible with old/unsupported evidence.
    // Raw terminal metadata remains available even when native cannot project it.
    const unknownMetadata = structuredClone(localError);
    unknownMetadata.turn.responseParts.push({
      kind: "error",
      resumable: false,
      error: {
        errorType: "future",
        message: "Preserved",
        _meta: { "future.extension": { version: 9 } },
      },
    } as any);
    for (const value of [
      localError,
      { ...unknownMetadata, localSettlement: null },
    ]) {
      await fs.writeFile(path.join(root, "reply.json"), JSON.stringify(value));
      assert.deepEqual(await native.invoke("result", {}), value);
    }
    for (const localSettlement of [settlement, null]) {
      const value = {
        ...settledStatus,
        observation: { ...settledStatus.observation, localSettlement },
      };
      await fs.writeFile(path.join(root, "reply.json"), JSON.stringify(value));
      assert.deepEqual(await native.invoke("status", {}), value);
    }
    for (const code of ["admission-paused", "admission-unavailable"]) {
      const value = {
        ...status,
        owner: {
          ...status.owner,
          setupFailure: { phase: "admission", code, rpcCode: null },
        },
      };
      await fs.writeFile(path.join(root, "reply.json"), JSON.stringify(value));
      assert.deepEqual(await native.invoke("status", {}), value);
    }
    const diagnosed = { ...status, owner: { ...status.owner, setupFailure } };
    await fs.writeFile(
      path.join(root, "reply.json"),
      JSON.stringify(diagnosed),
    );
    assert.deepEqual(await native.invoke("status", {}), diagnosed);
    const rejected = {
      status: "rejected",
      action: reference,
      code: "host-rejected",
      reason: "The host rejected the exact original turn; no retry was sent.",
    };
    await fs.writeFile(path.join(root, "reply.json"), JSON.stringify(rejected));
    assert.deepEqual(await native.invoke("launch", {}), rejected);
    const expected = { status: "not-recorded", action: reference };
    await fs.writeFile(path.join(root, "reply.json"), JSON.stringify(expected));
    assert.deepEqual(await native.invoke("launch", {}), expected);
    await fs.writeFile(
      path.join(root, "reply.json"),
      JSON.stringify({ fable: expected }),
    );
    assert.deepEqual(await native.invoke("recover", {}), { fable: expected });
    for (const state of ["cancelled", "error"]) {
      const { responseParts: _parts, ...turn } = valid.turn;
      const withoutParts = { ...valid, turn: { ...turn, state } };
      await fs.writeFile(
        path.join(root, "reply.json"),
        JSON.stringify(withoutParts),
      );
      assert.deepEqual(await native.invoke("result", {}), withoutParts);
    }
  } finally {
    await fs.rm(root, { recursive: true, force: true });
  }
});

test("target routing ignores inherited property names", async () => {
  const configs: unknown[] = [];
  class RecordedRoute extends NativeDelegation {
    override async invoke<T>(_verb: string, request: unknown): Promise<T> {
      configs.push((request as { config: unknown }).config);
      return {} as T;
    }
  }
  const routes = Object.assign(Object.create({ inherited: "/unwanted" }), {
    saved: "/intended-route",
  });
  const native = new RecordedRoute("/unused", "/unused", routes);
  const call = {
    reference: { runId: "run", stepId: "step" },
    submissionId: "submission",
    callId: "call",
    recordedInput: {},
  } as ProductToolInvocation;
  for (const target of [
    "constructor",
    "toString",
    "__proto__",
    "inherited",
    "saved",
  ])
    await native.forCall(call).launch("review", { target, prompt: "review" });
  assert.deepEqual(configs, [null, null, null, null, "/intended-route"]);
});
