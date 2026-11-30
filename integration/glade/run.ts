import assert from 'node:assert/strict'
import { spawn, type ChildProcess } from 'node:child_process'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { isDeepStrictEqual } from 'node:util'
import { NativeDelegation } from './native.ts'

const [gladeArg, evidenceArg] = process.argv.slice(2)
assert.ok(
  gladeArg,
  'Usage: node integration/glade/run.ts <built-glade-root> [evidence-directory]',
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
async function rows(file: string) {
  return (await fs.readFile(file, 'utf8'))
    .split('\n')
    .filter(Boolean)
    .map((line) => JSON.parse(line))
}
async function command(
  executable: string,
  args: string[],
  log: string,
  env?: NodeJS.ProcessEnv,
) {
  const proc = spawn(executable, args, {
    env,
    stdio: ['ignore', 'pipe', 'pipe'],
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
  ['--test', path.join(moduleRoot, 'native.test.ts')],
  path.join(parent, 'bridge-tests.log'),
)
assert.equal(bridgeTests.code, 0, bridgeTests.output)
async function child(root: string, phase: string, variant: string) {
  const result = await command(
    process.execPath,
    [path.join(moduleRoot, 'fixture.ts'), phase, root, binary, variant],
    path.join(root, `${phase}.log`),
    {
      PATH: process.env.PATH,
      HOME: path.join(root, 'home'),
      PI_CODING_AGENT_DIR: path.join(root, 'pi'),
      LANG: 'C.UTF-8',
    },
  )
  assert.equal(
    result.code,
    phase === 'crash' ? 73 : phase === 'recover-crash' ? 74 : 0,
    result.output,
  )
  if (phase === 'crash' || phase === 'recover-crash') {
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
  ]
  const results = await Promise.allSettled(
    scenarios.map(async (scenario) => {
      const rejected = scenario === 'unsupported' || scenario === 'unconfigured'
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
      let host = await startHost(ahp)
      try {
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
            : ['Review the ownership example.', 'Review the recovery example.'],
        )
        assert.equal(
          wire.filter((event) => event.kind === 'createSession').length,
          rejected ? 1 : 2,
        )
        const beforeCrash = (await read(path.join(root, 'start-outcome.json')))
          .output.value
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
          const original = (await rows(path.join(root, 'executions.jsonl')))[0]
            .original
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
            const stillUnknown = await native.reconcile(beforeCrash.neon.action)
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
