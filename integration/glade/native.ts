import { spawn } from "node:child_process";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import type {
  ProductToolInvocation,
  ProductToolRecovery,
} from "@vercel/glade/products";

export type Original = ProductToolRecovery["original"];
export interface ActionRef {
  version: 1;
  operation: string;
  key: string;
  kind: "start";
}
export type Submission =
  | { status: "accepted"; action: ActionRef; assignment: ActionRef }
  | { status: "uncertain"; action: ActionRef; reason: string }
  | { status: "not-dispatched"; action: ActionRef; reason: string }
  | {
      status: "rejected";
      action: ActionRef;
      code: "unsupported-capability" | "invalid-route" | "host-rejected";
      reason: string;
    }
  | { status: "not-recorded"; action: ActionRef };
export type Recoveries = Record<string, Submission>;
export interface SetupFailure {
  phase: "create-session" | "verify-session" | "load-skills" | "admission";
  code:
    | "host-refused"
    | "managed-settings-timeout"
    | "client-timeout"
    | "disconnected"
    | "invalid-response"
    | "invalid-binding"
    | "required-skills-unavailable"
    | "approval-policy-unavailable"
    | "admission-paused"
    | "admission-unavailable";
  rpcCode: number | null;
}
/** A host-local failure closes this turn without confirming remote cancellation. */
export interface LocalSettlement {
  version: 1;
  reason: "configuration-failure";
  abortAcknowledgement: "received" | "timed-out" | "failed";
  remoteOutcome: "unconfirmed";
  sessionReuse: "quarantined";
}
export interface AssignmentStatus {
  submission: Submission;
  owner: {
    state: "running" | "stopped" | "needs-recovery" | "not-managed";
    /** Native compatibility alias for transportConnected, not provider health. */
    connected: boolean;
    transportConnected: boolean;
    skills: "serving" | "not-required" | "unavailable";
    pid: number | null;
    updatedAt: string | null;
    detail: string | null;
    resourceReads: number;
    lastResourceReadAt: string | null;
    setupFailure?: SetupFailure | null;
  };
  provider: {
    state: "unknown";
    reason: "no-provider-health-signal";
  };
  observation: {
    state: "active" | "terminal" | "unknown";
    source: "host-snapshot" | "retained-result" | null;
    observedAt: string | null;
    lastChangedAt: string | null;
    turnId: string | null;
    terminalState: "complete" | "error" | "cancelled" | null;
    pendingApprovals: number | null;
    inputNeeded: boolean | null;
    /** Absent on older clients; null when no supported evidence was reported. */
    localSettlement?: LocalSettlement | null;
  };
}
interface ExpectedStart {
  key: string;
  request: { kind: "start"; target: string; prompt: string };
}
export interface TerminalResult {
  status: "terminal";
  assignment: ActionRef;
  session: string;
  chat: string;
  turnId: string;
  localSettlement?: LocalSettlement | null;
  turn: {
    id: string;
    state: string;
    message: {
      text: string;
      model: { id: string; config?: Record<string, unknown> };
    };
    responseParts?: { kind: string; [field: string]: unknown }[];
  };
}

/** Validate the wire contract without stripping fields from retained turn data. */
function validateResponse(verb: string, value: unknown): void {
  const invalid = (detail: string): never => {
    throw new Error(
      `Delegation ${verb} returned an invalid response: ${detail}`,
    );
  };
  const object = (value: unknown, field: string): Record<string, unknown> => {
    if (typeof value !== "object" || value === null || Array.isArray(value))
      invalid(`${field} must be an object`);
    return value as Record<string, unknown>;
  };
  const text = (value: unknown, field: string, nonempty = true): string => {
    if (typeof value !== "string" || (nonempty && value.length === 0))
      invalid(`${field} must be ${nonempty ? "a nonempty" : "a"} string`);
    return value as string;
  };
  const reference = (value: unknown, field: string): ActionRef => {
    const ref = object(value, field);
    if (ref.version !== 1 || ref.kind !== "start")
      invalid(`${field} has an unsupported version or kind`);
    text(ref.operation, `${field}.operation`);
    text(ref.key, `${field}.key`);
    return ref as unknown as ActionRef;
  };
  const sameReference = (a: ActionRef, b: ActionRef): boolean =>
    a.version === b.version &&
    a.kind === b.kind &&
    a.operation === b.operation &&
    a.key === b.key;
  const submission = (value: unknown, field: string): void => {
    const saved = object(value, field);
    switch (saved.status) {
      case "not-recorded":
        reference(saved.action, `${field}.action`);
        return;
      case "accepted": {
        const action = reference(saved.action, `${field}.action`);
        const assignment = reference(saved.assignment, `${field}.assignment`);
        if (!sameReference(action, assignment))
          invalid(`${field} action and assignment differ`);
        return;
      }
      case "uncertain":
      case "not-dispatched":
      case "rejected":
        reference(saved.action, `${field}.action`);
        text(saved.reason, `${field}.reason`);
        if (
          saved.status === "rejected" &&
          saved.code !== "unsupported-capability" &&
          saved.code !== "invalid-route" &&
          saved.code !== "host-rejected"
        )
          invalid(`${field}.code is unsupported`);
        return;
      default:
        invalid(`${field}.status is unsupported`);
    }
  };
  // Native owns projection from raw ErrorInfo metadata. Validate that projection
  // here without reinterpreting, normalizing or discarding the retained turn.
  const localSettlement = (value: unknown, field: string): boolean => {
    if (value === undefined || value === null) return false;
    const settlement = object(value, field);
    const keys = [
      "version",
      "reason",
      "abortAcknowledgement",
      "remoteOutcome",
      "sessionReuse",
    ];
    if (
      Object.keys(settlement).length !== keys.length ||
      Object.keys(settlement).some((key) => !keys.includes(key)) ||
      settlement.version !== 1 ||
      settlement.reason !== "configuration-failure" ||
      !["received", "timed-out", "failed"].includes(
        settlement.abortAcknowledgement as string,
      ) ||
      settlement.remoteOutcome !== "unconfirmed" ||
      settlement.sessionReuse !== "quarantined"
    )
      invalid(`${field} contains unsupported settlement evidence`);
    return true;
  };
  const response = object(value, "response");
  switch (verb) {
    case "prepare": {
      text(response.operation, "response.operation");
      if (!Array.isArray(response.keys) || response.keys.length === 0)
        invalid("response.keys must be a nonempty array");
      const keys = response.keys as unknown[];
      keys.forEach((key) => text(key, "response.keys entry"));
      if (new Set(keys).size !== keys.length)
        invalid("response.keys contains duplicates");
      return;
    }
    case "start":
    case "launch":
    case "reconcile":
      submission(response, "response");
      return;
    case "status": {
      submission(response.submission, "response.submission");
      const owner = object(response.owner, "response.owner");
      if (
        !["running", "stopped", "needs-recovery", "not-managed"].includes(
          owner.state as string,
        )
      )
        invalid("response.owner.state is unsupported");
      if (typeof owner.connected !== "boolean")
        invalid("response.owner.connected must be boolean");
      if (typeof owner.transportConnected !== "boolean")
        invalid("response.owner.transportConnected must be boolean");
      if (owner.connected !== owner.transportConnected)
        invalid("response.owner.connected differs from transportConnected");
      if (
        !["serving", "not-required", "unavailable"].includes(
          owner.skills as string,
        )
      )
        invalid("response.owner.skills is unsupported");
      if (
        owner.pid !== null &&
        (!Number.isSafeInteger(owner.pid) || (owner.pid as number) < 1)
      )
        invalid("response.owner.pid is invalid");
      if (
        !Number.isSafeInteger(owner.resourceReads) ||
        (owner.resourceReads as number) < 0
      )
        invalid("response.owner.resourceReads is invalid");
      for (const key of ["updatedAt", "detail", "lastResourceReadAt"])
        if (owner[key] !== null) text(owner[key], "response.owner." + key);
      if (owner.setupFailure !== undefined && owner.setupFailure !== null) {
        const failure = object(
          owner.setupFailure,
          "response.owner.setupFailure",
        );
        if (
          Object.keys(failure).some(
            (key) => !["phase", "code", "rpcCode"].includes(key),
          )
        )
          invalid("response.owner.setupFailure contains unsupported fields");
        if (
          ![
            "create-session",
            "verify-session",
            "load-skills",
            "admission",
          ].includes(failure.phase as string)
        )
          invalid("response.owner.setupFailure.phase is unsupported");
        if (
          ![
            "host-refused",
            "managed-settings-timeout",
            "client-timeout",
            "disconnected",
            "invalid-response",
            "invalid-binding",
            "required-skills-unavailable",
            "approval-policy-unavailable",
            "admission-paused",
            "admission-unavailable",
          ].includes(failure.code as string)
        )
          invalid("response.owner.setupFailure.code is unsupported");
        if (failure.rpcCode !== null && !Number.isSafeInteger(failure.rpcCode))
          invalid("response.owner.setupFailure.rpcCode is invalid");
        const admission = [
          "admission-paused",
          "admission-unavailable",
        ].includes(failure.code as string);
        if (
          admission !== (failure.phase === "admission") ||
          (admission && failure.rpcCode !== null)
        )
          invalid(
            "response.owner.setupFailure has inconsistent admission evidence",
          );
      }
      const provider = object(response.provider, "response.provider");
      if (
        Object.keys(provider).some(
          (key) => !["state", "reason"].includes(key),
        ) ||
        provider.state !== "unknown" ||
        provider.reason !== "no-provider-health-signal"
      )
        invalid("response.provider has an unsupported health claim");
      const observation = object(response.observation, "response.observation");
      if (
        observation.source !== null &&
        !["host-snapshot", "retained-result"].includes(
          observation.source as string,
        )
      )
        invalid("response.observation.source is unsupported");
      for (const key of ["observedAt", "lastChangedAt"])
        if (observation[key] !== null)
          text(observation[key], "response.observation." + key);
      if (
        observation.pendingApprovals !== null &&
        (!Number.isSafeInteger(observation.pendingApprovals) ||
          (observation.pendingApprovals as number) < 0)
      )
        invalid("response.observation.pendingApprovals is invalid");
      if (
        observation.inputNeeded !== null &&
        typeof observation.inputNeeded !== "boolean"
      )
        invalid("response.observation.inputNeeded is invalid");
      if (
        !["active", "terminal", "unknown"].includes(observation.state as string)
      )
        invalid("response.observation.state is unsupported");
      if (observation.turnId !== null)
        text(observation.turnId, "response.observation.turnId");
      if (
        observation.terminalState !== null &&
        !["complete", "error", "cancelled"].includes(
          observation.terminalState as string,
        )
      )
        invalid("response.observation.terminalState is unsupported");
      if (
        localSettlement(
          observation.localSettlement,
          "response.observation.localSettlement",
        ) &&
        (observation.state !== "terminal" ||
          observation.terminalState !== "error")
      )
        invalid(
          "response.observation.localSettlement requires a terminal error",
        );
      return;
    }
    case "recover": {
      const entries = Object.entries(response);
      if (entries.length === 0)
        invalid("response must contain expected actions");
      for (const [key, value] of entries) {
        text(key, "recovery key");
        submission(value, `response.${key}`);
        const saved = value as Record<string, unknown>;
        if ((saved.action as ActionRef).key !== key)
          invalid(`response.${key}.action has a different key`);
      }
      return;
    }
    case "result": {
      if (response.status === "unknown") {
        text(response.reason, "response.reason");
        return;
      }
      if (response.status !== "terminal")
        invalid("response.status must be terminal or unknown");
      reference(response.assignment, "response.assignment");
      text(response.session, "response.session");
      text(response.chat, "response.chat");
      const turnId = text(response.turnId, "response.turnId");
      const turn = object(response.turn, "response.turn");
      if (text(turn.id, "response.turn.id") !== turnId)
        invalid("response.turn.id differs from turnId");
      if (!["complete", "error", "cancelled"].includes(turn.state as string))
        invalid("response.turn.state is not terminal");
      if (
        localSettlement(response.localSettlement, "response.localSettlement") &&
        turn.state !== "error"
      )
        invalid("response.localSettlement requires a terminal error");
      const message = object(turn.message, "response.turn.message");
      text(message.text, "response.turn.message.text", false);
      const model = object(message.model, "response.turn.message.model");
      text(model.id, "response.turn.message.model.id");
      if (model.config !== undefined)
        object(model.config, "response.turn.message.model.config");
      if (
        turn.responseParts !== undefined &&
        !Array.isArray(turn.responseParts)
      )
        invalid("response.turn.responseParts must be an array");
      for (const part of (turn.responseParts ?? []) as unknown[]) {
        const content = object(part, "response part");
        text(content.kind, "response part.kind");
        if (content.kind === "markdown")
          text(content.content, "markdown part.content", false);
      }
      return;
    }
    default:
      invalid("unknown native verb");
  }
}

/** The CLI child closed without an outcome; a managed worker may still be active. */
export class NativeProcessInterrupted extends Error {
  readonly verb: string;
  readonly interruption: { signal: NodeJS.Signals } | { spawnError: Error };
  constructor(
    verb: string,
    interruption: { signal: NodeJS.Signals } | { spawnError: Error },
  ) {
    super(
      `Delegation ${verb} interrupted: ${"signal" in interruption ? interruption.signal : interruption.spawnError.message}`,
    );
    this.verb = verb;
    this.interruption = interruption;
  }
}

/** The host owns this private store and authorizes access to its references. */
export class NativeDelegation {
  readonly binary: string;
  readonly store: string;
  private readonly targets: Readonly<Record<string, string>>;

  constructor(
    binary: string,
    store: string,
    targets: Readonly<Record<string, string>>,
  ) {
    this.binary = binary;
    this.store = store;
    this.targets = targets;
  }

  async invoke<T>(verb: string, request: unknown): Promise<T> {
    const encoded = encodeRequest(request);
    const directory = await fs.mkdtemp(
      path.join(os.tmpdir(), "delegation-call-"),
    );
    try {
      const file = path.join(directory, "request.json");
      await fs.writeFile(file, encoded, { mode: 0o600 });
      // No cancellation signal is attached to the dispatch owner. Closing a
      // Glade observer must not become an implicit remote cancellation.
      const child = spawn(this.binary, ["action", verb, this.store, file], {
        stdio: ["ignore", "pipe", "pipe"],
      });
      let stdout = "";
      let stderr = "";
      child.stdout.setEncoding("utf8");
      child.stderr.setEncoding("utf8");
      child.stdout.on("data", (text: string) => {
        stdout += text;
      });
      child.stderr.on("data", (text: string) => {
        stderr += text;
      });
      let spawnError: Error | undefined;
      const { code, signal } = await new Promise<{
        code: number | null;
        signal: NodeJS.Signals | null;
      }>((resolve) => {
        // Node emits close after a failed spawn too. Wait for it before recovery
        // or removing the request file; an error alone does not prove exit.
        child.once("error", (error) => {
          spawnError = error;
        });
        child.once("close", (code, signal) => resolve({ code, signal }));
      });
      if (spawnError) {
        if (child.pid === undefined)
          throw new NativeProcessInterrupted(verb, { spawnError });
        throw spawnError;
      }
      if (signal) throw new NativeProcessInterrupted(verb, { signal });
      if (code !== 0)
        throw new Error(`Delegation ${verb} failed: ${stderr.trim()}`);
      const response: unknown = JSON.parse(stdout);
      validateResponse(verb, response);
      return response as T;
    } finally {
      await fs.rm(directory, { recursive: true, force: true });
    }
  }

  forCall(call: ProductToolInvocation) {
    const original = originalCall(call);
    const submit = async (
      verb: "start" | "launch",
      key: string,
      request: { target: string; prompt: string },
    ) => {
      const expectedStart: ExpectedStart = {
        key,
        request: {
          kind: "start",
          target: request.target,
          prompt: request.prompt,
        },
      };
      const config = Object.hasOwn(this.targets, expectedStart.request.target)
        ? this.targets[expectedStart.request.target]!
        : null;
      try {
        return await this.invoke<Submission>(verb, {
          original,
          key,
          ...expectedStart.request,
          config,
        });
      } catch (error) {
        // Read the same action after a lost CLI outcome. A managed owner can
        // still advance its journal; this fallback never launches another one.
        if (!(error instanceof NativeProcessInterrupted)) throw error;
        const recovered = await this.recover(original, expectedStart);
        if (!Object.hasOwn(recovered, key))
          throw new Error(`Recovery omitted action ${key}`, { cause: error });
        return recovered[key]!;
      }
    };
    return {
      prepare: (keys: readonly string[]) =>
        this.invoke("prepare", { original, keys }),
      start: (key: string, request: { target: string; prompt: string }) =>
        submit("start", key, request),
      launch: (key: string, request: { target: string; prompt: string }) =>
        submit("launch", key, request),
    };
  }

  status(action: ActionRef): Promise<AssignmentStatus> {
    return this.invoke("status", { action });
  }

  recover(
    original: Original,
    expectedStart?: ExpectedStart,
  ): Promise<Recoveries> {
    return this.invoke("recover", {
      original,
      ...(expectedStart ? { expectedStart } : {}),
    });
  }

  reconcile(action: ActionRef): Promise<Submission> {
    return this.invoke("reconcile", { action });
  }

  result(
    assignment: ActionRef,
  ): Promise<TerminalResult | { status: "unknown"; reason: string }> {
    return this.invoke("result", { assignment });
  }
}

export function originalCall(call: ProductToolInvocation): Original {
  const original = {
    reference: call.reference,
    submissionId: call.submissionId,
    callId: call.callId,
    recordedInput: call.recordedInput,
  };
  // Capture the validated original before the author's asynchronous work.
  return JSON.parse(encodeRequest(original)) as Original;
}

/** Reject values JSON.stringify would change or omit; Rust alone hashes them. */
export function encodeRequest(value: unknown): string {
  const ancestors = new Set<object>();
  function validate(value: unknown): void {
    if (value === null || typeof value === "boolean") return;
    if (typeof value === "string" && value.isWellFormed()) return;
    if (
      typeof value === "number" &&
      Number.isSafeInteger(value) &&
      !Object.is(value, -0)
    )
      return;
    if (typeof value !== "object" || value === null)
      throw new Error(
        "Delegation request requires lossless JSON with safe integers",
      );
    if (ancestors.has(value))
      throw new Error("Delegation request cannot contain cycles");
    const array = Array.isArray(value);
    const prototype = Object.getPrototypeOf(value);
    if (
      prototype !== (array ? Array.prototype : Object.prototype) &&
      !(prototype === null && !array)
    )
      throw new Error("Delegation request requires plain JSON objects");
    if (Object.getOwnPropertySymbols(value).length)
      throw new Error("Delegation request cannot contain symbol properties");
    const descriptors = Object.getOwnPropertyDescriptors(value);
    if (array) {
      delete descriptors.length;
      if (
        Object.keys(descriptors).length !== value.length ||
        Array.from({ length: value.length }, (_, index) => String(index)).some(
          (key) => !Object.hasOwn(descriptors, key),
        )
      )
        throw new Error(
          "Delegation request arrays must be dense and contain only indexed values",
        );
    }
    ancestors.add(value);
    for (const [key, descriptor] of Object.entries(descriptors)) {
      if (
        !key.isWellFormed() ||
        !descriptor.enumerable ||
        !Object.hasOwn(descriptor, "value")
      )
        throw new Error(
          "Delegation request requires enumerable JSON data properties",
        );
      validate(descriptor.value);
    }
    ancestors.delete(value);
  }
  validate(value);
  return JSON.stringify(value);
}
