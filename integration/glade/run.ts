import assert from 'node:assert/strict'
import { spawn, type ChildProcess } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { isDeepStrictEqual } from 'node:util'
import { NativeDelegation } from './native.ts'

const [gladeArg, evidenceArg, ...selectedScenarios] = process.argv.slice(2)
assert.ok(
  gladeArg,
  'Usage: node integration/glade/run.ts <built-glade-root> [evidence-directory] [scenario...]',
)
assert.notEqual(
  process.platform,
  'win32',
  'The controlled AHP host currently uses Unix sockets',
)
const glade = path.resolve(gladeArg)
const repo = path.resolve(import.meta.dirname, '../..')
const binary = path.join(repo, 'target/debug/agent-delegation')
const hostBinary = path.join(repo, 'target/debug/examples/glade_host')
// Short root keeps macOS Unix socket addresses within their native limit.
const parent = await fs.mkdtemp('/tmp/glade-native-')
const moduleRoot = path.join(parent, 'module')
await fs.mkdir(moduleRoot)
for (const file of await fs.readdir(import.meta.dirname)) {
  if (file.endsWith('.ts') || file.endsWith('.json'))
    await fs.copyFile(
      path.join(import.meta.dirname, file),
      path.join(moduleRoot, file),
    )
}
async function link(target: string, name: string) {
  const file = path.join(moduleRoot, 'node_modules', name)
  await fs.mkdir(path.dirname(file), { recursive: true })
  await fs.symlink(target, file)
}
await link(glade, '@vercel/glade')
await link(path.join(glade, 'node_modules/zod'), 'zod')
await link(path.join(glade, 'node_modules/@types/node'), '@types/node')
const read = async (file: string) => JSON.parse(await fs.readFile(file, 'utf8'))
const save = (file: string, value: unknown) =>
  fs.writeFile(file, JSON.stringify(value, null, 2))
async function rows(file: string, completeLinesOnly = false) {
  const contents = await fs.readFile(file, 'utf8')
  // A live peer may still be writing the last JSONL record. Poll only complete
  // lines; all settled evidence reads remain strict about trailing fragments.
  const complete = completeLinesOnly
    ? contents.slice(0, contents.lastIndexOf('\n') + 1)
    : contents
  return complete
    .split('\n')
    .filter(Boolean)
    .map((line) => JSON.parse(line))
}
async function command(
  executable: string,
  args: string[],
  log: string,
  env?: NodeJS.ProcessEnv,
  onSpawn?: (pid: number) => void,
) {
  const proc = spawn(executable, args, {
    env,
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  proc.once('spawn', () => {
    if (proc.pid !== undefined) onSpawn?.(proc.pid)
  })
  let output = ''
  proc.stdout.on('data', (chunk: Buffer) => {
    output += chunk.toString()
  })
  proc.stderr.on('data', (chunk: Buffer) => {
    output += chunk.toString()
  })
  const timer = setTimeout(() => proc.kill('SIGKILL'), 120_000)
  try {
    const code = await new Promise<number | null>((resolve, reject) => {
      proc.once('error', reject)
      proc.once('close', resolve)
    })
    await fs.writeFile(log, output)
    return { code, output, pid: proc.pid }
  } finally {
    clearTimeout(timer)
  }
}
const typed = await command(
  path.join(glade, 'node_modules/.bin/tsc'),
  ['-p', path.join(moduleRoot, 'tsconfig.json')],
  path.join(parent, 'typecheck.log'),
)
assert.equal(typed.code, 0, typed.output)
const bridgeTests = await command(
  process.execPath,
  [
    '--test',
    path.join(moduleRoot, 'native.test.ts'),
    path.join(moduleRoot, 'managed-author.test.ts'),
  ],
  path.join(parent, 'bridge-tests.log'),
  { ...process.env, AGENT_DELEGATION_BINARY: binary },
)
assert.equal(bridgeTests.code, 0, bridgeTests.output)
async function child(
  root: string,
  phase: string,
  variant: string,
  fixture = 'fixture.ts',
  onSpawn?: (pid: number) => void,
) {
  const result = await command(
    process.execPath,
    [path.join(moduleRoot, fixture), phase, root, binary, variant],
    path.join(root, `${phase}.log`),
    {
      PATH: process.env.PATH,
      HOME: path.join(root, 'home'),
      PI_CODING_AGENT_DIR: path.join(root, 'pi'),
      LANG: 'C.UTF-8',
    },
    onSpawn,
  )
  assert.equal(
    result.code,
    phase === 'crash'
      ? 73
      : phase === 'recover-crash'
        ? 74
        : phase === 'collect-crash'
          ? 75
          : 0,
    result.output,
  )
  if (
    phase === 'crash' ||
    phase === 'recover-crash' ||
    phase === 'collect-crash'
  ) {
    // Only the private fixture writer whose process exit was just observed.
    const lock = path.join(root, 'conversation/.writer.lock')
    assert.equal((await read(lock)).pid, result.pid)
    await fs.rename(lock, path.join(root, `${phase}-exited-writer.lock`))
  }
}
const hostOutput = new WeakMap<ChildProcess, () => string>()
async function startHost(root: string) {
  await fs.rm(path.join(root, 'ahp.sock'), { force: true })
  await fs.rm(path.join(root, 'ready'), { force: true })
  const proc = spawn(hostBinary, [root], { stdio: ['ignore', 'pipe', 'pipe'] })
  let output = ''
  hostOutput.set(proc, () => output)
  proc.stdout.on('data', (chunk: Buffer) => {
    output += chunk.toString()
  })
  proc.stderr.on('data', (chunk: Buffer) => {
    output += chunk.toString()
  })
  proc.on('error', (error) => {
    output += String(error)
  })
  for (let attempt = 0; attempt < 100; attempt++) {
    try {
      await fs.access(path.join(root, 'ready'))
      return proc
    } catch {}
    assert.equal(proc.exitCode, null, output)
    await delay(20)
  }
  proc.kill()
  throw new Error(`Controlled host did not become ready: ${output}`)
}
async function stopHost(proc: ChildProcess) {
  if (proc.exitCode !== null || proc.signalCode !== null) {
    assert.equal(proc.signalCode, 'SIGTERM', hostOutput.get(proc)?.())
    return
  }
  const exited = new Promise<void>((resolve) =>
    proc.once('exit', () => resolve()),
  )
  proc.kill('SIGTERM')
  await exited
  assert.equal(proc.signalCode, 'SIGTERM', hostOutput.get(proc)?.())
}
const reports: unknown[] = []
async function laterScenario(
  root: string,
  ahp: string,
  scenario: string,
  stop: () => Promise<void>,
) {
  const negative = scenario === 'start-corrupt'
  const malformed = scenario === 'malformed-result'
  const quote = (value: string) => `'${value.replaceAll("'", "'\\''")}'`
  // exec preserves the PID. The held Neon wire request proves which actual
  // native child is still alive before the runner sends its one SIGKILL.
  await fs.writeFile(
    path.join(root, 'native-cli'),
    `#!/bin/sh\nif [ "$2" = "start" ]; then printf '{"pid":%s,"ppid":%s}\\n' "$$" "$PPID" > ${quote(path.join(root, 'start-child.json'))}; fi\n${malformed ? 'if [ "$2" = "result" ]; then printf \'{}\'; exit 0; fi\n' : ''}exec ${quote(binary)} "$@"\n`,
    { mode: 0o700 },
  )
  let initialPid: number | undefined
  const run = (phase: string) =>
    child(
      root,
      phase,
      scenario,
      'later-fixture.ts',
      phase === 'initial'
        ? (pid) => {
            initialPid = pid
          }
        : undefined,
    )
  const starting = run('initial')
  const initialProcess: { settled: boolean; error?: unknown } = {
    settled: false,
  }
  void starting.then(
    () => {
      initialProcess.settled = true
    },
    (error) => {
      initialProcess.settled = true
      initialProcess.error = error
    },
  )
  let sent: any[] = []
  if (!negative) {
    const deadline = Date.now() + 90_000
    while (Date.now() < deadline) {
      if (initialProcess.settled)
        throw (
          initialProcess.error ??
          new Error(
            'Initial Glade process ended before Neon reached its held send',
          )
        )
      try {
        sent = (await rows(path.join(ahp, 'wire.jsonl'), true)).filter(
          (event) => event.kind === 'turnStarted',
        )
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error
      }
      if (sent.some((event) => event.model.id === 'fixture-neon')) break
      await delay(20)
    }
    assert.deepEqual(
      sent.map((event) => event.model.id),
      ['fixture-fable', 'fixture-neon'],
    )
    assert.equal(sent[1].checkpoint.stage, 'sending')
    const [operation] = (
      await fs.readdir(path.join(root, 'store'), { withFileTypes: true })
    ).filter((entry) => entry.isDirectory())
    assert.ok(operation)
    const pending = await read(
      path.join(root, 'store', operation.name, 'record.json'),
    )
    assert.equal(pending.actions.fable.progress.stage, 'accepted')
    assert.equal(pending.actions.fable.terminal, null)
    assert.equal(pending.actions.neon.progress.stage, 'sending')
    const { pid, ppid } = await read(path.join(root, 'start-child.json'))
    assert.ok(Number.isSafeInteger(pid) && pid > 0)
    assert.equal(
      ppid,
      initialPid,
      'Only the actual initial Glade child may own the native process being interrupted',
    )
    process.kill(pid, 'SIGKILL')
    await save(path.join(root, 'native-interruption.json'), {
      pid,
      ppid,
      signal: 'SIGKILL',
      pending,
      sent,
    })
  }
  await starting
  const initial = await read(path.join(root, 'initial.json'))
  const wire = await rows(path.join(ahp, 'wire.jsonl'))
  sent = wire.filter((event) => event.kind === 'turnStarted')
  if (negative) {
    assert.equal(sent.length, 1)
    assert.equal(sent[0].model.id, 'fixture-fable')
    assert.equal(initial.collections.length, 0)
    assert.deepEqual(
      initial.nativeCalls.map((call: any) => call.verb),
      ['prepare', 'start', 'start'],
    )
    const errors = await rows(path.join(root, 'native-errors.jsonl'))
    assert.match(errors[0].error, /invalid operation journal/)
    assert.equal(errors.length, 1)
    await run('reopen')
    const reopened = await read(path.join(root, 'reopen.json'))
    assert.deepEqual(reopened.nativeCalls, initial.nativeCalls)
    assert.deepEqual(await rows(path.join(ahp, 'wire.jsonl')), wire)
    reports.push({
      scenario,
      promptsSent: sent.length,
      nativeFailurePropagated: true,
      recoveryCalls: 0,
      collections: 0,
    })
    return
  }
  const accepted = (await read(path.join(root, 'start-outcome.json'))).output
    .value
  assert.equal(accepted.fable.status, 'accepted')
  assert.equal(accepted.neon.status, 'uncertain')
  const errors = await rows(path.join(root, 'native-errors.jsonl'))
  assert.equal(errors[0].verb, 'start')
  assert.match(errors[0].error, /Delegation start interrupted: SIGKILL/)
  const fallback = initial.nativeCalls.filter(
    (call: any) => call.verb === 'recover',
  )
  assert.equal(fallback.length, 1)
  assert.deepEqual(fallback[0].request, {
    original: initial.starts[0].original,
    expectedStart: {
      key: 'neon',
      request: { kind: 'start', target: 'work-neon', prompt: sent[1].prompt },
    },
  })
  if (malformed) {
    assert.equal(initial.collections.length, 0)
    assert.deepEqual(
      initial.nativeCalls.map((call: any) => call.verb),
      ['prepare', 'start', 'start', 'recover', 'result'],
    )
    assert.equal(errors.length, 2)
    assert.match(
      errors[1].error,
      /Delegation result returned an invalid response/,
    )
    const deliveredErrors = await rows(path.join(root, 'model-errors.jsonl'))
    assert.equal(deliveredErrors.length, 1)
    assert.equal(deliveredErrors[0].isError, true)
    await run('reopen')
    const reopened = await read(path.join(root, 'reopen.json'))
    assert.deepEqual(reopened.nativeCalls, initial.nativeCalls)
    assert.deepEqual(await rows(path.join(ahp, 'wire.jsonl')), wire)
    reports.push({
      scenario,
      promptsSent: sent.length,
      nativeShapeErrorDeliveredToGlade: true,
      reconcileCalls: 0,
      collections: 0,
    })
    return
  }
  assert.equal(initial.collections.length, 1)
  assert.equal(initial.collections[0].result.output.value.status, 'unknown')
  assert.equal(
    initial.nativeCalls.filter((call: any) => call.verb === 'recover').length,
    1,
  )
  const observations = await rows(path.join(ahp, 'observations.jsonl'))
  const active = observations.find(
    (event) => event.state.activeTurn?.id === sent[0].turnId,
  )
  assert.ok(active)
  assert.equal(active.state.activeTurn.state, undefined)
  assert.deepEqual(active.state.turns, [])
  await fs.unlink(path.join(root, 'fable.json'))
  await save(path.join(root, 'neon.json'), {
    cli: '/must/not/be/executed',
    instanceId: 'another-editor',
  })
  await run('reopen')
  const reopened = await read(path.join(root, 'reopen.json'))
  assert.deepEqual(reopened.nativeCalls, initial.nativeCalls)
  await run('recheck')
  const rechecked = await read(path.join(root, 'recheck.json'))
  assert.equal(rechecked.collections.length, 2)
  assert.equal(rechecked.collections[1].result.output.value.status, 'unknown')
  assert.equal(
    rechecked.nativeCalls.filter((call: any) => call.verb === 'reconcile')
      .length,
    2,
  )
  const lateReply = `Fable finished after reopening: ${randomUUID()}`
  await fs.writeFile(path.join(ahp, 'finish-fable'), lateReply)
  await run('collect-crash')
  const laterReads = (
    await rows(path.join(root, 'native-results.jsonl'))
  ).filter((event) => event.phase === 'collect-crash')
  assert.deepEqual(
    laterReads.map((event) => [event.verb, event.result.status]),
    [
      ['result', 'unknown'],
      ['reconcile', 'accepted'],
      ['result', 'terminal'],
    ],
  )
  await run('recover-collect')
  const recovered = await read(path.join(root, 'recover-collect.json'))
  assert.equal(recovered.collections.length, 3)
  assert.equal(recovered.recoveries.length, 1)
  assert.deepEqual(
    recovered.recoveries[0].original,
    recovered.collections[2].original,
  )
  assert.deepEqual(
    recovered.recoveries[0].result,
    recovered.collections[2].result,
  )
  const operationAt = (reference: unknown) =>
    recovered.operations.find((operation: any) =>
      isDeepStrictEqual(operation.reference, reference),
    )
  const interruptedCollection = operationAt(
    recovered.collections[2].original.reference,
  )
  assert.ok(interruptedCollection.name.startsWith('pi.tool.collect_review.'))
  assert.equal(interruptedCollection.status, 'failed')
  assert.equal(interruptedCollection.replay, 'never')
  const collectionRecovery = operationAt(recovered.recoveries[0].recovery)
  assert.equal(collectionRecovery.name, 'pi.tool-recovery.v1')
  assert.equal(collectionRecovery.status, 'completed')
  assert.equal(collectionRecovery.replay, 'safe')
  await run('reopen-again')
  const again = await read(path.join(root, 'reopen-again.json'))
  assert.deepEqual(again.nativeCalls, recovered.nativeCalls)
  assert.deepEqual(again.recoveries, recovered.recoveries)
  const native = new NativeDelegation(binary, path.join(root, 'store'), {})
  const stillUncertain = await native.reconcile(accepted.neon.action)
  assert.equal(stillUncertain.status, 'uncertain')
  await fs.writeFile(path.join(ahp, 'reveal-neon'), '')
  const neon = await native.reconcile(accepted.neon.action)
  assert.ok(neon.status === 'accepted')
  const neonResult = await native.result(neon.assignment)
  assert.ok(neonResult.status === 'terminal')
  assert.equal(neonResult.turnId, sent[1].turnId)
  assert.equal(neonResult.turn.message.text, sent[1].prompt)
  assert.deepEqual(neonResult.turn.message.model, sent[1].model)
  assert.equal(
    neonResult.turn.responseParts?.[0]?.content,
    'Neon: the lost acknowledgement was reconciled.',
  )
  await save(path.join(root, 'reconciliation.json'), {
    stillUncertain,
    neon,
    neonResult,
  })
  await stop()
  const observedBeforeOfflineCollection = await rows(
    path.join(ahp, 'observations.jsonl'),
  )
  await run('repeat')
  const repeated = await read(path.join(root, 'repeat.json'))
  assert.equal(repeated.collections.length, 4)
  assert.deepEqual(
    repeated.nativeCalls
      .slice(again.nativeCalls.length)
      .map((call: any) => call.verb),
    ['result'],
    'A fresh Glade collection of retained evidence must stay offline',
  )
  assert.deepEqual(
    await rows(path.join(ahp, 'observations.jsonl')),
    observedBeforeOfflineCollection,
  )
  const exact = repeated.collections[3].result.output.value
  assert.deepEqual(exact, recovered.collections[2].result.output.value)
  assert.equal(exact.status, 'terminal')
  assert.deepEqual(exact.assignment, accepted.fable.assignment)
  assert.equal(exact.turnId, sent[0].turnId)
  assert.equal(exact.turn.id, sent[0].turnId)
  assert.equal(exact.turn.state, 'complete')
  assert.equal(exact.turn.message.text, sent[0].prompt)
  assert.deepEqual(exact.turn.message.model, sent[0].model)
  assert.equal(exact.turn.responseParts[0].content, lateReply)
  for (let attempt = 0; attempt < 2; attempt++)
    assert.deepEqual(
      await native.reconcile(accepted.fable.action),
      accepted.fable,
    )
  assert.deepEqual(
    await rows(path.join(ahp, 'wire.jsonl')),
    wire,
    'Later collection and every reopen/reconciliation must send neither prompt again',
  )
  assert.equal(wire.filter((event) => event.kind === 'createSession').length, 2)
  reports.push({
    scenario,
    promptsSent: sent.length,
    ordinaryExecutions: repeated.starts.length,
    initialActiveTurn: true,
    initialCollectionsUnknown: 2,
    laterExactResult: true,
    collectionExecutions: repeated.collections.length,
    collectionRecoveries: repeated.recoveries.length,
    secondReopenReusedRecovery: true,
    repeatedCollectionHostOffline: true,
    neonReconciledWithoutResend: true,
  })
}
console.log(`Native Glade acceptance evidence: ${parent}`)
try {
  const scenarios = [
    'recoverable',
    'interrupted-recovery',
    'missing',
    'corrupt',
    'mismatched',
    'unsupported',
    'unconfigured',
    'partial-later',
    'start-corrupt',
    'malformed-result',
  ]
  for (const scenario of selectedScenarios)
    assert.ok(scenarios.includes(scenario), `Unknown scenario: ${scenario}`)
  const results = await Promise.allSettled(
    scenarios
      .filter(
        (scenario) =>
          selectedScenarios.length === 0 ||
          selectedScenarios.includes(scenario),
      )
      .map(async (scenario) => {
        const rejected =
          scenario === 'unsupported' || scenario === 'unconfigured'
        const root = path.join(parent, scenario)
        const ahp = path.join(root, 'ahp')
        await fs.mkdir(ahp, { recursive: true })
        await fs.mkdir(path.join(root, 'workspace'))
        await fs.mkdir(path.join(root, 'home'))
        const cli = path.join(root, 'fixture-code')
        // No caller input is interpreted as shell source; this fixture path is generated locally.
        await fs.writeFile(
          cli,
          `#!/bin/sh\nexec cat '${path.join(ahp, 'endpoints.json').replaceAll("'", "'\\''")}'\n`,
          { mode: 0o700 },
        )
        for (const who of ['fable', 'neon'])
          await save(path.join(root, `${who}.json`), {
            cli,
            profile: root,
            instanceId: 'fixture',
            workspace: path.join(root, 'workspace'),
            provider: 'fixture',
            model: { id: `fixture-${who}`, thinkingLevel: 'high' },
            waitMs: 1000,
            ...(scenario === 'unsupported' && who === 'neon'
              ? {
                  pluginRoot: root,
                  pluginRevision: 'fixture',
                  requiredSkills: ['example'],
                }
              : {}),
          })
        const later = [
          'partial-later',
          'start-corrupt',
          'malformed-result',
        ].includes(scenario)
        if (later) {
          await fs.writeFile(path.join(ahp, 'delay-fable'), '')
          await fs.writeFile(path.join(ahp, 'hold-neon'), '')
        }
        let host = await startHost(ahp)
        try {
          if (later) {
            await laterScenario(root, ahp, scenario, () => stopHost(host))
            console.log(`${scenario}: passed`)
            return
          }
          await child(
            root,
            rejected ? 'initial' : 'crash',
            rejected ? scenario : 'recoverable',
          )
          const initial = rejected
            ? await read(path.join(root, 'initial.json'))
            : null
          await stopHost(host)
          const wire = await rows(path.join(ahp, 'wire.jsonl'))
          const sends = wire.filter((event) => event.kind === 'turnStarted')
          assert.deepEqual(
            sends.map((event) => event.model.id),
            rejected ? ['fixture-fable'] : ['fixture-fable', 'fixture-neon'],
          )
          assert.deepEqual(
            sends.map((event) => event.prompt),
            rejected
              ? ['Review the ownership example.']
              : [
                  'Review the ownership example.',
                  'Review the recovery example.',
                ],
          )
          assert.equal(
            wire.filter((event) => event.kind === 'createSession').length,
            rejected ? 1 : 2,
          )
          const beforeCrash = (
            await read(path.join(root, 'start-outcome.json'))
          ).output.value
          assert.equal(beforeCrash.fable.status, 'accepted')
          assert.equal(
            beforeCrash.neon.status,
            rejected ? 'rejected' : 'uncertain',
          )
          // All recovery/collection below happens with the AHP server stopped and source routes gone.
          await fs.unlink(path.join(root, 'fable.json'))
          await save(path.join(root, 'neon.json'), {
            cli: '/must/not/be/executed',
            instanceId: 'another-editor',
          })
          const record = path.join(
            root,
            'store',
            beforeCrash.fable.assignment.operation,
            'record.json',
          )
          const native = new NativeDelegation(
            binary,
            path.join(root, 'store'),
            {},
          )
          if (scenario === 'missing')
            await fs.rename(record, `${record}.withheld`)
          if (scenario === 'corrupt') {
            await fs.copyFile(record, `${record}.original`)
            await fs.writeFile(record, '{broken')
          }
          if (scenario === 'mismatched') {
            const saved = await read(record)
            await fs.copyFile(record, `${record}.original`)
            saved.original.recordedInput.fable =
              'A different request at the same identity'
            // Rust supplies the digest so this is an internally valid journal
            // whose input differs from Glade's original, not a corrupt record.
            const scratch = new NativeDelegation(
              binary,
              path.join(root, 'altered-input-store'),
              {},
            )
            const prepared = await scratch.invoke<{
              operation: string
              keys: string[]
            }>('prepare', { original: saved.original, keys: saved.keys })
            assert.equal(
              prepared.operation,
              beforeCrash.fable.assignment.operation,
            )
            assert.deepEqual(prepared.keys, ['fable', 'neon'])
            const altered = await read(
              path.join(scratch.store, prepared.operation, 'record.json'),
            )
            saved.inputDigest = altered.inputDigest
            await save(record, saved)
            const recovered = await native.recover(saved.original)
            assert.deepEqual(recovered, beforeCrash)
            await save(path.join(root, 'mismatch-validation.json'), {
              original: saved.original,
              inputDigest: saved.inputDigest,
              recovered,
            })
          }
          const variant = ['recoverable', 'interrupted-recovery'].includes(
            scenario,
          )
            ? 'recoverable'
            : scenario
          if (scenario === 'interrupted-recovery')
            await child(root, 'recover-crash', variant)
          await child(root, 'reopen', variant)
          const before = await read(path.join(root, 'reopen.json'))
          await child(root, 'reopen-again', variant)
          const after = await read(path.join(root, 'reopen-again.json'))
          const recoveryRecordsUnchanged = isDeepStrictEqual(
            after.recoveryRecords,
            before.recoveryRecords,
          )
          const recoveryExecutionsUnchanged = isDeepStrictEqual(
            after.recoveries,
            before.recoveries,
          )
          const ordinaryResultUnchanged = isDeepStrictEqual(
            after.original,
            before.original,
          )
          assert.ok(recoveryRecordsUnchanged)
          assert.ok(
            recoveryExecutionsUnchanged,
            'Second reopening must not run recovery again',
          )
          assert.ok(ordinaryResultUnchanged)
          assert.equal(after.ordinaryExecutions, before.ordinaryExecutions)
          assert.equal(after.collections, before.collections)
          assert.equal(after.ordinaryExecutions, 1)
          assert.equal(
            after.collections,
            variant === 'recoverable' || rejected ? 1 : 0,
          )
          assert.deepEqual(
            await rows(path.join(ahp, 'wire.jsonl')),
            wire,
            'No reopening may send either prompt again',
          )
          if (variant === 'recoverable' || rejected) {
            assert.equal(
              after.recoveries.length,
              rejected ? 0 : scenario === 'interrupted-recovery' ? 2 : 1,
            )
            const original = (
              await rows(path.join(root, 'executions.jsonl'))
            )[0].original
            // Same identity/input returns the saved state even with a missing or changed route.
            for (const who of ['fable', 'neon']) {
              const again = await native.invoke('start', {
                original,
                key: who,
                kind: 'start',
                target: `work-${who}`,
                config: path.join(root, `${who}.json`),
                prompt: original.recordedInput[who],
              })
              assert.deepEqual(again, beforeCrash[who])
            }
            await assert.rejects(() =>
              native.recover({
                ...original,
                recordedInput: { ...original.recordedInput, note: 'changed' },
              }),
            )
            const exact = await native.result(beforeCrash.fable.assignment)
            assert.equal(exact.status, 'terminal')
            if (exact.status === 'terminal')
              assert.equal(exact.turnId, sends[0].turnId)
            // Reconcile resumes observation on the pinned route after the remote turn becomes visible.
            if (rejected) {
              assert.deepEqual(
                await native.reconcile(beforeCrash.neon.action),
                beforeCrash.neon,
              )
            } else {
              host = await startHost(ahp)
              const stillUnknown = await native.reconcile(
                beforeCrash.neon.action,
              )
              assert.equal(stillUnknown.status, 'uncertain')
              await fs.writeFile(path.join(ahp, 'reveal-neon'), '')
              const accepted = await native.reconcile(beforeCrash.neon.action)
              assert.ok(
                accepted.status === 'accepted',
                'The revealed Neon turn must reconcile to an accepted assignment',
              )
              const exact = await native.result(accepted.assignment)
              assert.ok(
                exact.status === 'terminal',
                'The reconciled Neon assignment must retain its terminal result',
              )
              const sent = sends.find(
                (event) => event.model.id === 'fixture-neon',
              )
              assert.ok(sent)
              assert.deepEqual(exact.assignment, accepted.assignment)
              assert.equal(exact.turnId, sent.turnId)
              assert.equal(exact.turn.id, sent.turnId)
              assert.equal(exact.turn.state, 'complete')
              assert.equal(exact.chat, sent.chat)
              assert.equal(exact.turn.message.text, sent.prompt)
              assert.deepEqual(exact.turn.message.model, sent.model)
              assert.deepEqual(exact.turn.responseParts, [
                {
                  kind: 'markdown',
                  content: 'Neon: the lost acknowledgement was reconciled.',
                },
              ])
              assert.deepEqual(
                await rows(path.join(ahp, 'wire.jsonl')),
                wire,
                'Reconciliation must only observe',
              )
              await save(path.join(root, 'reconciliation.json'), {
                stillUnknown,
                accepted,
                exact,
              })
            }
          }
          const completedRecoveries = after.recoveryRecords.filter(
            (record: { status: string }) => record.status === 'completed',
          ).length
          const failedRecoveries = after.recoveryRecords.filter(
            (record: { status: string }) => record.status === 'failed',
          ).length
          reports.push({
            scenario,
            promptsSent: sends.length,
            ordinaryExecutions: after.ordinaryExecutions,
            collections: after.collections,
            recoveryExecutions: after.recoveries.length,
            completedRecoveries,
            failedRecoveries,
            secondReopenReusedCompletedRecovery:
              completedRecoveries > 0
                ? recoveryRecordsUnchanged && recoveryExecutionsUnchanged
                : null,
            secondReopenReusedFailedRecovery:
              failedRecoveries > 0
                ? recoveryRecordsUnchanged && recoveryExecutionsUnchanged
                : null,
            secondReopenReusedOrdinaryResult:
              after.original.status === 'completed'
                ? ordinaryResultUnchanged &&
                  after.ordinaryExecutions === before.ordinaryExecutions
                : null,
            recoveryHostOffline:
              after.recoveries.length > 0
                ? (initial?.recoveries.length ?? 0) === 0
                : null,
            collectionHostOffline:
              after.collections > 0 ? (initial?.collections ?? 0) === 0 : null,
          })
          console.log(`${scenario}: passed`)
        } finally {
          await stopHost(host)
        }
      }),
  )
  for (const result of results) {
    if (result.status === 'rejected') throw result.reason
  }
  await save(path.join(parent, 'acceptance.json'), {
    passed: true,
    reports,
    limits: [
      'Controlled AHP peer, not live provider qualification',
      'Unix host fixture',
      'Known exited fixture writer lock manually moved',
      'Plugin-serving starts remain unsupported',
    ],
  })
} finally {
  if (evidenceArg) {
    const destination = path.resolve(evidenceArg, path.basename(parent))
    await fs.cp(parent, destination, {
      recursive: true,
      filter: (source) =>
        !source.includes('/node_modules') && !source.endsWith('/ahp.sock'),
    })
    console.log(`Preserved evidence: ${destination}`)
  }
}
