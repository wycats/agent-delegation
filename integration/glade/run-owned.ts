import assert from 'node:assert/strict'
import { spawn, type ChildProcess } from 'node:child_process'
import { createHash, randomUUID } from 'node:crypto'
import fs from 'node:fs/promises'
import path from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { NativeDelegation, type ActionRef } from './native.ts'

const [gladeArg, evidenceArg, scenario = 'concurrent'] = process.argv.slice(2)
assert.ok(
  [
    'concurrent',
    'caller-killed',
    'caller-killed-mid-launch',
    'owner-killed',
    'host-disconnected',
    'missing-required-skill',
    'create-session-refused',
    'approval-policy-unavailable',
    'uncertain-reconcile',
    'uncertain-observer',
    'bad-evidence',
    'health-write-failure',
    'reconnect',
    'provider-failed',
    'pause-before-create',
    'pause-before-send',
    'host-local-settlement',
    'quiet-active',
  ].includes(scenario),
)
assert.ok(
  gladeArg,
  'Usage: node integration/glade/run-owned.ts <built-glade-root> [evidence-directory]',
)
assert.notEqual(
  process.platform,
  'win32',
  'Controlled owner fixture uses Unix sockets',
)
const glade = path.resolve(gladeArg),
  repo = path.resolve(import.meta.dirname, '../..')
const binary = path.join(repo, 'target/debug/agent-delegation'),
  hostBinary = path.join(repo, 'target/debug/examples/managed_host')
const root = await fs.mkdtemp('/tmp/glade-owned-'),
  moduleRoot = path.join(root, 'module'),
  ahp = path.join(root, 'ahp')
const read = async (file: string) =>
  JSON.parse(await fs.readFile(file, 'utf8'))
const save = (file: string, value: unknown) =>
  fs.writeFile(file, JSON.stringify(value, null, 2))
async function treeDigest(directory: string): Promise<string> {
  const hash = createHash('sha256')
  async function visit(dir: string) {
    for (const entry of (await fs.readdir(dir, { withFileTypes: true })).sort(
      (a, b) => a.name.localeCompare(b.name),
    )) {
      const file = path.join(dir, entry.name)
      hash.update(path.relative(directory, file))
      if (entry.isDirectory()) await visit(file)
      else if (entry.isFile()) hash.update(await fs.readFile(file))
    }
  }
  await visit(directory)
  return hash.digest('hex')
}
async function rows(file: string, live = false): Promise<any[]> {
  try {
    const body = await fs.readFile(file, 'utf8')
    const text = live ? body.slice(0, body.lastIndexOf('\n') + 1) : body
    return text
      .split('\n')
      .filter(Boolean)
      .map((line) => JSON.parse(line))
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === 'ENOENT') return []
    throw error
  }
}
async function wait<T>(
  description: string,
  read: () => Promise<T>,
  done: (value: T) => boolean,
  ms = 45_000,
): Promise<T> {
  const until = Date.now() + ms
  let value: T
  do {
    value = await read()
    if (done(value)) return value
    await delay(75)
  } while (Date.now() < until)
  throw new Error(`Timed out: ${description}; last ${JSON.stringify(value)}`)
}
async function command(
  executable: string,
  args: string[],
  name: string,
  env: NodeJS.ProcessEnv = process.env,
) {
  const proc = spawn(executable, args, {
    env,
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  let output = ''
  proc.stdout.setEncoding('utf8')
  proc.stderr.setEncoding('utf8')
  proc.stdout.on('data', (text) => (output += text))
  proc.stderr.on('data', (text) => (output += text))
  const timer = setTimeout(() => proc.kill('SIGKILL'), 120_000)
  try {
    const code = await new Promise<number | null>((resolve, reject) => {
      proc.once('error', reject)
      proc.once('close', resolve)
    })
    await fs.writeFile(path.join(root, name + '.log'), output)
    assert.equal(code, 0, output)
    return { pid: proc.pid, code }
  } finally {
    clearTimeout(timer)
  }
}
for (const dir of [
  moduleRoot,
  ahp,
  path.join(root, 'workspace'),
  path.join(root, 'home'),
  path.join(root, 'plugin/skills/late-rule'),
])
  await fs.mkdir(dir, { recursive: true })
for (const file of await fs.readdir(import.meta.dirname))
  if (file.endsWith('.ts') || file.endsWith('.json'))
    await fs.copyFile(
      path.join(import.meta.dirname, file),
      path.join(moduleRoot, file),
    )
for (const [target, name] of [
  [glade, '@vercel/glade'],
  [path.join(glade, 'node_modules/zod'), 'zod'],
  [path.join(glade, 'node_modules/@types/node'), '@types/node'],
]) {
  const file = path.join(moduleRoot, 'node_modules', name!)
  await fs.mkdir(path.dirname(file), { recursive: true })
  await fs.symlink(target!, file)
}
const quote = (s: string) => `'${s.replaceAll("'", "'\\''")}'`
const cli = path.join(root, 'fixture-code')
await fs.writeFile(
  cli,
  `#!/bin/sh\nexec cat ${quote(path.join(ahp, 'endpoints.json'))}\n`,
  { mode: 0o700 },
)
await save(path.join(root, 'plugin/plugin.json'), {
  name: 'managed-skills',
  version: '1.0.0',
  description: 'Late skill-service fixture',
  skills: './skills',
})
await fs.writeFile(
  path.join(root, 'plugin/skills/late-rule/SKILL.md'),
  '---\nname: late-rule\ndescription: Apply the current late rule.\n---\nNo completion token is available yet.\n',
)
await save(path.join(root, 'route.json'), {
  cli,
  profile: root,
  instanceId: 'fixture',
  workspace: path.join(root, 'workspace'),
  provider: 'copilotcli',
  model: { id: 'fixture-fable', thinkingLevel: 'high' },
  sessionPolicy: {
    isolation: 'folder',
    mode: 'interactive',
    autoApprove: 'autoApprove',
  },
  pluginRoot: path.join(root, 'plugin'),
  pluginRevision: 'owned-fixture',
  pluginName: 'managed-skills',
  requiredSkills: ['late-rule'],
  waitMs: 1000,
})
let host: ChildProcess | undefined,
  hostOutput = ''
let restoreHealth: (() => Promise<void>) | undefined
const native = new NativeDelegation(binary, path.join(root, 'store'), {
  'work-fable': path.join(root, 'route.json'),
})
const secondNative = new NativeDelegation(binary, path.join(root, 'store-second'), {
  'work-fable': path.join(root, 'route.json'),
})
const owners = new Map<number, ActionRef>()
const pauseScenario =
  scenario === 'pause-before-create' || scenario === 'pause-before-send'
const control = path.join(root, 'admission-control')
let admissionStep = 0
async function admission(verb: string, request?: unknown) {
  const name = `admission-${++admissionStep}-${verb}`
  const args = ['ahp', 'admission', verb, control]
  if (request !== undefined) {
    const file = path.join(root, name + '.json')
    await save(file, request)
    args.push(file)
  }
  await command(binary, args, name)
  return read(path.join(root, name + '.log'))
}
async function child(phase: string) {
  return command(
    process.execPath,
    [path.join(moduleRoot, 'owned-fixture.ts'), phase, root, binary],
    phase,
    {
      PATH: process.env.PATH,
      HOME: path.join(root, 'home'),
      PI_CODING_AGENT_DIR: path.join(root, 'pi'),
      LANG: 'C.UTF-8',
    },
  )
}
async function killCallerGroup(midLaunch = false) {
  const phase = midLaunch ? 'first-mid-launch' : 'first-suspend'
  const proc = spawn(
    process.execPath,
    [path.join(moduleRoot, 'owned-fixture.ts'), phase, root, binary],
    {
      detached: true,
      stdio: ['ignore', 'pipe', 'pipe'],
      env: {
        PATH: process.env.PATH,
        HOME: path.join(root, 'home'),
        PI_CODING_AGENT_DIR: path.join(root, 'pi'),
        LANG: 'C.UTF-8',
      },
    },
  )
  let output = ''
  proc.stdout.on('data', (text) => (output += text))
  proc.stderr.on('data', (text) => (output += text))
  const closed = new Promise<void>((resolve, reject) => {
    proc.once('error', reject)
    proc.once('close', () => resolve())
  })
  const ready = await wait<{ pid: number } | null>(
    midLaunch
      ? 'first Glade caller still launching at group exit'
      : 'first Glade caller accepted before group exit',
    async () => {
      assert.equal(proc.exitCode, null, output)
      try {
        if (midLaunch) {
          const held = await rows(
            path.join(ahp, 'held-create-sessions.jsonl'),
            true,
          )
          return held.length ? { pid: proc.pid! } : null
        }
        return await read(path.join(root, 'first-suspend-ready.json'))
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code === 'ENOENT') return null
        throw error
      }
    },
    Boolean,
  )
  assert.ok(proc.pid)
  assert.ok(ready)
  assert.equal(ready.pid, proc.pid)
  process.kill(-proc.pid, 'SIGKILL')
  await closed
  assert.equal(proc.signalCode, 'SIGKILL')
  await fs.writeFile(path.join(root, `${phase}.log`), output)
  const lock = path.join(root, 'caller-first/.writer.lock')
  assert.equal((await read(lock)).pid, proc.pid)
  await fs.rename(lock, path.join(root, 'verified-exited-glade-writer.lock'))
  return { pid: proc.pid, code: proc.exitCode, signal: proc.signalCode }
}
async function stopHost() {
  if (!host || host.exitCode !== null || host.signalCode !== null) return
  const exited = new Promise<void>((resolve) =>
    host!.once('exit', () => resolve()),
  )
  host.kill('SIGTERM')
  await exited
}
console.log(`Managed Glade acceptance evidence: ${root}`)
async function acceptance() {
  await command(
    path.join(glade, 'node_modules/.bin/tsc'),
    ['-p', path.join(moduleRoot, 'tsconfig.json')],
    'typecheck',
  )
  await command(
    process.execPath,
    [
      '--test',
      path.join(moduleRoot, 'native.test.ts'),
      path.join(moduleRoot, 'managed-author.test.ts'),
    ],
    'bridge-tests',
    { ...process.env, AGENT_DELEGATION_BINARY: binary },
  )
  host = spawn(hostBinary, [ahp], { stdio: ['ignore', 'pipe', 'pipe'] })
  host.stdout?.on('data', (b) => (hostOutput += b))
  host.stderr?.on('data', (b) => (hostOutput += b))
  await wait(
    'peer ready',
    async () => {
      assert.equal(host!.exitCode, null, hostOutput)
      try {
        await fs.access(path.join(ahp, 'ready'))
        return true
      } catch {
        return false
      }
    },
    Boolean,
  )
  let admissionState: any
  if (pauseScenario) {
    const configured = await admission('configure', {
      version: 1,
      scopeId: 'controlled-owned-runtime',
      stores: [native.store, secondNative.store],
    })
    assert.equal(configured.state, 'paused')
    assert.equal(configured.revision, 0)
    admissionState = await admission('resume', {
      expectedRevision: configured.revision,
      pauseId: configured.pause.id,
    })
    assert.equal(admissionState.state, 'open')
    await save(path.join(root, 'caller-input.json'), {
      target: 'work-fable',
      independentStores: true,
      prompts: {
        first: 'Apply late-rule to the first example.',
        second: 'Apply late-rule to the independent second example.',
      },
    })
  }
  const expectedSetupFailure =
    scenario === 'missing-required-skill'
      ? {
          phase: 'load-skills',
          code: 'required-skills-unavailable',
          rpcCode: null,
        }
      : scenario === 'create-session-refused'
        ? {
            phase: 'create-session',
            code: 'managed-settings-timeout',
            rpcCode: -32603,
          }
        : scenario === 'approval-policy-unavailable'
          ? {
              phase: 'verify-session',
              code: 'approval-policy-unavailable',
              rpcCode: null,
            }
          : null
  const expectedStartReason =
    scenario === 'missing-required-skill'
      ? 'Required skill loading failed: the required skills could not be verified. No prompt was sent.'
      : scenario === 'approval-policy-unavailable'
        ? 'Session verification failed: the editor did not grant the requested full approval policy. No prompt was sent.'
        : 'Session creation failed: the editor reported that its organization settings did not load in time. No prompt was sent.'
  if (expectedSetupFailure) {
    await fs.writeFile(path.join(ahp, scenario), '')
    await save(path.join(root, 'caller-input.json'), {
      target: 'work-fable',
      prompts: {
        first: 'Apply late-rule to the first example.',
        second: 'Apply late-rule to the second example.',
      },
      expectedStartOutcome: 'not-dispatched',
      expectedSetupFailure,
      expectedStartReason,
    })
  }
  const freshObserver = scenario === 'uncertain-observer'
  if (scenario === 'uncertain-reconcile' || freshObserver)
    await fs.writeFile(path.join(ahp, 'hide-review-1'), '')
  if (freshObserver)
    await save(path.join(root, 'caller-input.json'), {
      target: 'work-fable',
      prompts: {
        first: 'Apply late-rule to the first example.',
        second: 'Apply late-rule to the second example.',
      },
      legacyTools: true,
    })
  const midLaunch = scenario === 'caller-killed-mid-launch'
  if (midLaunch) await fs.writeFile(path.join(ahp, 'hold-create-session'), '')
  const caller1 =
    scenario === 'caller-killed' || midLaunch
      ? await killCallerGroup(midLaunch)
      : await child('first')
  if (midLaunch) {
    assert.equal(
      (await rows(path.join(root, 'tool-results.jsonl'))).length,
      0,
    )
    const calls = await rows(path.join(root, 'native-calls.jsonl'))
    const launch = calls.filter((call) => call.verb === 'launch')
    assert.equal(launch.length, 1)
    const expected = (await native.recover(launch[0].request.original))
      .review!
    const status = await native.status(expected.action)
    assert.ok(status.owner.pid)
    owners.set(status.owner.pid, expected.action)
    await fs.unlink(path.join(ahp, 'hold-create-session'))
    await wait(
      'same detached owner accepts after the launching caller is killed',
      () => native.status(expected.action),
      (status) => status.submission.status === 'accepted',
    )
    await child('resume-first')
    const recoveries = await rows(path.join(root, 'recoveries.jsonl'))
    assert.equal(recoveries.length, 1)
    assert.equal(recoveries[0].name, 'start_review')
    assert.deepEqual(recoveries[0].original, launch[0].request.original)
    const recovered = await rows(path.join(root, 'recovery-results.jsonl'))
    assert.equal(recovered.length, 1)
    assert.equal(recovered[0].result.output.value.status, 'accepted')
    assert.deepEqual(recovered[0].result.output.value.action, expected.action)
    assert.deepEqual(
      (await rows(path.join(root, 'native-calls.jsonl')))
        .filter((call) => call.phase === 'resume-first')
        .map((call) => call.verb),
      ['recover'],
    )
  }
  const first = await read(path.join(root, 'first-reference.json'))
  if (expectedSetupFailure) {
    assert.equal(first.status, 'not-dispatched')
    assert.equal(first.reason, expectedStartReason)
    const status = await native.status(first.action)
    assert.deepEqual(status.owner.setupFailure, expectedSetupFailure)
    assert.equal(status.owner.state, 'stopped')
    assert.equal(status.owner.transportConnected, false)
    assert.equal(status.owner.skills, 'unavailable')
    const wire = await rows(path.join(ahp, 'wire.jsonl'))
    const creates = scenario === 'create-session-refused' ? 0 : 1
    assert.equal(
      wire.filter((e) => e.kind === 'createSession').length,
      creates,
    )
    assert.equal(wire.filter((e) => e.kind === 'turnStarted').length, 0)
    const refusals = await rows(path.join(ahp, 'refusals.jsonl'))
    if (scenario === 'create-session-refused') {
      assert.equal(refusals.length, 1)
      assert.equal(refusals[0].method, 'createSession')
      assert.equal(refusals[0].sessions, 0)
    }
    const inspection = (
      await rows(path.join(root, 'tool-results.jsonl'))
    ).find((tool) => tool.name === 'inspect_review')
    assert.ok(
      inspection,
      'The Glade caller must inspect the exact diagnostic',
    )
    assert.deepEqual(
      inspection.result.output.value.owner.setupFailure,
      expectedSetupFailure,
    )
    assert.ok(!JSON.stringify(inspection).includes('private-host-diagnostic'))
    const calls = await rows(path.join(root, 'native-calls.jsonl'))
    await child('reopen-first')
    assert.deepEqual(await rows(path.join(root, 'native-calls.jsonl')), calls)
    assert.deepEqual(await rows(path.join(ahp, 'wire.jsonl')), wire)
    assert.deepEqual(await rows(path.join(ahp, 'refusals.jsonl')), refusals)
    const report = {
      passed: true,
      scenario,
      outcome: first.status,
      setupFailure: expectedSetupFailure,
      diagnosticVisibleThroughGlade: true,
      rawHostDetailNotReturned: true,
      promptsSent: 0,
      creates,
      createAttempts: 1,
      reopenedWithoutResend: true,
    }
    await save(path.join(root, 'acceptance.json'), report)
    console.log(JSON.stringify(report))
    return
  }
  if (scenario === 'uncertain-reconcile' || freshObserver) {
    assert.equal(first.status, 'uncertain')
    const status = await native.status(first.action)
    assert.equal(status.owner.state, 'running')
    assert.equal(status.owner.skills, 'serving')
    assert.equal(status.observation.state, 'unknown')
    assert.ok(status.owner.pid)
    owners.set(status.owner.pid, first.action)
    const skill = `---\nname: late-rule\ndescription: Apply the current late rule.\n---\nUse the uncertain review token ${randomUUID()}.\n`
    await fs.writeFile(
      path.join(root, 'plugin/skills/late-rule/SKILL.md'),
      skill,
    )
    await fs.writeFile(path.join(ahp, 'read-review-1'), skill)
    const resources = await wait(
      'uncertain owner still serves after caller exit',
      () => rows(path.join(ahp, 'resources.jsonl'), true),
      (events) =>
        events.some((e) => e.kind === 'response' && e.phase === 'late'),
    )
    assert.equal(
      resources.find((e) => e.kind === 'response' && e.phase === 'late').body,
      skill,
    )
    const wire = await rows(path.join(ahp, 'wire.jsonl'))
    const start = wire.find((e) => e.kind === 'turnStarted')
    assert.equal(wire.filter((e) => e.kind === 'createSession').length, 1)
    assert.equal(wire.filter((e) => e.kind === 'turnStarted').length, 1)
    process.kill(status.owner.pid, 'SIGKILL')
    await wait(
      'uncertain owner has exited',
      () => native.status(first.action),
      (s) => s.owner.state === 'needs-recovery',
    )
    const calls = await rows(path.join(root, 'native-calls.jsonl'))
    await child('reopen-first')
    assert.deepEqual(await rows(path.join(root, 'native-calls.jsonl')), calls)
    const originalCallerDigest = await treeDigest(
      path.join(root, 'caller-first'),
    )
    if (!freshObserver)
      await fs.writeFile(path.join(ahp, 'finish-review-1'), '')
    await fs.unlink(path.join(ahp, 'hide-review-1'))
    await child(freshObserver ? 'recover-first' : 'reconcile-first')
    const recovered = await read(
      path.join(
        root,
        freshObserver ? 'observer-reconciled.json' : 'first-reconciled.json',
      ),
    )
    assert.equal(recovered.status, 'accepted')
    assert.deepEqual(recovered.action, first.action)
    assert.deepEqual(recovered.assignment, first.action)
    if (freshObserver) {
      const early = (await rows(path.join(root, 'tool-results.jsonl'))).find(
        (r) => r.name === 'collect_review',
      )
      assert.equal(early.result.output.value.status, 'unknown')
      await fs.writeFile(path.join(ahp, 'finish-review-1'), '')
      await child('collect-recovered')
    }
    const retained = await native.result(recovered.assignment)
    assert.equal(retained.status, 'terminal')
    assert.ok(retained.status === 'terminal')
    assert.equal(retained.turnId, start.turnId)
    assert.deepEqual(retained.turn.message.model, {
      id: 'fixture-fable',
      config: { reasoningEffort: 'high' },
    })
    assert.equal(
      retained.turn.responseParts?.[0]?.content,
      `review-1 used the late skill: ${skill}`,
    )
    await stopHost()
    await fs.unlink(path.join(root, 'route.json'))
    await child(freshObserver ? 'collect-recovered-again' : 'offline-first')
    const collected = (
      await rows(path.join(root, 'tool-results.jsonl'))
    ).filter((r) => r.name === 'collect_review')
    assert.equal(collected.length, freshObserver ? 3 : 1)
    for (const result of freshObserver ? collected.slice(1) : collected)
      assert.deepEqual(result.result.output.value, retained)
    const settledCalls = await rows(path.join(root, 'native-calls.jsonl'))
    await child(freshObserver ? 'reopen-observer' : 'reopen-first')
    assert.deepEqual(
      await rows(path.join(root, 'native-calls.jsonl')),
      settledCalls,
    )
    assert.equal(settledCalls.filter((c) => c.verb === 'launch').length, 1)
    assert.equal(
      settledCalls.filter((c) => c.verb === 'reconcile').length,
      freshObserver ? 3 : 1,
    )
    if (freshObserver)
      assert.equal(
        await treeDigest(path.join(root, 'caller-first')),
        originalCallerDigest,
      )
    assert.deepEqual(await rows(path.join(ahp, 'wire.jsonl')), wire)
    const report = {
      passed: true,
      scenario,
      initialOutcome: first.status,
      uncertaintyVisibleThroughGlade: true,
      callerExited: true,
      skillsReadAfterCallerExit: true,
      ownerExitedBeforeReconciliation: true,
      acceptedReferenceRecoveredThroughGlade: true,
      normalizedReasoningRetained: true,
      exactTurnId: retained.turnId,
      creates: 1,
      promptsSent: 1,
      ordinaryLaunchCalls: 1,
      reconciliationCalls: freshObserver ? 3 : 1,
      freshObserver,
      originalCallerUnchanged: freshObserver ? true : null,
      collectedAfterPending: freshObserver ? true : null,
      offlineCollection: true,
      reopenResends: 0,
    }
    await save(path.join(root, 'acceptance.json'), report)
    console.log(JSON.stringify(report))
    return
  }
  assert.equal(first.status, 'accepted')
  const status1 = await native.status(first.action)
  assert.equal(status1.owner.state, 'running')
  assert.equal(status1.owner.skills, 'serving')
  assert.equal(status1.observation.state, 'active')
  assert.ok(status1.owner.pid)
  owners.set(status1.owner.pid, first.action)
  assert.notEqual(status1.owner.pid, caller1.pid)
  assert.equal((await native.result(first.assignment)).status, 'unknown')
  if (
    pauseScenario ||
    scenario === 'host-local-settlement' ||
    scenario === 'quiet-active'
  ) {
    const baseInput = {
      target: 'work-fable',
      independentStores: pauseScenario,
      prompts: {
        first: 'Apply late-rule to the first example.',
        second: 'Apply late-rule to the independent second example.',
      },
    }
    let refused: any
    if (pauseScenario) {
      await save(path.join(root, 'caller-input.json'), {
        ...baseInput,
        expectedStartOutcome: 'not-dispatched',
        expectedSetupFailure: {
          phase: 'admission',
          code: 'admission-paused',
          rpcCode: null,
        },
      })
      let pending: ReturnType<typeof child> | undefined
      let heldCreate: any
      if (scenario === 'pause-before-send') {
        await fs.writeFile(path.join(ahp, 'hold-create-session'), '')
        pending = child('second')
        // Retain rejection until awaited below; do not leave an unhandled promise.
        void pending.catch(() => {})
        const held = await wait(
          'second session create reply is held before admission pauses',
          () => rows(path.join(ahp, 'held-create-sessions.jsonl'), true),
          (events) => events.length === 1,
        )
        heldCreate = held[0]
        const beforePause = await rows(path.join(ahp, 'wire.jsonl'))
        const creates = beforePause.filter((e) => e.kind === 'createSession')
        assert.equal(creates.length, 2)
        assert.equal(heldCreate.session, creates[1].session)
        assert.notEqual(heldCreate.session, creates[0].session)
        assert.equal(beforePause.filter((e) => e.kind === 'turnStarted').length, 1)
      }
      const paused = await admission('pause', {
        expectedRevision: admissionState.revision,
        pauseId: randomUUID(),
        reason: 'Controlled explicit pause while accepted work continues.',
      })
      assert.equal(paused.state, 'paused')
      assert.equal(paused.revision, admissionState.revision + 1)
      admissionState = paused
      if (pending) {
        // Pause has acknowledged while the create reply is still held.
        await fs.access(path.join(ahp, 'hold-create-session'))
        await save(path.join(root, 'pause-before-send.json'), {
          heldCreate,
          acknowledgedPause: paused,
          createReplyStillHeld: true,
          promptsBeforeReplyRelease: (await rows(path.join(ahp, 'wire.jsonl')))
            .filter((e) => e.kind === 'turnStarted').length,
        })
        await fs.unlink(path.join(ahp, 'hold-create-session'))
        await pending
      } else await child('second')
      refused = await read(path.join(root, 'second-reference.json'))
      assert.equal(refused.status, 'not-dispatched')
      const stopped = await secondNative.status(refused.action)
      assert.deepEqual(stopped.owner.setupFailure, {
        phase: 'admission',
        code: 'admission-paused',
        rpcCode: null,
      })
      assert.equal(stopped.owner.state, 'stopped')
      const refusalInspection = (
        await rows(path.join(root, 'tool-results.jsonl'))
      ).find((entry) => entry.phase === 'second' && entry.name === 'inspect_review')
      assert.ok(refusalInspection, 'Glade must inspect the refused second action')
      assert.deepEqual(refusalInspection.result.output.value.submission, refused)
      assert.deepEqual(
        refusalInspection.result.output.value.owner.setupFailure,
        stopped.owner.setupFailure,
      )
      const mutations = await rows(path.join(ahp, 'wire.jsonl'))
      assert.equal(
        mutations.filter((e) => e.kind === 'createSession').length,
        scenario === 'pause-before-send' ? 2 : 1,
      )
      assert.equal(mutations.filter((e) => e.kind === 'turnStarted').length, 1)
    }
    const partial =
      'I have examined the ownership boundary; the original review is unfinished.'
    if (scenario === 'host-local-settlement') {
      await fs.writeFile(path.join(ahp, 'progress-review-1'), partial)
      await wait(
        'partial exact-turn evidence is observed',
        () => native.status(first.action),
        (s) =>
          s.observation.lastChangedAt !== status1.observation.lastChangedAt,
      )
    }
    const quietStarted = Date.now()
    let quietObservationDurationMs: number | null = null
    const before = await native.status(first.action)
    await save(path.join(root, 'caller-input.json'), {
      ...baseInput,
      expectedObservation: {
        state: 'active',
        localSettlement: null,
        lastChangedAt: before.observation.lastChangedAt,
      },
    })
    await child('inspect-first-slice')
    if (scenario === 'quiet-active') {
      const later = await wait(
        'quiet exact turn is observed again',
        () => native.status(first.action),
        (s) => s.observation.observedAt !== before.observation.observedAt,
      )
      assert.equal(
        later.observation.lastChangedAt,
        before.observation.lastChangedAt,
      )
      assert.deepEqual(later.submission, first)
      assert.equal(later.owner.pid, status1.owner.pid)
      assert.equal(later.owner.transportConnected, true)
      assert.deepEqual(later.provider, {
        state: 'unknown',
        reason: 'no-provider-health-signal',
      })
      assert.equal((await native.result(first.assignment)).status, 'unknown')
      await child('inspect-first-slice-again')
      quietObservationDurationMs = Date.now() - quietStarted
    }
    const rule = `---\nname: late-rule\ndescription: Apply the current rule.\n---\nUse the retained token ${randomUUID()}.\n`
    await fs.writeFile(
      path.join(root, 'plugin/skills/late-rule/SKILL.md'),
      rule,
    )
    await fs.writeFile(path.join(ahp, 'read-review-1'), rule)
    const resources = await wait(
      'accepted owner serves after callers exit and any pause',
      () => rows(path.join(ahp, 'resources.jsonl'), true),
      (events) =>
        events.some((e) => e.kind === 'response' && e.phase === 'late'),
    )
    assert.equal(
      resources.find((e) => e.kind === 'response' && e.phase === 'late').body,
      rule,
    )
    const serving = await native.status(first.action)
    assert.equal(serving.owner.pid, status1.owner.pid)
    assert.deepEqual(serving.submission, first)
    const callsBeforeReopen = await rows(path.join(root, 'native-calls.jsonl'))
    await child('reopen-first')
    if (pauseScenario) await child('reopen-second')
    assert.deepEqual(
      await rows(path.join(root, 'native-calls.jsonl')),
      callsBeforeReopen,
    )
    const settlement =
      scenario === 'host-local-settlement'
        ? {
            version: 1,
            reason: 'configuration-failure',
            abortAcknowledgement: 'timed-out',
            remoteOutcome: 'unconfirmed',
            sessionReuse: 'quarantined',
          }
        : null
    await fs.writeFile(
      path.join(
        ahp,
        scenario === 'host-local-settlement'
          ? 'local-settlement-review-1'
          : 'finish-review-1',
      ),
      '',
    )
    const terminal = await wait(
      'exact original result retained without a caller',
      () => native.result(first.assignment),
      (r) => r.status === 'terminal',
    )
    assert.ok(terminal.status === 'terminal')
    assert.deepEqual(terminal.localSettlement, settlement)
    assert.equal(terminal.turn.state, settlement ? 'error' : 'complete')
    if (settlement) {
      assert.equal(terminal.turn.responseParts?.[0]?.content, partial)
      const error = terminal.turn.responseParts?.find(
        (part) => part.kind === 'error',
      )
      assert.deepEqual(
        (error?.error as any)?._meta['vscode.copilot.localSettlement'],
        settlement,
      )
      assert.ok(error)
      assert.equal(Object.hasOwn(error, 'resumable'), false)
    }
    const stopped = await wait(
      'owner stops after exact terminal retention',
      () => native.status(first.action),
      (s) => s.owner.state === 'stopped',
    )
    assert.deepEqual(stopped.observation.localSettlement, settlement)
    assert.equal(stopped.observation.turnId, terminal.turnId)
    await save(path.join(root, 'caller-input.json'), {
      ...baseInput,
      expectedLocalSettlement: settlement,
      expectedObservation: { state: 'terminal', localSettlement: settlement },
    })
    await child('inspect-first-slice-terminal')
    await child('collect-original')
    if (pauseScenario) {
      assert.deepEqual(await admission('status'), admissionState)
      admissionState = await admission('resume', {
        expectedRevision: admissionState.revision,
        pauseId: admissionState.pause.id,
      })
      assert.equal(admissionState.state, 'open')
      await child('reconcile-refused')
      assert.deepEqual(await secondNative.reconcile(refused.action), refused)
    }
    const wire = await rows(path.join(ahp, 'wire.jsonl'))
    assert.equal(wire.filter((e) => e.kind === 'turnStarted').length, 1)
    assert.equal(wire.filter((e) => e.kind === 'activeClientSet').length, 0)
    assert.equal(
      terminal.turnId,
      wire.find((e) => e.kind === 'turnStarted').turnId,
    )
    await stopHost()
    await child('collect-original-offline')
    const collections = (
      await rows(path.join(root, 'tool-results.jsonl'))
    ).filter((entry) => entry.name === 'collect_review')
    assert.equal(collections.length, 2)
    for (const entry of collections)
      assert.deepEqual(entry.result.output.value, terminal)
    const calls = await rows(path.join(root, 'native-calls.jsonl'))
    if (pauseScenario) {
      assert.notEqual(first.action.operation, refused.action.operation)
      for (const call of calls) {
        const reference = call.request.action ?? call.request.assignment
        if (reference) {
          assert.ok(
            reference.operation === first.action.operation ||
              reference.operation === refused.action.operation,
          )
          assert.equal(
            call.store,
            reference.operation === first.action.operation
              ? native.store
              : secondNative.store,
          )
        } else
          assert.equal(
            call.store,
            call.phase === 'second' ? secondNative.store : native.store,
          )
      }
      assert.ok(
        calls.some((call) => call.verb === 'status' && call.store === secondNative.store),
      )
      for (const [adapter, reference, other] of [
        [native, first.action, secondNative],
        [secondNative, refused.action, native],
      ] as const) {
        await fs.access(
          path.join(adapter.store, reference.operation, 'record.json'),
        )
        await assert.rejects(
          fs.access(path.join(other.store, reference.operation, 'record.json')),
          { code: 'ENOENT' },
        )
      }
      await save(path.join(root, 'store-authority.json'), {
        first: { store: native.store, action: first.action },
        second: { store: secondNative.store, action: refused.action },
        originalInspectedAndCollectedByFirstCaller: true,
        refusalInspectedBySecondCaller: true,
        referencesNeverCrossedStores: true,
      })
    }
    await child('reopen-first')
    if (pauseScenario) await child('reopen-second')
    assert.deepEqual(await rows(path.join(root, 'native-calls.jsonl')), calls)
    assert.deepEqual(await rows(path.join(ahp, 'wire.jsonl')), wire)
    const report = {
      passed: true,
      scenario,
      callersExited: true,
      exactTurnId: terminal.turnId,
      acceptedReferencePreserved: true,
      skillsReadAfterCallerExit: true,
      firstOwnerUnchanged: true,
      lateResultCollectedThroughGlade: true,
      localSettlement: settlement,
      localSettlementEvidence: settlement ? 'controlled-peer-consumer-proof' : null,
      hostAbortContainmentProved: false,
      remoteCancellationClaimed: false,
      pauseBlockedNewDispatch: pauseScenario,
      registeredStores: pauseScenario ? [native.store, secondNative.store] : [],
      independentStoreAuthorityPreserved: pauseScenario,
      refusalInspectedThroughGlade: pauseScenario,
      refusedActionNotRevived: pauseScenario,
      pauseAcknowledgedBeforeCreateReply: scenario === 'pause-before-send',
      quietObservationDurationMs,
      absenceOfMetadataPreserved: settlement === null,
      creates: wire.filter((e) => e.kind === 'createSession').length,
      promptsSent: 1,
      adoptions: 0,
      reopenNativeCalls: 0,
      offlineCollection: true,
      limits: [
        'Real Glade with controlled AHP peer; host abort deadline and generation fencing are qualified by owning host tests, not this fixture.',
      ],
    }
    await save(path.join(root, 'acceptance.json'), report)
    console.log(JSON.stringify(report))
    return
  }
  if (scenario === 'owner-killed' || scenario === 'host-disconnected') {
    const wire = await rows(path.join(ahp, 'wire.jsonl'))
    if (scenario === 'owner-killed') {
      process.kill(status1.owner.pid, 'SIGKILL')
      await wait(
        'peer observes the dead owner connection',
        () => rows(path.join(ahp, 'connections.jsonl'), true),
        (events) =>
          events.some(
            (e) =>
              e.kind === 'disconnect' &&
              e.clientId ===
                wire.find((e) => e.kind === 'createSession').clientId,
          ),
      )
    } else await stopHost()
    const failed = await wait(
      'unavailable owner is reported independently of acceptance',
      () => native.status(first.action),
      (value) =>
        value.owner.state ===
          (scenario === 'owner-killed' ? 'needs-recovery' : 'running') &&
        !value.owner.transportConnected &&
        value.owner.skills === 'unavailable',
    )
    assert.equal(failed.submission.status, 'accepted')
    assert.equal(failed.owner.skills, 'unavailable')
    assert.equal(failed.owner.transportConnected, false)
    await save(path.join(root, 'caller-input.json'), {
      target: 'work-fable',
      prompts: {
        first: 'Apply late-rule to the first example.',
        second: 'Apply late-rule to the second example.',
      },
      expectedUnavailableState: failed.owner.state,
    })
    await child('inspect-unavailable')
    await child('reopen-first')
    assert.equal((await native.result(first.assignment)).status, 'unknown')
    await native.reconcile(first.action)
    assert.equal((await native.result(first.assignment)).status, 'unknown')
    await fs.writeFile(
      path.join(ahp, 'read-review-1'),
      'Unservable post-departure token ' + randomUUID(),
    )
    const late = (await rows(path.join(ahp, 'resources.jsonl'))).filter(
      (e) => e.phase === 'late' && e.kind === 'response',
    )
    assert.equal(late.length, 0)
    assert.deepEqual(await rows(path.join(ahp, 'wire.jsonl')), wire)
    assert.equal(
      (await rows(path.join(root, 'native-calls.jsonl'))).filter(
        (c) => c.verb === 'launch',
      ).length,
      1,
    )
    const report = {
      passed: true,
      scenario,
      callerExited: true,
      acceptancePreserved: true,
      unavailableOwnerVisibleThroughGlade: true,
      lateSkillNotServed: true,
      terminalResultAbsent: true,
      promptsSent: 1,
      creates: 1,
      reopenedWithoutResend: true,
      owner: failed.owner,
      limits: [
        'Controlled Unix peer; service failure is reported, not automatically restarted by observation',
      ],
    }
    await save(path.join(root, 'acceptance.json'), report)
    console.log(JSON.stringify(report))
    return
  }
  const firstCreate = (await rows(path.join(ahp, 'wire.jsonl'))).find(
    (e) => e.kind === 'createSession',
  )
  let providerBefore: Awaited<ReturnType<typeof native.status>> | undefined
  if (scenario === 'provider-failed') {
    await fs.writeFile(
      path.join(ahp, 'progress-review-1'),
      'I read the example; the review is still in progress.',
    )
    providerBefore = await wait(
      'partial turn content is observed before the inner provider fails',
      () => native.status(first.action),
      (status) =>
        status.observation.source === 'host-snapshot' &&
        status.observation.lastChangedAt !== null &&
        status.observation.lastChangedAt !==
          status1.observation.lastChangedAt,
    )
    await fs.writeFile(path.join(ahp, 'provider-failed-review-1'), '')
    // Even with all completion prerequisites, the failed provider cannot
    // produce a result. The outer host deliberately keeps its active snapshot.
    await fs.writeFile(path.join(ahp, 'finish-review-1'), '')
    const repeated = await wait(
      'outer host keeps publishing the unchanged active turn',
      () => native.status(first.action),
      (status) =>
        status.observation.observedAt !==
        providerBefore!.observation.observedAt,
    )
    assert.deepEqual(repeated.submission, providerBefore.submission)
    assert.equal(repeated.owner.transportConnected, true)
    assert.equal(repeated.owner.skills, 'serving')
    assert.equal(
      repeated.observation.lastChangedAt,
      providerBefore.observation.lastChangedAt,
    )
    assert.deepEqual(repeated.provider, {
      state: 'unknown',
      reason: 'no-provider-health-signal',
    })
    await save(path.join(root, 'caller-input.json'), {
      target: 'work-fable',
      prompts: {
        first: 'Apply late-rule to the first example.',
        second: 'Apply late-rule to the second example.',
      },
      expectedLastChangedAt: providerBefore.observation.lastChangedAt,
    })
    await child('inspect-provider-unknown')
  }
  if (scenario === 'bad-evidence') {
    await fs.writeFile(path.join(ahp, 'bad-model-review-1'), '')
    const degraded = await wait(
      'mismatched evidence degrades observation without stopping service',
      () => native.status(first.action),
      (state) =>
        state.owner.state === 'running' &&
        state.owner.skills === 'serving' &&
        state.observation.state === 'unknown',
    )
    assert.equal(degraded.owner.pid, status1.owner.pid)
    assert.equal(degraded.submission.status, 'accepted')
    assert.equal(degraded.owner.transportConnected, true)
    assert.equal(degraded.observation.pendingApprovals, null)
    assert.equal(degraded.observation.inputNeeded, null)
    await save(path.join(root, 'fault-probe.json'), { scenario, degraded })
    await child('inspect-degraded')
  }
  if (scenario === 'health-write-failure') {
    const hold = path.join(ahp, 'hold-observation-review-1')
    await fs.writeFile(hold, '')
    await wait(
      'owner is paused before health publication',
      () => rows(path.join(ahp, 'held-observations.jsonl'), true),
      (events) => events.some((e) => e.clientId === firstCreate.clientId),
    )
    const health = path.join(
      root,
      'store',
      first.action.operation,
      `owner-${createHash('sha256').update(first.action.key).digest('hex')}.json`,
    )
    const backup = path.join(root, 'owner-health-before-fault.json')
    await fs.rename(health, backup)
    restoreHealth = async () => {
      try {
        if ((await fs.lstat(health)).isDirectory()) await fs.rmdir(health)
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code !== 'ENOENT') throw error
      }
      await fs.rename(backup, health)
      restoreHealth = undefined
    }
    await fs.mkdir(health)
    const before = (await rows(path.join(ahp, 'observations.jsonl'), true)).filter(
      (e) =>
        e.clientId === firstCreate.clientId && e.channel === firstCreate.chat,
    ).length
    await fs.unlink(hold)
    await wait(
      'owner continues observations after health writes fail',
      () => rows(path.join(ahp, 'observations.jsonl'), true),
      (events) =>
        events.filter(
          (e) =>
            e.clientId === firstCreate.clientId &&
            e.channel === firstCreate.chat,
        ).length >=
        before + 2,
    )
    await save(path.join(root, 'fault-probe.json'), {
      scenario,
      ownerPid: status1.owner.pid,
      healthPathBlocked: (await fs.lstat(health)).isDirectory(),
    })
  }
  if (scenario === 'reconnect') {
    await fs.writeFile(path.join(ahp, 'disconnect-review-1'), '')
    const events = await wait(
      'same owner reconnects after transport loss',
      () => rows(path.join(ahp, 'connections.jsonl'), true),
      (events) => events.some((e) => e.kind === 'reconnect'),
    )
    const reconnected = events.filter((e) => e.kind === 'reconnect')
    assert.equal(reconnected.length, 1)
    assert.ok(reconnected.every((e) => e.clientId === firstCreate.clientId))
    assert.deepEqual(reconnected[0].subscriptions, [
      firstCreate.session,
      firstCreate.chat,
    ])
    const healthy = await wait(
      'reconnected owner reports skill service',
      () => native.status(first.action),
      (state) =>
        state.owner.transportConnected && state.owner.skills === 'serving',
    )
    assert.equal(healthy.owner.pid, status1.owner.pid)
    await save(path.join(root, 'fault-probe.json'), {
      scenario,
      healthy,
      reconnected,
    })
  }
  const skill1 = `---\nname: late-rule\ndescription: Apply the current late rule.\n---\nUse the completion token ${randomUUID()} for the first example.\n`
  await fs.writeFile(
    path.join(root, 'plugin/skills/late-rule/SKILL.md'),
    skill1,
  )
  await fs.writeFile(path.join(ahp, 'read-review-1'), skill1)
  const firstRead = await wait(
    'reverse skill read after first caller exit',
    () => rows(path.join(ahp, 'resources.jsonl'), true),
    (events) =>
      events.some((e) => e.kind === 'response' && e.phase === 'late'),
  )
  assert.equal(
    firstRead.find((e) => e.kind === 'response' && e.phase === 'late').body,
    skill1,
  )
  if (scenario === 'provider-failed') {
    const afterRead = await wait(
      'outer host observes the same turn after a successful late skill read',
      () => native.status(first.action),
      (status) =>
        status.owner.resourceReads > providerBefore!.owner.resourceReads &&
        status.observation.observedAt !==
          providerBefore!.observation.observedAt,
    )
    assert.equal(afterRead.owner.transportConnected, true)
    assert.equal(afterRead.owner.skills, 'serving')
    assert.equal(afterRead.observation.state, 'active')
    assert.equal(afterRead.observation.source, 'host-snapshot')
    assert.equal(
      afterRead.observation.lastChangedAt,
      providerBefore!.observation.lastChangedAt,
    )
    assert.deepEqual(afterRead.provider, {
      state: 'unknown',
      reason: 'no-provider-health-signal',
    })
    assert.deepEqual(afterRead.submission, providerBefore!.submission)
    assert.equal((await native.result(first.assignment)).status, 'unknown')
    assert.deepEqual(await native.reconcile(first.action), first)
    assert.equal((await native.result(first.assignment)).status, 'unknown')
    await child('inspect-provider-unknown-again')
    const inspections = (await rows(path.join(root, 'tool-results.jsonl')))
      .filter((tool) => tool.phase.startsWith('inspect-provider-unknown'))
      .map((tool) => tool.result.output.value)
    assert.equal(inspections.length, 2)
    assert.notEqual(
      inspections[0].observation.observedAt,
      inspections[1].observation.observedAt,
    )
    assert.equal(
      inspections[0].observation.lastChangedAt,
      inspections[1].observation.lastChangedAt,
    )
    const wire = await rows(path.join(ahp, 'wire.jsonl'))
    assert.equal(wire.filter((e) => e.kind === 'createSession').length, 1)
    assert.equal(wire.filter((e) => e.kind === 'turnStarted').length, 1)
    await save(path.join(root, 'provider-failure-evidence.json'), {
      failureInjected: 'inner-provider-stopped-with-cached-active-turn',
      providerBefore,
      afterRead,
      inspections,
      skillReadAfterFailure: true,
      acceptedReferencePreserved: true,
      terminalResultAbsent: true,
      promptsSent: 1,
    })
    // Restore only the controlled provider before the ordinary completion
    // trace. No owner replacement, conversation adoption, or prompt is sent.
    await fs.unlink(path.join(ahp, 'finish-review-1'))
    await fs.unlink(path.join(ahp, 'provider-failed-review-1'))
  }
  if (scenario === 'bad-evidence')
    await fs.unlink(path.join(ahp, 'bad-model-review-1'))
  if (scenario === 'health-write-failure') {
    const log = await fs.readFile(
      path.join(
        root,
        'store',
        first.action.operation,
        `owner-${createHash('sha256').update(first.action.key).digest('hex')}.log`,
      ),
      'utf8',
    )
    assert.equal(
      log.split(
        'Owner status could not be saved; continuing the original skill service.',
      ).length - 1,
      1,
    )
  }
  if (restoreHealth) await restoreHealth()
  if (scenario === 'bad-evidence' || scenario === 'health-write-failure') {
    const recovered = await wait(
      'original service and exact observation recover',
      () => native.status(first.action),
      (state) =>
        state.owner.state === 'running' &&
        state.owner.skills === 'serving' &&
        state.observation.state === 'active' &&
        state.owner.updatedAt !== status1.owner.updatedAt,
    )
    assert.equal(recovered.owner.pid, status1.owner.pid)
    await save(path.join(root, 'fault-recovered.json'), recovered)
  }
  await save(path.join(root, 'caller-departure.json'), {
    caller: caller1,
    owner: status1.owner,
    skill1,
    resources: firstRead,
  })
  const callsBeforeReopen = await rows(path.join(root, 'native-calls.jsonl'))
  await child('reopen-first')
  assert.deepEqual(
    await rows(path.join(root, 'native-calls.jsonl')),
    callsBeforeReopen,
    'Reopening must not even relaunch the accepted assignment',
  )
  await fs.writeFile(path.join(ahp, 'approval-review-1'), '')
  const approval = await wait(
    'pending approval visible without taking ownership',
    () => native.status(first.action),
    (state) => state.observation.pendingApprovals === 1,
  )
  assert.equal(approval.observation.inputNeeded, true)
  assert.equal(approval.owner.skills, 'serving')
  await save(path.join(root, 'caller-input.json'), {
    target: 'work-fable',
    prompts: {
      first: 'Apply late-rule to the first example.',
      second: 'Apply late-rule to the second example.',
    },
    expectedPendingApprovals: 1,
  })
  const caller2 = await child('second')
  await fs.unlink(path.join(ahp, 'approval-review-1'))
  const second = await read(path.join(root, 'second-reference.json'))
  assert.equal(second.status, 'accepted')
  assert.notDeepEqual(second.assignment, first.assignment)
  const firstWhileSecond = await native.status(first.action),
    status2 = await native.status(second.action)
  assert.equal(firstWhileSecond.owner.state, 'running')
  assert.equal(firstWhileSecond.owner.pid, status1.owner.pid)
  assert.equal(firstWhileSecond.owner.skills, 'serving')
  assert.equal(status2.owner.state, 'running')
  assert.ok(status2.owner.pid)
  owners.set(status2.owner.pid, second.action)
  assert.notEqual(status2.owner.pid, status1.owner.pid)
  assert.notEqual(status2.owner.pid, caller2.pid)
  const skill2 = `---\nname: late-rule\ndescription: Apply the current late rule.\n---\nUse the completion token ${randomUUID()} for the independent second example.\n`
  await fs.writeFile(
    path.join(root, 'plugin/skills/late-rule/SKILL.md'),
    skill2,
  )
  await fs.writeFile(path.join(ahp, 'read-review-2'), skill2)
  await wait(
    'second reverse skill read after its caller exit',
    () => rows(path.join(ahp, 'resources.jsonl'), true),
    (events) =>
      events.filter((e) => e.kind === 'response' && e.phase === 'late')
        .length === 2,
  )
  await save(path.join(root, 'independent-callers.json'), {
    caller1,
    caller2,
    approval,
    first,
    second,
    firstWhileSecond,
    status2,
    skill1,
    skill2,
  })
  const wireBefore = await rows(path.join(ahp, 'wire.jsonl'))
  const creates = wireBefore.filter((e) => e.kind === 'createSession'),
    starts = wireBefore.filter((e) => e.kind === 'turnStarted')
  assert.equal(creates.length, 2)
  assert.equal(starts.length, 2)
  assert.notEqual(creates[0].session, creates[1].session)
  assert.notEqual(creates[0].chat, creates[1].chat)
  assert.notEqual(creates[0].clientId, creates[1].clientId)
  for (const create of creates)
    assert.deepEqual(create.config, {
      isolation: 'folder',
      mode: 'interactive',
      autoApprove: 'autoApprove',
    })
  assert.deepEqual(
    starts.map((e) => e.model),
    [
      { id: 'fixture-fable', config: { thinkingLevel: 'high' } },
      { id: 'fixture-fable', config: { thinkingLevel: 'high' } },
    ],
  )
  // Glade inspection reads the retained owner snapshot without opening a second
  // remote client. Also exercise an explicit read-only remote reconciliation.
  const inspections = (
    await rows(path.join(root, 'native-calls.jsonl'))
  ).filter((call) => call.phase === 'second' && call.verb === 'status')
  assert.deepEqual(
    inspections.map((call) => call.request.action),
    [first.action],
  )
  await native.reconcile(first.action)
  const observations = await rows(path.join(ahp, 'observations.jsonl'), true)
  assert.ok(
    observations.some(
      (e) =>
        e.channel === creates[0].session &&
        e.clientId !== creates[0].clientId &&
        e.state.activeClient.clientId === creates[0].clientId,
    ),
    'independent observer must see original active client unchanged',
  )
  await fs.writeFile(path.join(ahp, 'finish-review-1'), '')
  await fs.writeFile(path.join(ahp, 'finish-review-2'), '')
  const result1 = await wait(
    'first retained without a caller',
    () => native.result(first.assignment),
    (r) => r.status === 'terminal',
  )
  const result2 = await wait(
    'second retained without a caller',
    () => native.result(second.assignment),
    (r) => r.status === 'terminal',
  )
  assert.ok(result1.status === 'terminal' && result2.status === 'terminal')
  for (const result of [result1, result2])
    assert.deepEqual(result.turn.message.model, {
      id: 'fixture-fable',
      config: { reasoningEffort: 'high' },
    })
  assert.equal(result1.turnId, starts[0].turnId)
  assert.equal(result2.turnId, starts[1].turnId)
  assert.equal(
    result1.turn.responseParts?.[0]?.content,
    `review-1 used the late skill: ${skill1}`,
  )
  assert.equal(
    result2.turn.responseParts?.[0]?.content,
    `review-2 used the late skill: ${skill2}`,
  )
  const stopped1 = await wait(
    'first owner exits after retaining terminal result',
    () => native.status(first.action),
    (s) => s.owner.state === 'stopped',
  )
  const stopped2 = await wait(
    'second owner exits after retaining terminal result',
    () => native.status(second.action),
    (s) => s.owner.state === 'stopped',
  )
  await fs.unlink(path.join(root, 'route.json'))
  await child('collect')
  await child('reopen-second')
  await stopHost()
  await child('offline-first')
  const collections = (
    await rows(path.join(root, 'tool-results.jsonl'))
  ).filter((r) => r.name === 'collect_review')
  assert.equal(collections.length, 3)
  assert.deepEqual(
    collections.map((r) => r.result.output.value),
    [result1, result2, result1],
  )
  assert.deepEqual(
    await rows(path.join(ahp, 'wire.jsonl')),
    wireBefore,
    'Observation/reopen/collection must never resend or adopt',
  )
  const nativeCalls = await rows(path.join(root, 'native-calls.jsonl'))
  assert.equal(nativeCalls.filter((c) => c.verb === 'launch').length, 2)
  const report = {
    passed: true,
    scenario,
    callersExited: true,
    callerProcessGroupKilled: scenario === 'caller-killed' || midLaunch,
    startRecoveredThroughGlade: midLaunch,
    providerFailureKeptUnknown: scenario === 'provider-failed',
    pendingApprovalVisibleThroughGlade: true,
    pendingApprovalSource:
      'Explicitly injected host-restriction case despite requested full approval',
    requestedApprovalPolicy: {
      isolation: 'folder',
      mode: 'interactive',
      autoApprove: 'autoApprove',
    },
    skillsReadAfterCallerExit: true,
    sameDelegateConcurrentSessions: true,
    serviceFailureExercised: [
      'bad-evidence',
      'health-write-failure',
      'reconnect',
    ].includes(scenario)
      ? scenario
      : null,
    firstOwnerUnchangedDuringSecond: true,
    observersDidNotAdopt: true,
    creates: 2,
    promptsSent: 2,
    ordinaryLaunchCalls: 2,
    collections: 3,
    lateResults: [result1.turnId, result2.turnId],
    ownersStoppedAfterRetention: [stopped1.owner.state, stopped2.owner.state],
    offlineCollection: true,
    reopenResends: 0,
    limits: [
      'Real Glade with scripted model and controlled Unix AHP peer; not live-provider qualification',
      scenario === 'caller-killed' || midLaunch
        ? 'Known exited fixture Glade writer lock moved after process-group SIGKILL; automatic production writer recovery is not claimed'
        : 'Callers close normally; no writer-lock cleanup is needed',
    ],
  }
  await save(path.join(root, 'acceptance.json'), report)
  console.log(JSON.stringify(report))
}
try {
  await acceptance()
} catch (error) {
  await fs.writeFile(
    path.join(root, 'failure.log'),
    String((error as Error).stack ?? error),
  )
  throw error
} finally {
  await fs.rm(path.join(ahp, 'hold-create-session'), { force: true })
  await fs.rm(path.join(ahp, 'hold-observation-review-1'), { force: true })
  if (restoreHealth) await restoreHealth()
  await stopHost()
  await fs.writeFile(path.join(root, 'host.log'), hostOutput)
  // Cleanup only owned fixture processes whose current native status matches the
  // exact PID and action recorded from this test; never touch another owner.
  const cleanupOwners = new Map(
    [...owners].map(([pid, action]) => [pid, { adapter: native, action }]),
  )
  for (const adapter of pauseScenario ? [native, secondNative] : [native]) {
    try {
      for (const entry of await fs.readdir(adapter.store, { withFileTypes: true }))
        if (entry.isDirectory()) {
          const record = await read(
            path.join(adapter.store, entry.name, 'record.json'),
          )
          for (const key of Object.keys(record.actions)) {
            const action: ActionRef = {
              version: 1,
              operation: entry.name,
              key,
              kind: 'start',
            }
            const status = await adapter.status(action)
            if (status.owner.state === 'running' && status.owner.pid !== null)
              cleanupOwners.set(status.owner.pid, { adapter, action })
          }
        }
    } catch {}
  }
  for (const [pid, { adapter, action }] of cleanupOwners) {
    try {
      const status = await adapter.status(action)
      if (status.owner.state === 'running' && status.owner.pid === pid)
        process.kill(pid, 'SIGTERM')
    } catch {}
  }
  if (evidenceArg) {
    const dest = path.resolve(evidenceArg, path.basename(root))
    await fs.mkdir(path.dirname(dest), { recursive: true })
    await fs.cp(root, dest, {
      recursive: true,
      dereference: false,
      filter: async (source) => !(await fs.lstat(source)).isSocket(),
    })
    console.log(`Preserved evidence: ${dest}`)
  }
}
