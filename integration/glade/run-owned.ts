import assert from 'node:assert/strict'
import { spawn, type ChildProcess } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import fs from 'node:fs/promises'
import path from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { NativeDelegation, type ActionRef } from './native.ts'

const [gladeArg, evidenceArg, scenario = 'concurrent'] = process.argv.slice(2)
assert.ok(
  [
    'concurrent',
    'caller-killed',
    'owner-killed',
    'host-disconnected',
    'missing-required-skill',
    'create-session-refused',
    'approval-policy-unavailable',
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
  provider: 'fixture',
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
const native = new NativeDelegation(binary, path.join(root, 'store'), {
  'work-fable': path.join(root, 'route.json'),
})
const owners = new Map<number, ActionRef>()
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
async function killCallerGroup() {
  const proc = spawn(
    process.execPath,
    [
      path.join(moduleRoot, 'owned-fixture.ts'),
      'first-suspend',
      root,
      binary,
    ],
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
    'first Glade caller accepted before group exit',
    async () => {
      assert.equal(proc.exitCode, null, output)
      try {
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
  await fs.writeFile(path.join(root, 'first-suspend.log'), output)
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
    ['--test', path.join(moduleRoot, 'native.test.ts')],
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
  const caller1 =
    scenario === 'caller-killed'
      ? await killCallerGroup()
      : await child('first')
  const first = await read(path.join(root, 'first-reference.json'))
  if (expectedSetupFailure) {
    assert.equal(first.status, 'not-dispatched')
    assert.equal(first.reason, expectedStartReason)
    const status = await native.status(first.action)
    assert.deepEqual(status.owner.setupFailure, expectedSetupFailure)
    assert.equal(status.owner.state, 'stopped')
    assert.equal(status.owner.connected, false)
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
  assert.equal(first.status, 'accepted')
  const status1 = await native.status(first.action)
  assert.equal(status1.owner.state, 'running')
  assert.equal(status1.owner.skills, 'serving')
  assert.equal(status1.observation.state, 'active')
  assert.ok(status1.owner.pid)
  owners.set(status1.owner.pid, first.action)
  assert.notEqual(status1.owner.pid, caller1.pid)
  assert.equal((await native.result(first.assignment)).status, 'unknown')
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
        !value.owner.connected &&
        value.owner.skills === 'unavailable',
    )
    assert.equal(failed.submission.status, 'accepted')
    assert.equal(failed.owner.skills, 'unavailable')
    assert.equal(failed.owner.connected, false)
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
  const observations = await rows(path.join(ahp, 'observations.jsonl'))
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
    callerProcessGroupKilled: scenario === 'caller-killed',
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
      scenario === 'caller-killed'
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
  await stopHost()
  await fs.writeFile(path.join(root, 'host.log'), hostOutput)
  // Cleanup only owned fixture processes whose current native status matches the
  // exact PID and action recorded from this test; never touch another owner.
  try {
    for (const entry of await fs.readdir(path.join(root, 'store'), {
      withFileTypes: true,
    }))
      if (entry.isDirectory()) {
        const record = await read(
          path.join(root, 'store', entry.name, 'record.json'),
        )
        for (const key of Object.keys(record.actions)) {
          const action: ActionRef = {
            version: 1,
            operation: entry.name,
            key,
            kind: 'start',
          }
          const status = await native.status(action)
          if (status.owner.state === 'running' && status.owner.pid !== null)
            owners.set(status.owner.pid, action)
        }
      }
  } catch {}
  for (const [pid, action] of owners) {
    try {
      const status = await native.status(action)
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
