import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import { appendFileSync } from 'node:fs'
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
import { openComposedSession, type SessionOptions } from '@vercel/glade/session'
import { reviewTools } from './author.ts'
import { NativeDelegation, originalCall } from './native.ts'

const [phase, rootArg, binary, variant = 'partial-later'] =
  process.argv.slice(2)
assert.ok(rootArg && binary && phase)
const root = path.resolve(rootArg)
const directory = path.join(root, 'conversation')
const workspace = path.join(root, 'workspace')
const negative = variant === 'start-corrupt'
const malformed = variant === 'malformed-result'
const callInput = {
  fable: 'Review the ownership example.',
  neon: 'Review the recovery example.',
}
const append = (name: string, value: unknown) =>
  fs.appendFile(path.join(root, name), JSON.stringify(value) + '\n')
const save = (name: string, value: unknown) =>
  fs.writeFile(path.join(root, name), JSON.stringify(value, null, 2))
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

class RecordedNative extends NativeDelegation {
  override async invoke<T>(verb: string, request: unknown): Promise<T> {
    await append('native-calls.jsonl', { phase, verb, request })
    if (
      negative &&
      verb === 'start' &&
      (request as { key: string }).key === 'neon'
    ) {
      const [operation] = (
        await fs.readdir(this.store, { withFileTypes: true })
      ).filter((entry) => entry.isDirectory())
      assert.ok(operation)
      const journal = path.join(this.store, operation.name, 'record.json')
      await fs.copyFile(journal, path.join(root, 'before-corruption.json'))
      await fs.writeFile(journal, '{broken')
    }
    try {
      const result = await super.invoke<T>(verb, request)
      await append('native-results.jsonl', { phase, verb, request, result })
      return result
    } catch (error) {
      await append('native-errors.jsonl', { phase, verb, error: String(error) })
      throw error
    }
  }
}
const native = new RecordedNative(
  path.join(root, 'native-cli'),
  path.join(root, 'store'),
  {
    'work-fable': path.join(root, 'fable.json'),
    'work-neon': path.join(root, 'neon.json'),
  },
)
const [authorStart, authorCollect] = reviewTools(native)
const start: ProductTool = {
  ...authorStart,
  async execute(call, context) {
    assert.equal(
      phase,
      'initial',
      'Reopening or collecting later must never execute another start',
    )
    await append('starts.jsonl', { original: originalCall(call) })
    const result = await authorStart.execute(call, context)
    await save('start-outcome.json', result)
    return result
  },
  async recover(call) {
    await append('start-recoveries.jsonl', { original: call.original })
    return authorStart.recover!(call)
  },
}
const collect: ProductTool = {
  ...authorCollect,
  async execute(call, context) {
    const result = await authorCollect.execute(call, context)
    await append('collections.jsonl', {
      phase,
      original: originalCall(call),
      input: call.input,
      result,
    })
    if (phase === 'collect-crash') process.exit(75)
    return result
  },
  async recover(call) {
    const prior = (await rows('collections.jsonl')).find(
      (entry) =>
        entry.original.reference.runId === call.original.reference.runId &&
        entry.original.reference.stepId === call.original.reference.stepId,
    )
    assert.ok(
      prior,
      'Collection recovery must use the interrupted collection identity',
    )
    assert.deepEqual(call.original, prior.original)
    const result = await authorCollect.recover!(call)
    await append('collection-recoveries.jsonl', {
      phase,
      original: call.original,
      recovery: call.reference,
      result,
    })
    return result
  },
}
const definition = defineProduct()(
  {
    id: 'native-delegation-partial-later',
    label: 'Partial acceptance and later collection',
  },
  () => ({
    skills: null,
    tools: {
      base: 'engine-default' as const,
      capabilities: [],
      provided: [start, collect],
    },
  }),
)

// Every collection reference comes from the actual Glade model context, including
// turns submitted after reopening. No native journal or sidecar supplies it.
const stream: PiStreamFunction = (model, context, options) => {
  const results = context.messages.filter(
    (message) => message.role === 'toolResult',
  )
  const started = results.find(
    (message) => message.toolName === 'start_reviews',
  )
  const collected = results.filter(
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
  } else if (negative) {
    assert.equal(
      started.isError,
      true,
      'A corrupt journal must be delivered as a tool error',
    )
    assert.match(JSON.stringify(started), /invalid operation journal/)
    assert.equal(collected.length, 0)
    step = {
      type: 'text',
      text: 'The journal error blocks further collection.',
    }
  } else {
    const accepted = value(started)
    assert.equal(accepted.fable.status, 'accepted')
    assert.equal(accepted.neon.status, 'uncertain')
    const count =
      phase === 'initial'
        ? 1
        : phase === 'recheck'
          ? 2
          : phase === 'repeat'
            ? 4
            : 3
    if (malformed && collected.length > 0) {
      assert.equal(collected.length, 1)
      assert.equal(
        collected[0]!.isError,
        true,
        'An invalid native result must be a Glade tool error',
      )
      assert.match(
        JSON.stringify(collected[0]),
        /Delegation result returned an invalid response/,
      )
      appendFileSync(
        path.join(root, 'model-errors.jsonl'),
        JSON.stringify(collected[0]) + '\n',
      )
      step = {
        type: 'text',
        text: 'The native result is invalid; collection failed before reconciliation.',
      }
    } else if (collected.length < count) {
      const assignment = accepted.fable.assignment
      // This sidecar is evidence only; it is never read to choose a reference.
      appendFileSync(
        path.join(root, 'model-references.jsonl'),
        JSON.stringify({
          phase,
          accepted,
          assignment,
          callId: started.toolCallId,
        }) + '\n',
      )
      step = {
        type: 'tools',
        calls: [
          {
            id: `collect-fable-${collected.length + 1}`,
            name: 'collect_review',
            arguments: { assignment },
          },
        ],
      }
    } else {
      for (const [index, message] of collected.entries()) {
        const result = value(message)
        assert.equal(result.status, index < 2 ? 'unknown' : 'terminal')
        if (result.status === 'terminal') {
          assert.deepEqual(result.assignment, accepted.fable.assignment)
          assert.equal(result.turnId, result.turn.id)
          assert.ok(result.turn.responseParts[0].content.length > 0)
        }
      }
      step = {
        type: 'text',
        text:
          collected.length < 3
            ? 'Fable is accepted and still working; Neon remains uncertain.'
            : 'Fable’s later result is collected; Neon remains uncertain.',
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
  resume: phase !== 'initial',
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
try {
  if (['initial', 'recheck', 'collect-crash', 'repeat'].includes(phase)) {
    const submitted = await session.submitIdentified({
      id: phase,
      text:
        phase === 'initial'
          ? 'Start the two reviews and check Fable.'
          : 'Check Fable again using its accepted assignment.',
    })
    if (phase === 'collect-crash')
      assert.fail(
        'Expected collection interruption before Glade commits its result',
      )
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
  assert.equal(resumed.ok, true, JSON.stringify(resumed))
  const storage = await ConversationHosting.local({ directory, harnesses: [] })
  let operations
  try {
    operations = unwrap(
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
  const starts = await rows('starts.jsonl')
  assert.equal(starts.length, 1)
  const startRecoveries = await rows('start-recoveries.jsonl')
  assert.equal(
    startRecoveries.length,
    0,
    'A closed native child is handled in the original Glade execute, not a new start',
  )
  const collections = await rows('collections.jsonl')
  const recoveries = await rows('collection-recoveries.jsonl')
  await save(`${phase}.json`, {
    phase,
    variant,
    resumed,
    starts,
    collections,
    recoveries,
    nativeCalls: await rows('native-calls.jsonl'),
    operations: operations.map((op) => ({
      name: op.name,
      reference: op.reference,
      status: op.status,
      replay: op.replay,
    })),
  })
  await save(`${phase}-operations.json`, operations)
} finally {
  await session.close()
}
