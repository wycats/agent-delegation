import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import { appendFileSync, writeFileSync } from 'node:fs'
import path from 'node:path'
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
} from './native.ts'

const [phase, rootArg, binary] = process.argv.slice(2)
assert.ok(phase && rootArg && binary)
const root = path.resolve(rootArg)
const first = [
  'first',
  'reopen-first',
  'offline-first',
  'inspect-unavailable',
  'first-suspend',
].includes(phase)
const caller = first ? 'first' : 'second'
const directory = path.join(root, `caller-${caller}`)
const append = (name: string, value: unknown) =>
  fs.appendFile(path.join(root, name), JSON.stringify(value) + '\n')
const save = (name: string, value: unknown) =>
  fs.writeFile(path.join(root, name), JSON.stringify(value, null, 2))
class RecordedNative extends NativeDelegation {
  override async invoke<T>(verb: string, request: unknown): Promise<T> {
    await append('native-calls.jsonl', { phase, verb, request })
    try {
      const result = await super.invoke<T>(verb, request)
      await append('native-results.jsonl', { phase, verb, request, result })
      return result
    } catch (error) {
      await append('native-errors.jsonl', {
        phase,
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
  expectedStartOutcome?: 'accepted' | 'not-dispatched'
  expectedSetupFailure?: SetupFailure
  expectedStartReason?: string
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
const native = new RecordedNative(binary, path.join(root, 'store'), {
  [callerInput.target]: path.join(root, 'route.json'),
})
const tools = managedReviewTools(native).map(
  (tool) =>
    ({
      ...tool,
      async execute(call, context) {
        if (tool.declaration.name === 'start_review')
          assert.ok(
            phase === 'first' ||
              phase === 'first-suspend' ||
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
        return tool.recover!(call)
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

// The second caller receives the first reference as an explicit user handoff.
// Every subsequent reference is taken from actual Glade model-context messages.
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
  if (phase === 'inspect-unavailable' && inspections.length === 0) {
    assert.ok(started)
    step = {
      type: 'tools',
      calls: [
        {
          id: 'inspect-unavailable',
          name: 'inspect_review',
          arguments: { action: value(started).action },
        },
      ],
    }
  } else if (phase === 'inspect-unavailable') {
    const status = value(inspections.at(-1)!)
    assert.equal(status.submission.status, 'accepted')
    assert.equal(
      status.owner.state,
      callerInput.expectedUnavailableState ?? 'needs-recovery',
    )
    assert.equal(status.owner.connected, false)
    assert.equal(status.owner.skills, 'unavailable')
    step = {
      type: 'text',
      text: 'The assignment remains accepted; its skill service needs recovery.',
    }
  } else if (!first && inspections.length === 0) {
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
  } else if (!started) {
    if (!first) {
      const status = value(inspections[0]!)
      assert.equal(status.submission.status, 'accepted')
      assert.equal(status.owner.state, 'running')
      assert.equal(status.owner.skills, 'serving')
      assert.equal(status.observation.state, 'active')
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
            prompt: callerInput.prompts[caller],
          },
        },
      ],
    }
  } else {
    const own = value(started)
    assert.equal(own.status, callerInput.expectedStartOutcome ?? 'accepted')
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
    if (callerInput.expectedSetupFailure && inspections.length === 0) {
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
        ? own.assignment
        : collected.length === 0
          ? original.assignment
          : own.assignment
      step = {
        type: 'tools',
        calls: [
          {
            id: `collect-${collected.length + 1}-${phase}`,
            name: 'collect_review',
            arguments: { assignment },
          },
        ],
      }
    } else {
      if (callerInput.expectedSetupFailure) {
        const inspected = value(inspections.at(-1)!)
        assert.equal(inspected.submission.status, 'not-dispatched')
        assert.deepEqual(
          inspected.owner.setupFailure,
          callerInput.expectedSetupFailure,
        )
        assert.equal(inspected.owner.state, 'stopped')
        assert.equal(inspected.owner.detail, own.reason)
        assert.equal(inspected.owner.connected, false)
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
          : own.status === 'accepted'
            ? 'The review is accepted; this caller can move on.'
            : 'The review was not dispatched; no acceptance is claimed.',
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
    phase !== 'first' && phase !== 'first-suspend' && phase !== 'second',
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
try {
  if (
    [
      'first',
      'first-suspend',
      'second',
      'collect',
      'offline-first',
      'inspect-unavailable',
    ].includes(phase)
  ) {
    const text =
      phase === 'second'
        ? 'Review handoff: ' +
          (await fs.readFile(path.join(root, 'first-reference.json'), 'utf8'))
        : phase === 'first' || phase === 'first-suspend'
          ? 'Start a review and let its host continue.'
          : 'Collect the saved reviews.'
    const submitted = await session.submitIdentified({ id: phase, text })
    assert.equal(submitted.outcome, 'completed', JSON.stringify(submitted))
  }
  if (phase === 'first-suspend') {
    await save('first-suspend-ready.json', { pid: process.pid })
    await new Promise(() => setInterval(() => {}, 1000))
  }
  const resumed = await session.resume()
  assert.equal(resumed.ok, true, JSON.stringify(resumed))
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
