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
export interface WaitRequest {
  action: ActionRef;
  subscription?: string;
  afterCursor?: string;
  signals?: readonly { name: string; path: string }[];
  checkpointAt?: string;
}
export interface WaitResponse {
  version: 1;
  action: ActionRef;
  cursor: string;
  notifications: { kind: "terminal" | "attention" | "submission" | "owner-unavailable" | "observation-unavailable" | "signal" | "checkpoint"; key: string; data: unknown }[];
  snapshot: AssignmentStatus | null;
}
/**
 * What one reconciliation read through, reported only where it adds
 * something: the shared runtime generation an enrolled store resolved, or the
 * host's answer about the accepted turn in saved history. It is provenance,
 * never authority: nothing here starts a service or sends a prompt.
 */
export interface Observed {
  binding: { shared: true; generation: number } | { shared: false };
  /**
   * `direct` is the exact turn ID seen in the chat. `match` is the host's
   * saved mapping without recorded terminal evidence; `recorded-terminal` is
   * that mapping with the host's recorded original turn, which is retained as
   * the result. Every other word left the action as it was.
   */
  acceptedTurn:
    | "direct"
    | "match"
    | "recorded-terminal"
    | "unresolved"
    | "ambiguous"
    | "unsupported"
    | "unavailable"
    | "invalid"
    | "unretained"
    | null;
}
export type Submission = (
  | { status: "accepted"; action: ActionRef; assignment: ActionRef }
  | { status: "uncertain"; action: ActionRef; reason: string }
  | { status: "not-dispatched"; action: ActionRef; reason: string }
  | {
      status: "rejected";
      action: ActionRef;
      code: "unsupported-capability" | "invalid-route" | "host-rejected";
      reason: string;
    }
  | { status: "not-recorded"; action: ActionRef }
) & { observed?: Observed };
/** The durable boundary by which the host tied a saved turn to the accepted ID. */
export type Provenance =
  | { kind: "direct" }
  | { kind: "root-event"; eventId: string };
/**
 * How the accepted turn appears in the host's saved history. `replayTurnId`
 * is the saved replay's own ID and can differ from the accepted ID. A replay
 * can show an interrupted turn as cancelled, failed or complete, so
 * `replayState` is never a result by itself.
 */
export interface SavedRelation {
  replayTurnId: string;
  provenance: Provenance;
  terminalEvidence: "unconfirmed" | "recorded-accepted-terminal";
  replayState: string | null;
}
/** A recovered service, apart from the submission's original dispatch identity.
 * While recovery is checking, these fields describe the previous generation. */
export interface ServiceGeneration {
  generation: number;
  startedAt: string;
  /** Null while a reserved generation has not yet served anything. */
  readyAt: string | null;
  /** `original`: the served plugin content equals what the first owner recorded. */
  pluginBaseline: "original" | "not-required";
}
export interface RecoveryAttempt {
  at: string;
  outcome:
    | "checking"
    | "restored"
    | "uncertain"
    | "turn-unobserved"
    | "terminal-unconfirmed"
    | "unrelated-active-client"
    | "ownership-unverified"
    | "skill-binding-changed"
    | "approval-policy-changed"
    | "plugin-content-changed"
    | "plugin-content-unrecorded"
    | "skills-unavailable"
    | "binding-unavailable"
    | "host-unavailable"
    | "session-mismatch";
}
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
    /** Present only after a coordinator recovered this action's service. */
    service?: ServiceGeneration;
    /** The last coordinator recovery attempt. Authors cannot start one. */
    recovery?: RecoveryAttempt;
    /** The shared runtime generation the owner last connected through. */
    bindingGeneration?: number;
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
    /** Opaque identity of the current approval or input request, when available. */
    attentionDigest?: string | null;
    /** Absent on older clients; null when no supported evidence was reported. */
    localSettlement?: LocalSettlement | null;
    /** Present when the host identified the accepted turn in saved history. */
    acceptedTurn?: SavedRelation & { source: "saved-chat"; status: "match" };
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
  /**
   * Present when `turn` is the original accepted turn the host recorded when
   * it ended. `turn.id` is still the accepted ID. The saved replay of that
   * turn keeps its own ID and state here, which can differ from the result's.
   */
  evidence?: SavedRelation & {
    source: "recorded-accepted-terminal";
    terminalEvidence: "recorded-accepted-terminal";
    digest: string;
  };
}
/**
 * No result is retained. `savedReplay` is an observation: the accepted turn
 * as the host's saved history replays it, with any partial output, when the
 * host recorded no terminal evidence for it. Its turn has its own ID. It does
 * not say the turn finished and is not permission to send again.
 */
export interface UnknownResult {
  status: "unknown";
  reason: string;
  savedReplay?: SavedRelation & {
    terminalEvidence: "unconfirmed";
    turn: { id: string; [field: string]: unknown };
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
    // Provenance belongs to a reconciliation's own response, checked there.
    if (field !== "response" && Object.hasOwn(saved, "observed"))
      invalid(`${field}.observed is unsupported here`);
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
  const exactly = (
    value: Record<string, unknown>,
    field: string,
    required: string[],
    optional: string[] = [],
  ): void => {
    if (
      required.some((key) => !Object.hasOwn(value, key)) ||
      Object.keys(value).some(
        (key) => !required.includes(key) && !optional.includes(key),
      )
    )
      invalid(`${field} has missing or unsupported fields`);
  };
  const positive = (value: unknown, field: string): void => {
    if (!Number.isSafeInteger(value) || (value as number) < 1)
      invalid(`${field} must be a positive integer`);
  };
  // The host's relation between the accepted turn and its saved replay.
  // Native validated it against the exact action; this checks the closed wire
  // shape. Only the two provenance kinds a managed action can have are valid.
  const relation = (
    value: unknown,
    field: string,
    extra: string[],
  ): Record<string, unknown> => {
    const saved = object(value, field);
    exactly(saved, field, [
      "replayTurnId",
      "provenance",
      "terminalEvidence",
      "replayState",
      ...extra,
    ]);
    text(saved.replayTurnId, `${field}.replayTurnId`);
    const provenance = object(saved.provenance, `${field}.provenance`);
    if (provenance.kind === "direct")
      exactly(provenance, `${field}.provenance`, ["kind"]);
    else if (provenance.kind === "root-event") {
      exactly(provenance, `${field}.provenance`, ["kind", "eventId"]);
      text(provenance.eventId, `${field}.provenance.eventId`);
      // A returned root turn carries the ID of the event it was mapped to.
      if (provenance.eventId !== saved.replayTurnId)
        invalid(`${field}.provenance.eventId names a different returned turn`);
    } else invalid(`${field}.provenance.kind is unsupported`);
    if (
      !["unconfirmed", "recorded-accepted-terminal"].includes(
        saved.terminalEvidence as string,
      )
    )
      invalid(`${field}.terminalEvidence is unsupported`);
    if (saved.replayState !== null)
      text(saved.replayState, `${field}.replayState`);
    return saved;
  };
  const observed = (value: unknown, field: string): void => {
    if (value === undefined) return;
    const seen = object(value, field);
    exactly(seen, field, ["binding", "acceptedTurn"]);
    const binding = object(seen.binding, `${field}.binding`);
    if (binding.shared === true) {
      exactly(binding, `${field}.binding`, ["shared", "generation"]);
      positive(binding.generation, `${field}.binding.generation`);
    } else if (binding.shared === false)
      exactly(binding, `${field}.binding`, ["shared"]);
    else invalid(`${field}.binding.shared must be boolean`);
    if (
      seen.acceptedTurn !== null &&
      ![
        "direct",
        "match",
        "recorded-terminal",
        "unresolved",
        "ambiguous",
        "unsupported",
        "unavailable",
        "invalid",
        "unretained",
      ].includes(seen.acceptedTurn as string)
    )
      invalid(`${field}.acceptedTurn is unsupported`);
  };
  const response = object(value, "response");
  switch (verb) {
    case "wait": {
      exactly(response, "response", ["version", "action", "cursor", "notifications", "snapshot"]);
      if (response.version !== 1) invalid("response.version is unsupported");
      const action = reference(response.action, "response.action");
      text(response.cursor, "response.cursor");
      if (!Array.isArray(response.notifications) || response.notifications.length === 0)
        invalid("response.notifications must be a nonempty array");
      for (const entry of response.notifications as unknown[]) {
        const notification = object(entry, "response.notifications entry");
        exactly(notification, "response.notifications entry", ["kind", "key", "data"]);
        if (!["terminal", "attention", "submission", "owner-unavailable", "observation-unavailable", "signal", "checkpoint"].includes(notification.kind as string))
          invalid("response.notifications entry kind is unsupported");
        text(notification.key, "response.notifications entry key");
      }
      if (response.snapshot !== null) {
        validateResponse("status", response.snapshot);
        const snapshot = response.snapshot as AssignmentStatus;
        if (!sameReference(action, snapshot.submission.action))
          invalid("response.snapshot names a different action");
      }
      return;
    }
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
      submission(response, "response");
      // Only an observation can carry provenance; a start never observes.
      if (Object.hasOwn(response, "observed"))
        invalid("response.observed is unsupported for this operation");
      return;
    case "reconcile":
      submission(response, "response");
      observed(response.observed, "response.observed");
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
      if (owner.service !== undefined) {
        const service = object(owner.service, "response.owner.service");
        exactly(service, "response.owner.service", [
          "generation",
          "startedAt",
          "readyAt",
          "pluginBaseline",
        ]);
        positive(service.generation, "response.owner.service.generation");
        text(service.startedAt, "response.owner.service.startedAt");
        if (service.readyAt !== null)
          text(service.readyAt, "response.owner.service.readyAt");
        if (
          !["original", "not-required"].includes(
            service.pluginBaseline as string,
          )
        )
          invalid("response.owner.service.pluginBaseline is unsupported");
      }
      if (owner.recovery !== undefined) {
        const recovery = object(owner.recovery, "response.owner.recovery");
        exactly(recovery, "response.owner.recovery", ["at", "outcome"]);
        text(recovery.at, "response.owner.recovery.at");
        if (
          ![
            "checking",
            "restored",
            "uncertain",
            "turn-unobserved",
            "terminal-unconfirmed",
            "unrelated-active-client",
            "ownership-unverified",
            "skill-binding-changed",
            "approval-policy-changed",
            "plugin-content-changed",
            "plugin-content-unrecorded",
            "skills-unavailable",
            "binding-unavailable",
            "host-unavailable",
            "session-mismatch",
          ].includes(recovery.outcome as string)
        )
          invalid("response.owner.recovery.outcome is unsupported");
      }
      if (owner.bindingGeneration !== undefined)
        positive(owner.bindingGeneration, "response.owner.bindingGeneration");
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
      if (observation.attentionDigest !== undefined && observation.attentionDigest !== null)
        text(observation.attentionDigest, "response.observation.attentionDigest");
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
      if (observation.acceptedTurn !== undefined) {
        const accepted = relation(
          observation.acceptedTurn,
          "response.observation.acceptedTurn",
          ["source", "status"],
        );
        if (accepted.source !== "saved-chat" || accepted.status !== "match")
          invalid("response.observation.acceptedTurn is unsupported");
      }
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
        exactly(
          response,
          "response",
          ["status", "reason"],
          ["savedReplay", "completion"],
        );
        text(response.reason, "response.reason");
        if (response.savedReplay !== undefined) {
          // An observation of the saved replay, never a result: it exists
          // only where the host recorded no terminal evidence.
          const replay = relation(
            response.savedReplay,
            "response.savedReplay",
            ["turn"],
          );
          if (replay.terminalEvidence !== "unconfirmed")
            invalid("response.savedReplay requires unconfirmed evidence");
          const turn = object(replay.turn, "response.savedReplay.turn");
          if (turn.id !== replay.replayTurnId)
            invalid("response.savedReplay.turn.id differs from replayTurnId");
        }
        return;
      }
      if (response.status !== "terminal")
        invalid("response.status must be terminal or unknown");
      if (Object.hasOwn(response, "savedReplay"))
        invalid("response.savedReplay is not a terminal result");
      if (response.evidence !== undefined) {
        // The result is still the accepted turn. This says the host recorded
        // it, and how the separate saved replay of that turn reads.
        const evidence = relation(response.evidence, "response.evidence", [
          "source",
          "digest",
        ]);
        if (
          evidence.source !== "recorded-accepted-terminal" ||
          evidence.terminalEvidence !== "recorded-accepted-terminal"
        )
          invalid("response.evidence is unsupported");
        text(evidence.digest, "response.evidence.digest");
      }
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

/**
 * Everything an author's tools can ask the native executable to do. Service
 * recovery, enrollment, checkpoints and endpoint switches are coordinator
 * operations on another surface and cannot be reached through this bridge.
 */
const AUTHOR_VERBS: ReadonlySet<string> = new Set([
  "prepare",
  "start",
  "launch",
  "status",
  "wait",
  "recover",
  "reconcile",
  "result",
]);

/** The host owns this private store and authorizes access to its references. */
export class NativeDelegation {
  readonly binary: string;
  readonly store: string;
  private readonly targets: Readonly<Record<string, string>>;
  /**
   * The coordinator's control directory for a shared runtime. With it, this
   * caller's new, empty store joins on its first start. Nothing joins when a
   * product is imported, inspected, reconciled or collected.
   */
  readonly sharedControl: string | undefined;

  constructor(
    binary: string,
    store: string,
    targets: Readonly<Record<string, string>>,
    sharedControl?: string,
  ) {
    this.binary = binary;
    this.store = store;
    this.targets = targets;
    this.sharedControl = sharedControl;
  }

  async invoke<T>(verb: string, request: unknown, cancellation?: AbortSignal): Promise<T> {
    if (!AUTHOR_VERBS.has(verb))
      throw new Error(`Delegation ${verb} is not an author operation`);
    if (cancellation && verb !== "wait")
      throw new Error("Cancellation is supported only for wait");
    cancellation?.throwIfAborted();
    const encoded = encodeRequest(request);
    const directory = await fs.mkdtemp(
      path.join(os.tmpdir(), "delegation-call-"),
    );
    try {
      const file = path.join(directory, "request.json");
      await fs.writeFile(file, encoded, { mode: 0o600 });
      cancellation?.throwIfAborted();
      // No cancellation signal is attached to the dispatch owner. Closing a
      // Glade observer must not become an implicit remote cancellation.
      // Only a wait receives a liveness pipe. Its native observer exits on
      // EOF if this parent dies, releasing the subscription for recovery.
      const args = ["action", verb, this.store, file];
      const child = verb === "wait"
        ? spawn(this.binary, args, {
            stdio: ["pipe", "pipe", "pipe"],
            env: { ...process.env, AGENT_DELEGATION_WAIT_PARENT: "1" },
          })
        : spawn(this.binary, args, { stdio: ["ignore", "pipe", "pipe"] });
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
      const abort = () => child.kill();
      cancellation?.addEventListener("abort", abort, { once: true });
      if (cancellation?.aborted) abort();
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
      cancellation?.removeEventListener("abort", abort);
      cancellation?.throwIfAborted();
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
      if (verb === "wait") {
        const actual = (response as WaitResponse).action;
        const expected = (request as WaitRequest).action;
        if (!expected || actual.version !== expected.version || actual.kind !== expected.kind || actual.operation !== expected.operation || actual.key !== expected.key)
          throw new Error("Delegation wait returned an invalid response: response.action differs from request");
      }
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
        this.invoke("prepare", {
          original,
          keys,
          ...(this.sharedControl === undefined
            ? {}
            : { sharedControl: this.sharedControl }),
        }),
      start: (key: string, request: { target: string; prompt: string }) =>
        submit("start", key, request),
      launch: (key: string, request: { target: string; prompt: string }) =>
        submit("launch", key, request),
    };
  }

  status(action: ActionRef): Promise<AssignmentStatus> {
    return this.invoke("status", { action });
  }

  wait(request: WaitRequest, signal?: AbortSignal): Promise<WaitResponse> {
    return this.invoke("wait", request, signal);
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

  result(assignment: ActionRef): Promise<TerminalResult | UnknownResult> {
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
