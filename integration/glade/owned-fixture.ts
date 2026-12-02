import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import { appendFileSync, writeFileSync } from 'node:fs'
import path from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import {
  createProduct,
  defineProduct,
  type ProductTool,
} from '@vercel/glade/products'
import {
  catalog,
  createPiHostComposition,
  inspection,
  validateReferenceOptions,
} from '@vercel/glade/reference-host'
import { ConversationHosting } from '@vercel/glade/hosting'
import { unwrap } from '@vercel/glade/result'
import {
  createScriptedPiStream,
  type PiStreamFunction,
  type PiScriptStep,
} from '@vercel/glade/pi'
import {
  openComposedSession,
  type SessionOptions,
} from '@vercel/glade/session'
import { managedReviewTools } from './managed-author.ts'
import {
  NativeDelegation,
  originalCall,
  type SetupFailure,
  type Submission,
} from './native.ts'

const [phase, rootArg, binary] = process.argv.slice(2)
assert.ok(phase && rootArg && binary)
const root = path.resolve(rootArg)
const first = [
  'first',
  'reopen-first',
  'offline-first',
  'inspect-unavailable',
  'inspect-degraded',
  'inspect-provider-unknown',
  'inspect-provider-unknown-again',
  'first-suspend',
  'first-mid-launch',
  'resume-first',
  'reconcile-first',
  'inspect-first-slice',
  'inspect-first-slice-again',
  'inspect-first-slice-terminal',
  'collect-original',
  'collect-original-offline',
].includes(phase)
const observer = [
  'recover-first',
  'collect-recovered',
  'collect-recovered-again',
  'reopen-observer',
].includes(phase)
const caller = observer ? 'observer' : first ? 'first' : 'second'
const directory = path.join(root, `caller-${caller}`)
const append = (name: string, value: unknown) =>
  fs.appendFile(path.join(root, name), JSON.stringify(value) + '\n')
const save = (name: string, value: unknown) =>
  fs.writeFile(path.join(root, name), JSON.stringify(value, null, 2))
class RecordedNative extends NativeDelegation {
  override async invoke<T>(verb: string, request: unknown): Promise<T> {
    await append('native-calls.jsonl', { phase, store: this.store, verb, request })
    try {
      const result = await super.invoke<T>(verb, request)
      await append('native-results.jsonl', {
        phase,
        store: this.store,
        verb,
        request,
        result,
      })
      return result
    } catch (error) {
      await append('native-errors.jsonl', {
        phase,
        store: this.store,
        verb,
        error: String(error),
      })
      throw error
    }
  }
}
let callerInput: {
  target: string
  prompts: { first: string; second: string }
  expectedPendingApprovals?: number
  expectedUnavailableState?: 'running' | 'needs-recovery'
  expectedStartOutcome?: Submission['status']
  expectedSetupFailure?: SetupFailure
  expectedStartReason?: string
  expectedLastChangedAt?: string
  legacyTools?: boolean
  independentStores?: boolean
  expectedObservation?: {
    state: 'active' | 'terminal'
    localSettlement: unknown
    lastChangedAt?: string | null
  }
  expectedLocalSettlement?: unknown
} = {
  target: 'work-fable',
  prompts: {
    first: 'Apply late-rule to the first example.',
    second: 'Apply late-rule to the second example.',
  },
}
try {
  callerInput = JSON.parse(
    await fs.readFile(path.join(root, 'caller-input.json'), 'utf8'),
  )
} catch (error) {
  if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error
}
const ownStore = path.join(
  root,
  callerInput.independentStores && caller === 'second' ? 'store-second' : 'store',
)
const native = new RecordedNative(binary, ownStore, {
  [callerInput.target]: path.join(root, 'route.json'),
})
const tools = managedReviewTools(native)
  .filter(
    (tool) =>
      (!observer || tool.declaration.name !== 'start_review') &&
      (observer ||
        !callerInput.legacyTools ||
        tool.declaration.name !== 'reconcile_review'),
  )
  .map(
    (tool) =>
      ({
        ...tool,
        async execute(call, context) {
          if (tool.declaration.name === 'start_review')
            assert.ok(
              phase === 'first' ||
                phase === 'first-suspend' ||
                phase === 'first-mid-launch' ||
                phase === 'second',
              'Reopening/collection must never issue another start',
            )
          await append('tool-calls.jsonl', {
            phase,
            name: tool.declaration.name,
            original: originalCall(call),
          })
          const result = await tool.execute(call, context)
          await append('tool-results.jsonl', {
            phase,
            name: tool.declaration.name,
            original: originalCall(call),
            result,
          })
          return result
        },
        async recover(call) {
          await append('recoveries.jsonl', {
            phase,
            name: tool.declaration.name,
            original: call.original,
          })
          const result = await tool.recover!(call)
          await append('recovery-results.jsonl', {
            phase,
            name: tool.declaration.name,
            original: call.original,
            result,
          })
          return result
        },
      }) satisfies ProductTool,
  )
const definition = defineProduct()(
  { id: 'owned-delegation-review', label: 'Independent managed reviews' },
  () => ({
    skills: null,
    tools: {
      base: 'engine-default' as const,
      capabilities: [],
      provided: tools,
    },
  }),
)

// Same-store callers may receive the first reference as an explicit handoff.
// Independent-store callers only use references from their own Glade context.
const stream: PiStreamFunction = (model, context, options) => {
  const results = context.messages.filter((m) => m.role === 'toolResult')
  const value = (m: (typeof results)[number]) =>
    JSON.parse(
      m.content
        .filter((p) => p.type === 'text')
        .map((p) => p.text)
        .join(''),
    )
  const started = results.find((m) => m.toolName === 'start_review')
  const inspections = results.filter((m) => m.toolName === 'inspect_review')
  const collected = results.filter((m) => m.toolName === 'collect_review')
  const reconciled = results.filter((m) => m.toolName === 'reconcile_review')
  const providerInspection = phase.startsWith('inspect-provider-unknown')
  const inspectionPhase =
    phase === 'inspect-unavailable' ||
    phase === 'inspect-degraded' ||
    providerInspection
  const inspectedNow = inspections.find((m) => m.toolCallId === phase)
  const userTexts = context.messages
    .filter((m) => m.role === 'user')
    .map((m) =>
      typeof m.content === 'string'
        ? m.content
        : m.content
            .filter((p) => p.type === 'text')
            .map((p) => p.text)
            .join(''),
    )
  const originalMessage = userTexts.find((text) =>
    text.startsWith('Review handoff: '),
  )
  const original = originalMessage
    ? JSON.parse(originalMessage.slice('Review handoff: '.length))
    : null
  let step: PiScriptStep
  if (
    phase.startsWith('inspect-first-slice') ||
    phase.startsWith('collect-original') ||
    phase === 'reconcile-refused'
  ) {
    assert.ok(started, 'The original start must remain in Glade context')
    const own = value(started)
    const inspect = phase.startsWith('inspect-first-slice')
    const reconcile = phase === 'reconcile-refused'
    const name = inspect
      ? 'inspect_review'
      : reconcile
        ? 'reconcile_review'
        : 'collect_review'
    const found = results.find((m) => m.toolCallId === phase)
    if (!found) {
      step = {
        type: 'tools',
        calls: [
          {
            id: phase,
            name,
            arguments:
              inspect || reconcile
                ? { action: own.action }
                : { assignment: own.assignment },
          },
        ],
      }
    } else {
      const saved = value(found)
      if (inspect) {
        assert.deepEqual(saved.submission, own)
        assert.equal(Object.hasOwn(saved.owner, 'connected'), false)
        for (const [key, expected] of Object.entries(
          callerInput.expectedObservation ?? {},
        ))
          assert.deepEqual(saved.observation[key], expected)
      } else if (reconcile) {
        assert.equal(saved.status, 'not-dispatched')
        assert.deepEqual(saved, own)
      } else {
        assert.equal(saved.status, 'terminal')
        assert.equal(saved.turn.id, saved.turnId)
        assert.deepEqual(saved.assignment, own.assignment)
        assert.deepEqual(
          saved.localSettlement,
          callerInput.expectedLocalSettlement ?? null,
        )
      }
      step = {
        type: 'text',
        text: inspect
          ? 'The original assignment and the available observation are retained; silence does not establish provider failure.'
          : reconcile
            ? 'The original action remains refused. Reopening admission did not resend it.'
            : saved.localSettlement
              ? 'The original local error and partial work are collected. The remote outcome is unconfirmed.'
              : 'The exact original result is collected without another prompt.',
      }
    }
    return createScriptedPiStream([step], () => {})(model, context, options)
  }
  if (observer) {
    assert.ok(
      original?.action,
      'The observer needs the explicitly handed-off original action',
    )
    const confirmed = reconciled.length ? value(reconciled.at(-1)!) : null
    const collectedNow = collected.find(
      (m) => m.toolCallId === `collect-observer-${phase}`,
    )
    if (!confirmed) {
      step = {
        type: 'tools',
        calls: [
          {
            id: 'reconcile-observer',
            name: 'reconcile_review',
            arguments: { action: original.action },
          },
        ],
      }
    } else {
      writeFileSync(
        path.join(root, 'observer-reconciled.json'),
        JSON.stringify(confirmed, null, 2),
      )
      if (confirmed.status === 'accepted' && !collectedNow) {
        step = {
          type: 'tools',
          calls: [
            {
              id: `collect-observer-${phase}`,
              name: 'collect_review',
              arguments: { assignment: confirmed.assignment },
            },
          ],
        }
      } else {
        const result = collectedNow ? value(collectedNow) : null
        if (result?.status === 'terminal')
          assert.equal(result.turn.id, result.turnId)
        step = {
          type: 'text',
          text:
            result?.status === 'terminal'
              ? 'The original review is collected without resending.'
              : confirmed.status === 'accepted'
                ? 'The original review is accepted; its result is still pending.'
                : 'The original action remains unresolved; no new review was sent.',
        }
      }
    }
    return createScriptedPiStream([step], () => {})(model, context, options)
  }
  if (inspectionPhase && !inspectedNow) {
    assert.ok(started)
    step = {
      type: 'tools',
      calls: [
        {
          id: phase,
          name: 'inspect_review',
          arguments: { action: value(started).action },
        },
      ],
    }
  } else if (inspectionPhase) {
    const status = value(inspectedNow!)
    assert.equal(status.submission.status, 'accepted')
    assert.equal(Object.hasOwn(status.owner, 'connected'), false)
    assert.deepEqual(status.provider, {
      state: 'unknown',
      reason: 'no-provider-health-signal',
    })
    assert.equal(
      status.owner.state,
      phase === 'inspect-degraded' || providerInspection
        ? 'running'
        : (callerInput.expectedUnavailableState ?? 'needs-recovery'),
    )
    assert.equal(
      status.owner.transportConnected,
      phase === 'inspect-degraded' || providerInspection,
    )
    assert.equal(
      status.owner.skills,
      phase === 'inspect-degraded' || providerInspection
        ? 'serving'
        : 'unavailable',
    )
    if (phase === 'inspect-degraded') {
      assert.equal(status.observation.state, 'unknown')
      assert.equal(status.observation.pendingApprovals, null)
      assert.equal(status.observation.inputNeeded, null)
    }
    if (providerInspection) {
      assert.equal(status.observation.state, 'active')
      assert.equal(status.observation.source, 'host-snapshot')
      assert.equal(
        status.observation.lastChangedAt,
        callerInput.expectedLastChangedAt,
      )
      assert.ok(
        Date.parse(status.observation.observedAt) >
          Date.parse(status.observation.lastChangedAt),
      )
    }
    step = {
      type: 'text',
      text: providerInspection
        ? 'The host still reports the original turn as active, with no new turn content. Its skill service can answer requests; provider health and current inference remain unverified.'
        : phase === 'inspect-degraded'
          ? 'The assignment remains accepted and skills are serving; its latest turn evidence is unverified.'
          : 'The assignment remains accepted; its skill service needs recovery.',
    }
  } else if (
    !first &&
    !callerInput.independentStores &&
    inspections.length === 0
  ) {
    assert.ok(
      original?.action,
      'The reference must arrive in the actual second caller user message',
    )
    step = {
      type: 'tools',
      calls: [
        {
          id: 'inspect-original',
          name: 'inspect_review',
          arguments: { action: original.action },
        },
      ],
    }
  } else if (phase === 'reconcile-first' && !started) {
    step = {
      type: 'text',
      text: 'The original start result is not in this context. No new review was sent.',
    }
  } else if (!started) {
    if (!first && !callerInput.independentStores) {
      const status = value(inspections[0]!)
      if (callerInput.expectedPendingApprovals !== undefined)
        assert.equal(
          status.observation.pendingApprovals,
          callerInput.expectedPendingApprovals,
        )
    }
    step = {
      type: 'tools',
      calls: [
        {
          id: `start-${caller}`,
          name: 'start_review',
          arguments: {
            target: callerInput.target,
            prompt: callerInput.prompts[first ? 'first' : 'second'],
          },
        },
      ],
    }
  } else {
    const own = value(started)
    if (callerInput.expectedStartOutcome)
      assert.equal(own.status, callerInput.expectedStartOutcome)
    if (callerInput.expectedStartReason)
      assert.equal(own.reason, callerInput.expectedStartReason)
    writeFileSync(
      path.join(root, `${caller}-reference.json`),
      JSON.stringify(own, null, 2),
    )
    appendFileSync(
      path.join(root, 'model-references.jsonl'),
      JSON.stringify({
        phase,
        caller,
        own,
        original,
        startCallId: started.toolCallId,
      }) + '\n',
    )
    const requested =
      phase === 'collect' ? 2 : phase === 'offline-first' ? 1 : 0
    const confirmed =
      reconciled
        .map(value)
        .findLast((saved) => saved.status === 'accepted') ??
      (own.status === 'accepted' ? own : null)
    if (phase === 'reconcile-first' && reconciled.length === 0) {
      step = own.action
        ? {
            type: 'tools',
            calls: [
              {
                id: 'reconcile-first',
                name: 'reconcile_review',
                arguments: { action: own.action },
              },
            ],
          }
        : {
            type: 'text',
            text: 'No action reference was returned. Recover the original call before attempting reconciliation.',
          }
    } else if (callerInput.expectedSetupFailure && inspections.length === 0) {
      step = {
        type: 'tools',
        calls: [
          {
            id: 'inspect-setup-failure',
            name: 'inspect_review',
            arguments: { action: own.action },
          },
        ],
      }
    } else if (collected.length < requested) {
      const assignment = first
        ? confirmed?.assignment
        : collected.length === 0
          ? original.assignment
          : confirmed?.assignment
      step = assignment
        ? {
            type: 'tools',
            calls: [
              {
                id: `collect-${collected.length + 1}-${phase}`,
                name: 'collect_review',
                arguments: { assignment },
              },
            ],
          }
        : {
            type: 'text',
            text: 'Acceptance remains uncertain. Reconcile the original action without resending before collecting.',
          }
    } else {
      if (phase === 'reconcile-first')
        writeFileSync(
          path.join(root, `${caller}-reconciled.json`),
          JSON.stringify(value(reconciled.at(-1)!), null, 2),
        )
      if (callerInput.expectedSetupFailure) {
        const inspected = value(inspections.at(-1)!)
        assert.equal(inspected.submission.status, 'not-dispatched')
        assert.deepEqual(
          inspected.owner.setupFailure,
          callerInput.expectedSetupFailure,
        )
        assert.equal(inspected.owner.state, 'stopped')
        assert.equal(inspected.owner.detail, own.reason)
        assert.equal(inspected.owner.transportConnected, false)
        assert.equal(inspected.owner.skills, 'unavailable')
      }
      if (requested > 0)
        for (const m of collected) {
          const result = value(m)
          assert.equal(result.status, 'terminal')
          assert.equal(result.turn.id, result.turnId)
        }
      step = {
        type: 'text',
        text: requested
          ? 'The exact reviews are collected.'
          : confirmed
            ? 'The review is accepted; this caller can move on.'
            : own.status === 'uncertain'
              ? 'Acceptance is uncertain. The original action is retained; reconcile it without resending.'
              : own.status === 'not-recorded'
                ? 'The original action is retained but is not recorded yet. Reconcile that action without resending.'
                : (own.reason ??
                  'The review was not dispatched; no acceptance is claimed.'),
      }
    }
  }
  return createScriptedPiStream([step], () => {})(model, context, options)
}
const options: SessionOptions = {
  directory,
  workspaceRoot: path.join(root, 'workspace'),
  engine: 'pi',
  behavior: 'vanilla-pi',
  composition: { id: definition.id, module: import.meta.filename },
  provider: 'fixture',
  model: 'managed-review',
  baseURL: null,
  browser: false,
  preview: null,
  modelPolicy: {
    maxDispatches: 4,
    maxOutputTokens: 100,
    turnTimeoutMs: 120_000,
    providerTimeoutMs: 60_000,
    maxRetries: 0,
  },
  resume:
    phase !== 'first' &&
    phase !== 'first-suspend' &&
    phase !== 'first-mid-launch' &&
    phase !== 'second' &&
    phase !== 'recover-first',
  importFile: null,
  leafId: null,
  importMode: null,
  scripted: null,
}
const host = createPiHostComposition(
  options,
  null,
  ({ composition: _composition, ...rest }) => validateReferenceOptions(rest),
  {
    model: {
      id: 'managed-review',
      name: 'Managed review',
      api: 'openai-responses',
      provider: 'fixture',
      baseUrl: '',
      input: ['text'],
      reasoning: false,
      contextWindow: 10000,
      maxTokens: 100,
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    },
    stream,
  },
)
const session = await openComposedSession(
  options,
  { ...host, product: createProduct(definition, {}) },
  {
    apiKey: null,
    signal: new AbortController().signal,
    emit() {},
    connect: async () => null,
  },
)
async function reviewHandoff(): Promise<string> {
  for (const name of ['first-reconciled.json', 'first-reference.json']) {
    try {
      const body = await fs.readFile(path.join(root, name), 'utf8')
      if (
        name === 'first-reference.json' ||
        JSON.parse(body).status === 'accepted'
      )
        return body
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error
    }
  }
  throw new Error('The original review reference is unavailable')
}
async function recoveryHandoff(): Promise<string> {
  try {
    return await fs.readFile(path.join(root, 'recovery-handoff.json'), 'utf8')
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error
  }
  const recorded = (
    await fs.readFile(path.join(root, 'tool-results.jsonl'), 'utf8')
  )
    .trim()
    .split('\n')
    .map((line) => JSON.parse(line))
    .find((entry) => entry.phase === 'first' && entry.name === 'start_review')
  assert.ok(
    recorded?.result?.output?.value?.action,
    'The original Glade start outcome must supply the handoff action',
  )
  return JSON.stringify(recorded.result.output.value)
}
try {
  if (
    [
      'first',
      'first-suspend',
      'first-mid-launch',
      'second',
      'collect',
      'offline-first',
      'inspect-unavailable',
      'inspect-degraded',
      'inspect-provider-unknown',
      'inspect-provider-unknown-again',
      'reconcile-first',
      'recover-first',
      'collect-recovered',
      'collect-recovered-again',
      'inspect-first-slice',
      'inspect-first-slice-again',
      'inspect-first-slice-terminal',
      'collect-original',
      'collect-original-offline',
      'reconcile-refused',
    ].includes(phase)
  ) {
    const text =
      phase === 'recover-first'
        ? 'Review handoff: ' + (await recoveryHandoff())
        : phase === 'second'
          ? callerInput.independentStores
            ? 'Start an independent review in this caller’s store.'
            : 'Review handoff: ' + (await reviewHandoff())
          : phase === 'first' ||
              phase === 'first-suspend' ||
              phase === 'first-mid-launch'
            ? 'Start a review and let its host continue.'
            : phase === 'reconcile-first'
              ? 'Reconcile the original action without resending.'
              : 'Collect the saved reviews.'
    const submitted = await session.submitIdentified({ id: phase, text })
    assert.equal(submitted.outcome, 'completed', JSON.stringify(submitted))
  }
  if (phase === 'first-suspend') {
    await save('first-suspend-ready.json', { pid: process.pid })
    await new Promise(() => setInterval(() => {}, 1000))
  }
  let resumed = await session.resume()
  // A killed caller's work lease can remain live briefly. Observe its normal
  // expiry rather than rewriting the durable work record to force recovery.
  const recoveryDeadline = Date.now() + 45_000
  while (
    phase === 'resume-first' &&
    resumed.ok &&
    resumed.value.kind === 'unfinished' &&
    Date.now() < recoveryDeadline
  ) {
    await delay(1000)
    resumed = await session.resume()
  }
  assert.equal(resumed.ok, true, JSON.stringify(resumed))
  if (phase === 'resume-first' && resumed.ok)
    assert.notEqual(resumed.value.kind, 'unfinished', JSON.stringify(resumed))
  const storage = await ConversationHosting.local({
    directory,
    harnesses: [],
  })
  try {
    const operations = unwrap(
      await inspection
        .createWorldConversationReader(
          catalog,
          storage.world,
          session.metadata.worldSessionId,
        )
        .operations(),
    ).attempts
    await save(`${phase}-operations.json`, operations)
  } finally {
    await storage[Symbol.asyncDispose]()
  }
  await save(`${phase}.json`, { phase, caller, pid: process.pid, resumed })
} finally {
  await session.close()
}
