import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import path from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { z } from 'zod'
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
  createPiOperationContent,
  stockPiToolProtocol,
} from '@vercel/glade/pi/presentation'
import { openComposedSession, type SessionOptions } from '@vercel/glade/session'
import { reviewTools } from './author.ts'
import { NativeDelegation, originalCall } from './native.ts'

const [phase, rootArg, binary, variant = 'recoverable'] = process.argv.slice(2)
assert.ok(
  rootArg &&
    binary &&
    ['initial', 'crash', 'reopen', 'reopen-again', 'recover-crash'].includes(
      phase!,
    ),
)
const rejected = variant === 'unsupported' || variant === 'unconfigured'
const root = path.resolve(rootArg)
const directory = path.join(root, 'conversation')
const workspace = path.join(root, 'workspace')
const callInput = {
  fable: 'Review the ownership example.',
  neon: 'Review the recovery example.',
  note: null,
}
const review = 'Fable: an accepted review survives the coordinator stopping.'
const save = (name: string, value: unknown) =>
  fs.writeFile(path.join(root, name), JSON.stringify(value, null, 2))
const append = (name: string, value: unknown) =>
  fs.appendFile(path.join(root, name), JSON.stringify(value) + '\n')
async function rows(name: string): Promise<any[]> {
  try {
    return (await fs.readFile(path.join(root, name), 'utf8'))
      .split('\n')
      .filter(Boolean)
      .map((line) => JSON.parse(line))
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return []
    throw error
  }
}
const delegation = new NativeDelegation(binary, path.join(root, 'store'), {
  'work-fable': path.join(root, 'fable.json'),
  ...(variant === 'unconfigured'
    ? {}
    : { 'work-neon': path.join(root, 'neon.json') }),
})
const [authorStart, authorCollect] = reviewTools(delegation)
const start: ProductTool = {
  ...authorStart,
  async execute(call, context) {
    await append('executions.jsonl', {
      original: originalCall(call),
      preparedInput: call.input,
      pid: process.pid,
    })
    assert.ok(
      phase === 'crash' || phase === 'initial',
      'Reopening must never call ordinary execute',
    )
    assert.deepEqual(call.recordedInput, callInput)
    assert.deepEqual(call.input, {
      fable: callInput.fable,
      neon: callInput.neon,
    })
    const result = await authorStart.execute(call, context)
    await save('start-outcome.json', result)
    if (phase === 'initial') return result
    // Both real native commands have exited. Kill Glade before its tool result commits.
    process.exit(73)
  },
  async recover(call) {
    assert.equal(call.signal.aborted, false)
    assert.notDeepEqual(call.reference, call.original.reference)
    await append('recoveries.jsonl', {
      original: call.original,
      recovery: call.reference,
      pid: process.pid,
    })
    const result = await authorStart.recover!(call)
    if (phase === 'recover-crash') process.exit(74)
    return result
  },
}
const collect: ProductTool = {
  ...authorCollect,
  async execute(call, context) {
    assert.deepEqual(
      Object.keys(call.input as object),
      ['assignment'],
      'Collection must need only the saved assignment',
    )
    const result = await authorCollect.execute(call, context)
    await append('collections.jsonl', { input: call.input, result })
    return result
  },
}
const definition = defineProduct()(
  { id: 'native-delegation-recovery', label: 'Native delegation recovery' },
  () => ({
    skills: null,
    tools: {
      base: 'engine-default' as const,
      capabilities: [],
      provided: [start, collect],
    },
  }),
)

// Choose the next request from the actual model context Glade provides after
// recovery. No precomputed assignment ID or sidecar supplies the reference.
const stream: PiStreamFunction = (model, context, options) => {
  const messages = context.messages.filter(
    (message) => message.role === 'toolResult',
  )
  const started = messages.find(
    (message) => message.toolName === 'start_reviews',
  )
  const collected = messages.find(
    (message) => message.toolName === 'collect_review',
  )
  const value = (message: NonNullable<typeof started>) =>
    JSON.parse(
      message.content
        .filter((part) => part.type === 'text')
        .map((part) => part.text)
        .join(''),
    )
  let step: PiScriptStep
  if (!started) {
    step = {
      type: 'tools',
      calls: [
        { id: 'start-pair', name: 'start_reviews', arguments: callInput },
      ],
    }
  } else {
    const recovered = value(started)
    assert.equal(recovered.fable.status, 'accepted')
    assert.equal(recovered.neon.status, rejected ? 'rejected' : 'uncertain')
    if (!collected) {
      step = {
        type: 'tools',
        calls: [
          {
            id: 'collect-fable',
            name: 'collect_review',
            arguments: { assignment: recovered.fable.assignment },
          },
        ],
      }
    } else {
      const result = value(collected)
      assert.equal(result.status, 'terminal')
      assert.equal(result.turn.id, result.turnId)
      assert.deepEqual(result.assignment, recovered.fable.assignment)
      assert.equal(result.turn.responseParts[0].content, review)
      step = {
        type: 'text',
        text: `Fable collected while Neon is ${rejected ? 'rejected' : 'uncertain'}.`,
      }
    }
  }
  return createScriptedPiStream([step], () => {})(model, context, options)
}
const options: SessionOptions = {
  directory,
  workspaceRoot: workspace,
  engine: 'pi',
  behavior: 'vanilla-pi',
  composition: { id: definition.id, module: import.meta.filename },
  provider: 'fixture',
  model: 'native-recovery',
  baseURL: null,
  browser: false,
  preview: null,
  modelPolicy: {
    maxDispatches: 3,
    maxOutputTokens: 100,
    turnTimeoutMs: 120_000,
    providerTimeoutMs: 60_000,
    maxRetries: 0,
  },
  resume: phase !== 'crash' && phase !== 'initial',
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
      id: 'native-recovery',
      name: 'Native recovery',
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
async function operations() {
  const storage = await ConversationHosting.local({ directory, harnesses: [] })
  try {
    return unwrap(
      await inspection
        .createWorldConversationReader(
          catalog,
          storage.world,
          session.metadata.worldSessionId,
        )
        .operations(),
    ).attempts
  } finally {
    await storage[Symbol.asyncDispose]()
  }
}
try {
  if (phase === 'crash' || phase === 'initial') {
    const submitted = await session.submitIdentified({
      id: 'review-pair',
      text: 'Start independent reviews, then collect Fable while Neon remains uncertain.',
    })
    if (phase === 'crash')
      assert.fail('Expected process exit before Glade commits the tool result')
    assert.equal(submitted.outcome, 'completed', JSON.stringify(submitted))
  }
  let resumed = await session.resume()
  for (
    let probe = 0;
    probe < 3 && resumed.ok && resumed.value.kind === 'unfinished';
    probe++
  ) {
    await delay(31_000)
    resumed = await session.resume()
  }
  const executions = await rows('executions.jsonl')
  assert.equal(executions.length, 1)
  const saved = await operations()
  const identity = executions[0].original
  const original = saved.find(
    (op) =>
      op.reference.runId === identity.reference.runId &&
      op.reference.stepId === identity.reference.stepId,
  )
  assert.equal(original?.status, rejected ? 'completed' : 'failed')
  assert.equal(original.replay, 'never')
  const recoveries = saved.filter((op) => op.name === 'pi.tool-recovery.v1')
  const completed = recoveries.filter((op) => op.status === 'completed')
  const collections = await rows('collections.jsonl')
  if (variant === 'recoverable' || rejected) {
    assert.equal(resumed.ok, true, JSON.stringify(resumed))
    assert.equal(completed.length, rejected ? 0 : 1)
    assert.equal(collections.length, 1)
    const recovered = rejected ? original : completed[0]!
    const presented = createPiOperationContent(
      stockPiToolProtocol.records,
    ).tool(recovered.name, recovered.routing?.input, recovered.outcome)
    assert.ok(presented)
    assert.equal(presented.callId, identity.callId)
    assert.equal(presented.contributions[0]?.format, 'delegation-v1')
    if (!rejected) {
      const routed = z
        .object({
          original: z.object({ runId: z.string(), stepId: z.string() }),
          toolCallId: z.string(),
        })
        .parse(recovered.routing?.input)
      assert.deepEqual(routed.original, identity.reference)
      assert.equal(routed.toolCallId, identity.callId)
    }
    const delivered = JSON.parse(presented.text!)
    assert.equal(delivered.fable.status, 'accepted')
    assert.equal(delivered.neon.status, rejected ? 'rejected' : 'uncertain')
    if (rejected)
      assert.equal(
        delivered.neon.code,
        variant === 'unsupported' ? 'unsupported-capability' : 'invalid-route',
      )
    const result = collections[0].result.output.value
    assert.deepEqual(collections[0].input, {
      assignment: delivered.fable.assignment,
    })
    assert.equal(result.turn.id, result.turnId)
    assert.equal(result.turn.responseParts[0].content, review)
    const requests = saved.filter((op) => op.name === 'pi.model.v3')
    assert.equal(requests.length, 3)
    const next = z
      .object({ request: z.object({ messages: z.array(z.any()) }) })
      .parse(requests[1]!.routing?.input)
    const toolResult = next.request.messages.find(
      (message) => message.role === 'toolResult',
    )
    assert.equal(toolResult.toolCallId, identity.callId)
    assert.deepEqual(
      JSON.parse(
        toolResult.content.map((part: { text: string }) => part.text).join(''),
      ),
      delivered,
    )
  } else {
    assert.equal(
      resumed.ok,
      false,
      'Unavailable or conflicting evidence must block without dispatch',
    )
    assert.equal(completed.length, 0)
    assert.equal(collections.length, 0)
    const journalErrors: Record<string, string> = {
      missing: 'operation journal unavailable',
      corrupt: 'invalid operation journal',
      mismatched: 'operation identity or recorded input differs from journal',
    }
    assert.ok(!resumed.ok && resumed.error.includes(journalErrors[variant]!))
  }
  const report = {
    phase,
    variant,
    resumed,
    ordinaryExecutions: executions.length,
    collections: collections.length,
    recoveries: await rows('recoveries.jsonl'),
    original: {
      reference: original.reference,
      status: original.status,
      replay: original.replay,
    },
    recoveryRecords: recoveries.map((op) => ({
      reference: op.reference,
      status: op.status,
      replay: op.replay,
    })),
  }
  await save(`${phase}.json`, report)
  await save(`${phase}-operations.json`, saved)
  console.log(JSON.stringify(report))
} finally {
  await session.close()
}
