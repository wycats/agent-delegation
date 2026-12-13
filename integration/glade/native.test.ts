import assert from "node:assert/strict";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { after, mock, test } from "node:test";
import childProcess from "node:child_process";
import { syncBuiltinESMExports } from "node:module";
import type { ProductToolInvocation } from "@vercel/glade/products";
import {
  NativeDelegation,
  NativeProcessInterrupted,
  encodeRequest,
  originalCall,
} from "./native.ts";

// Launch test scripts with this test runner's Node executable. The bridge
// still owns the real child, pipes, exit handling and request-file lifetime;
// only registered fixture executables are adapted. Product spawn is unchanged.
const nodeFixtures = new Set<string>();
const fixtureChildren = new Set<childProcess.ChildProcess>();
const spawnProcess = childProcess.spawn;
mock.method(
  childProcess,
  "spawn",
  (command: string, args: string[], options: childProcess.SpawnOptions) => {
    if (!nodeFixtures.has(command)) return spawnProcess(command, args, options);
    const child = spawnProcess(process.execPath, [command, ...args], options);
    fixtureChildren.add(child);
    child.once("close", () => fixtureChildren.delete(child));
    return child;
  },
);
syncBuiltinESMExports();
after(() => {
  for (const child of fixtureChildren) child.kill("SIGTERM");
  mock.restoreAll();
  syncBuiltinESMExports();
});
async function writeNodeFixture(
  file: string,
  source: string,
  _options?: { mode: number },
) {
  await fs.writeFile(file, source.replace(/^#![^\n]*\n/, ""), { mode: 0o600 });
  nodeFixtures.add(file);
}

test("wait validates the response and cancels only its observer child", async () => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "delegation-wait-"));
  try {
    const executable = path.join(root, "fixture.cjs");
    await writeNodeFixture(executable, `
const fs = require('node:fs');
const [verb, store, file] = process.argv.slice(3);
const request = JSON.parse(fs.readFileSync(file, 'utf8'));
fs.writeFileSync(store + '/called', JSON.stringify({verb, request, parent: process.env.AGENT_DELEGATION_WAIT_PARENT, stdinIsDevice: fs.fstatSync(0).isCharacterDevice()}));
if (request.afterCursor === 'block') setInterval(() => {}, 1000);
else process.stdout.write(fs.readFileSync(store + '/response', 'utf8'));
`);
    const native = new NativeDelegation(executable, root, {});
    const action = { version: 1 as const, operation: "op", key: "review", kind: "start" as const };
    const request = { action, afterCursor: "prior" };
    const response = { version: 1, action, cursor: "next", notifications: [{ kind: "signal", key: "ready", data: null }], snapshot: null };
    await fs.writeFile(path.join(root, "response"), JSON.stringify(response));
    assert.deepEqual(await native.wait(request), response);
    assert.deepEqual(JSON.parse(await fs.readFile(path.join(root, "called"), "utf8")), { verb: "wait", request, parent: "1", stdinIsDevice: false });
    for (const invalid of [
      { ...response, action: { ...action, key: "other" } },
      { ...response, cursor: "" },
      { ...response, notifications: [] },
      { ...response, notifications: [{ kind: "tick", key: "x", data: null }] },
      { ...response, notifications: [{ kind: "signal", key: "x" }] },
      { ...response, snapshot: {} },
    ]) {
      await fs.writeFile(path.join(root, "response"), JSON.stringify(invalid));
      await assert.rejects(native.wait(request), /invalid response/);
    }
    const owner = childProcess.spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"]);
    try {
      const controller = new AbortController();
      const pending = native.wait({ action, afterCursor: "block" }, controller.signal);
      while (JSON.parse(await fs.readFile(path.join(root, "called"), "utf8")).request.afterCursor !== "block")
        await new Promise((resolve) => setTimeout(resolve, 10));
      controller.abort();
      await assert.rejects(pending, (error: any) => error.name === "AbortError");
      assert.equal(owner.exitCode, null);
      assert.equal(owner.signalCode, null);
      await assert.rejects(native.invoke("launch", {}, new AbortController().signal), /only for wait/);
    } finally { owner.kill(); }
  } finally { await fs.rm(root, { recursive: true, force: true }); }
});

test("real wait observer releases its subscription when only its parent dies", {
  skip: !process.env.AGENT_DELEGATION_BINARY,
  timeout: 15000,
}, async () => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "delegation-parent-death-"));
  let parent: childProcess.ChildProcess | undefined;
  let observerPid: number | undefined;
  try {
    const binary = process.env.AGENT_DELEGATION_BINARY!;
    const native = new NativeDelegation(binary, path.join(root, "store"), {});
    const call = {
      reference: { runId: "run", stepId: "wait" }, submissionId: "submission",
      callId: "call", recordedInput: { prompt: "review" },
    } as ProductToolInvocation;
    const actions = native.forCall(call);
    await actions.prepare(["review"]);
    const submission = await actions.start("review", { target: "unknown", prompt: "review" });
    assert.equal(submission.status, "rejected");
    const signalPath = path.join(root, "handoff");
    const initial = await native.wait({ action: submission.action, signals: [{ name: "handoff", path: signalPath }] });
    const request = { action: submission.action, afterCursor: initial.cursor, signals: [{ name: "handoff", path: signalPath }] };
    const pidFile = path.join(root, "observer-pid");
    const source = `
import childProcess from 'node:child_process';
import { syncBuiltinESMExports } from 'node:module';
import fs from 'node:fs';
const originalSpawn = childProcess.spawn;
childProcess.spawn = (...args) => { const child = originalSpawn(...args); fs.writeFileSync(process.argv[4], String(child.pid)); return child; };
syncBuiltinESMExports();
const { NativeDelegation } = await import(process.argv[5]);
await new NativeDelegation(process.argv[1], process.argv[2], {}).wait(JSON.parse(process.argv[3]));
`;
    parent = spawnProcess(process.execPath, ["--input-type=module", "-e", source, binary, native.store, JSON.stringify(request), pidFile, new URL("./native.ts", import.meta.url).href], { stdio: "ignore" });
    const directory = path.join(native.store, submission.action.operation);
    const deadline = Date.now() + 5000;
    for (;;) {
      if (parent.exitCode !== null || parent.signalCode !== null) throw new Error("wait parent exited before it acquired the subscription");
      const names = await fs.readdir(directory);
      const saved = names.find((name) => name.startsWith("wait-") && name.endsWith(".json"));
      if (saved) {
        const outbox = JSON.parse(await fs.readFile(path.join(directory, saved), "utf8"));
        if (outbox.acknowledged === outbox.sequence && outbox.pending.length === 0) break;
      }
      if (Date.now() >= deadline) throw new Error("wait parent did not acknowledge its cursor");
      await new Promise((resolve) => setTimeout(resolve, 20));
    }
    observerPid = Number(await fs.readFile(pidFile, "utf8"));
    const closed = new Promise<void>((resolve) => parent!.once("close", () => resolve()));
    parent.kill("SIGKILL");
    await closed;
    await fs.writeFile(signalPath, "handoff");
    // Recovery is one production call; the observer absorbs its own EOF race.
    const result = await native.wait(request, AbortSignal.timeout(7000));
    assert.ok(result.notifications.some((notification) => notification.kind === "signal"));
  } finally {
    parent?.kill("SIGKILL");
    if (observerPid) { try { process.kill(observerPid, "SIGKILL"); } catch {} }
    await fs.rm(root, { recursive: true, force: true });
  }
});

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
        await writeNodeFixture(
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
    await writeNodeFixture(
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
          await writeNodeFixture(interrupted, "process.kill(process.pid, 'SIGKILL');\n", {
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
    await writeNodeFixture(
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
        { ...status, observation: { ...status.observation, attentionDigest: 42 } },
        { ...status, observation: { ...status.observation, attentionDigest: "" } },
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

test("bridge reaches only author operations and joins a shared runtime only on a start", async () => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "delegation-author-"));
  try {
    const executable = path.join(root, "fixture.cjs");
    await writeNodeFixture(
      executable,
      `#!/usr/bin/env node
const fs = require('node:fs')
const [, , namespace, verb, store, request] = process.argv
fs.appendFileSync(store + '/calls.jsonl', JSON.stringify({ namespace, verb, request: JSON.parse(fs.readFileSync(request, 'utf8')) }) + '\\n')
process.stdout.write(fs.readFileSync(store + '/reply-' + verb + '.json'))
`,
      { mode: 0o700 },
    );
    const reference = {
      version: 1,
      operation: "saved",
      key: "review",
      kind: "start",
    };
    const accepted = {
      status: "accepted",
      action: reference,
      assignment: reference,
    };
    await fs.writeFile(
      path.join(root, "reply-prepare.json"),
      JSON.stringify({ operation: "saved", keys: ["review"] }),
    );
    for (const verb of ["launch", "reconcile"])
      await fs.writeFile(
        path.join(root, `reply-${verb}.json`),
        JSON.stringify(accepted),
      );
    await fs.writeFile(
      path.join(root, "reply-result.json"),
      JSON.stringify({ status: "unknown", reason: "No retained terminal result." }),
    );
    const native = new NativeDelegation(executable, root, {}, "/shared/control");
    // The coordinator's operations and the detached workers are not here.
    for (const verb of [
      "service",
      "owner",
      "enroll",
      "checkpoint",
      "switch",
      "admission",
      "",
    ])
      await assert.rejects(
        native.invoke(verb, {}),
        /is not an author operation/,
      );
    const call = {
      reference: { runId: "run", stepId: "step" },
      submissionId: "submission",
      callId: "call",
      recordedInput: { target: "work-fable", prompt: "Review" },
    } as unknown as ProductToolInvocation;
    const review = native.forCall(call);
    await review.prepare(["review"]);
    await review.launch("review", { target: "work-fable", prompt: "Review" });
    await native.reconcile(reference as any);
    await native.result(reference as any);
    const calls = (await fs.readFile(path.join(root, "calls.jsonl"), "utf8"))
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line));
    assert.deepEqual(
      calls.map(({ namespace, verb }) => [namespace, verb]),
      [
        ["action", "prepare"],
        ["action", "launch"],
        ["action", "reconcile"],
        ["action", "result"],
      ],
    );
    // Only the first use of a start names the shared control. A read never does.
    assert.equal(calls[0].request.sharedControl, "/shared/control");
    for (const { request } of calls.slice(1))
      assert.equal(Object.hasOwn(request, "sharedControl"), false);
    // A caller without a shared runtime sends exactly the earlier request.
    await fs.rm(path.join(root, "calls.jsonl"));
    await new NativeDelegation(executable, root, {}).forCall(call).prepare(["review"]);
    const [legacy] = (await fs.readFile(path.join(root, "calls.jsonl"), "utf8"))
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line));
    assert.deepEqual(Object.keys(legacy.request).sort(), ["keys", "original"]);
  } finally {
    await fs.rm(root, { recursive: true, force: true });
  }
});

test("bridge accepts only the explicit recovery and saved-evidence variants", async () => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), "delegation-evidence-"));
  try {
    const executable = path.join(root, "fixture.cjs");
    await writeNodeFixture(
      executable,
      `#!/usr/bin/env node
const fs = require('node:fs')
process.stdout.write(fs.readFileSync(process.argv[4] + '/reply.json'))
`,
      { mode: 0o700 },
    );
    const native = new NativeDelegation(executable, root, {});
    const reply = (value: unknown) =>
      fs.writeFile(path.join(root, "reply.json"), JSON.stringify(value));
    const reference = {
      version: 1,
      operation: "saved",
      key: "review",
      kind: "start",
    };
    const accepted = {
      status: "accepted",
      action: reference,
      assignment: reference,
    };
    const relation = {
      replayTurnId: "replay-7",
      provenance: { kind: "root-event", eventId: "replay-7" },
      terminalEvidence: "unconfirmed",
      replayState: "cancelled",
    };
    const status = {
      submission: accepted,
      owner: {
        state: "running",
        connected: true,
        transportConnected: true,
        skills: "serving",
        pid: 123,
        updatedAt: "2026-12-01T00:00:00Z",
        detail: null,
        resourceReads: 4,
        lastResourceReadAt: "2026-12-01T00:00:00Z",
        service: {
          generation: 2,
          startedAt: "2026-12-01T00:00:00Z",
          readyAt: "2026-12-01T00:00:01Z",
          pluginBaseline: "original",
        },
        recovery: { at: "2026-12-01T00:00:01Z", outcome: "restored" },
        bindingGeneration: 3,
      },
      provider: { state: "unknown", reason: "no-provider-health-signal" },
      observation: {
        state: "active",
        source: "host-snapshot",
        observedAt: "2026-12-01T00:00:02Z",
        lastChangedAt: "2026-12-01T00:00:02Z",
        turnId: "accepted-turn",
        terminalState: null,
        pendingApprovals: 0,
        inputNeeded: false,
        acceptedTurn: { ...relation, source: "saved-chat", status: "match" },
      },
    };
    const { service: previousService, ...ownerWithoutService } = status.owner;
    const replayTurn = {
      id: "replay-7",
      state: "cancelled",
      message: { text: "Review", model: { id: "fixture" } },
      responseParts: [{ kind: "markdown", content: "partial answer" }],
      providerOwned: { synthetic: [1, 2] },
    };
    const unknown = {
      status: "unknown",
      reason:
        "The accepted turn is identified in saved history, but the host recorded no terminal evidence for it.",
      savedReplay: { ...relation, turn: replayTurn },
    };
    const terminal = {
      status: "terminal",
      assignment: reference,
      session: "ahp-session:/saved",
      chat: "ahp-chat:/saved",
      turnId: "accepted-turn",
      localSettlement: null,
      turn: {
        id: "accepted-turn",
        state: "complete",
        message: { text: "Review", model: { id: "fixture" } },
        responseParts: [{ kind: "markdown", content: "the review" }],
      },
      evidence: {
        ...relation,
        terminalEvidence: "recorded-accepted-terminal",
        source: "recorded-accepted-terminal",
        digest: "a".repeat(64),
      },
    };
    const reconciled = {
      ...accepted,
      observed: {
        binding: { shared: true, generation: 3 },
        acceptedTurn: "recorded-terminal",
      },
    };

    // Each variant arrives unchanged: no field is stripped or reinterpreted.
    for (const [verb, value] of [
      ["status", status],
      ["status", { ...status, observation: { ...status.observation, attentionDigest: null } }],
      ["status", { ...status, observation: { ...status.observation, attentionDigest: "digest" } }],
      ["result", unknown],
      ["result", terminal],
      ["reconcile", reconciled],
      [
        "reconcile",
        {
          ...accepted,
          observed: { binding: { shared: false }, acceptedTurn: "match" },
        },
      ],
      [
        "reconcile",
        {
          status: "uncertain",
          action: reference,
          reason: "Acceptance has not been established.",
          observed: {
            binding: { shared: true, generation: 1 },
            acceptedTurn: null,
          },
        },
      ],
      [
        "status",
        {
          ...status,
          owner: {
            ...status.owner,
            state: "needs-recovery",
            connected: false,
            transportConnected: false,
            skills: "unavailable",
            service: { ...status.owner.service, readyAt: null },
            recovery: {
              at: "2026-12-01T00:00:03Z",
              outcome: "terminal-unconfirmed",
            },
          },
        },
      ],
      ...[undefined, previousService].map((service) => [
        "status",
        {
          ...status,
          owner: {
            ...ownerWithoutService,
            pid: 9876,
            connected: false,
            transportConnected: false,
            skills: "unavailable",
            ...(service ? { service } : {}),
            recovery: { at: "2026-12-01T00:00:03Z", outcome: "checking" },
          },
          observation: { ...status.observation, state: "unknown" },
        },
      ] as const),
    ] as const) {
      await reply(value);
      assert.deepEqual(await native.invoke(verb, {}), value);
    }
    // The saved replay keeps its own ID; the result keeps the accepted one.
    assert.notEqual(unknown.savedReplay.turn.id, terminal.turnId);
    assert.equal(terminal.turn.id, terminal.turnId);
    assert.equal(terminal.turn.state, "complete");
    assert.equal(terminal.evidence.replayState, "cancelled");

    const invalid: [string, unknown][] = [
      // A replayed turn is never a result, whatever state it shows.
      ["result", { ...terminal, turn: { ...terminal.turn, id: "replay-7" } }],
      ["result", { ...terminal, savedReplay: unknown.savedReplay }],
      ["result", { ...unknown, turn: replayTurn }],
      [
        "result",
        {
          ...unknown,
          savedReplay: {
            ...unknown.savedReplay,
            terminalEvidence: "recorded-accepted-terminal",
          },
        },
      ],
      [
        "result",
        {
          ...unknown,
          savedReplay: {
            ...unknown.savedReplay,
            turn: { ...replayTurn, id: "accepted-turn" },
          },
        },
      ],
      ["result", { ...unknown, savedReplay: { ...relation } }],
      [
        "result",
        {
          ...terminal,
          evidence: { ...terminal.evidence, terminalEvidence: "unconfirmed" },
        },
      ],
      [
        "result",
        { ...terminal, evidence: { ...terminal.evidence, source: "replay" } },
      ],
      ["result", { ...terminal, evidence: { ...terminal.evidence, digest: "" } }],
      [
        "result",
        {
          ...terminal,
          evidence: { ...terminal.evidence, inferredFrom: "prompt" },
        },
      ],
      // Provenance is one of the two durable boundaries a managed action has.
      ...[
        { kind: "child-event", eventId: "e", parentChat: "c", spawnToolCallId: "t" },
        { kind: "root-event" },
        { kind: "root-event", eventId: "" },
        { kind: "root-event", eventId: "another-event" },
        { kind: "direct", eventId: "replay-7" },
        { kind: "prompt-equality" },
      ].flatMap((provenance): [string, unknown][] => [
        [
          "result",
          { ...unknown, savedReplay: { ...unknown.savedReplay, provenance } },
        ],
        [
          "status",
          {
            ...status,
            observation: {
              ...status.observation,
              acceptedTurn: { ...status.observation.acceptedTurn, provenance },
            },
          },
        ],
      ]),
      [
        "status",
        {
          ...status,
          observation: {
            ...status.observation,
            acceptedTurn: {
              ...status.observation.acceptedTurn,
              status: "ambiguous",
            },
          },
        },
      ],
      ...[
        { ...status.owner.service, generation: 0 },
        { ...status.owner.service, pluginBaseline: "assumed" },
        { ...status.owner.service, clientSeq: 2 },
        { generation: 2 },
      ].map((service): [string, unknown] => [
        "status",
        { ...status, owner: { ...status.owner, service } },
      ]),
      ...[
        { at: "2026-12-01T00:00:01Z", outcome: "retried" },
        { at: "2026-12-01T00:00:01Z", outcome: "restored", resent: true },
        { outcome: "restored" },
      ].map((recovery): [string, unknown] => [
        "status",
        { ...status, owner: { ...status.owner, recovery } },
      ]),
      ["status", { ...status, owner: { ...status.owner, bindingGeneration: 0 } }],
      // Provenance belongs to an observation's own response.
      ["status", { ...status, submission: reconciled }],
      ["launch", reconciled],
      ["start", reconciled],
      ["recover", { review: reconciled }],
      ...[
        { binding: { shared: true }, acceptedTurn: "direct" },
        { binding: { shared: false, generation: 2 }, acceptedTurn: "direct" },
        { binding: { shared: true, generation: 0 }, acceptedTurn: "direct" },
        { binding: { shared: true, generation: 3 }, acceptedTurn: "resent" },
        { binding: { shared: true, generation: 3 } },
        {
          binding: { shared: true, generation: 3 },
          acceptedTurn: "direct",
          service: "restarted",
        },
      ].map((observed): [string, unknown] => [
        "reconcile",
        { ...accepted, observed },
      ]),
    ];
    for (const [verb, value] of invalid) {
      await reply(value);
      await assert.rejects(
        native.invoke(verb, {}),
        /returned an invalid response/,
        `${verb}: ${JSON.stringify(value)}`,
      );
    }
  } finally {
    await fs.rm(root, { recursive: true, force: true });
  }
});
