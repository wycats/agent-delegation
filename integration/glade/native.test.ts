import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { test } from 'node:test'
import { NativeDelegation, encodeRequest } from './native.ts'

test('bridge rejects lossy values before invoking the executable', async () => {
  const native = new NativeDelegation('/must/not/be/executed', '/unused', {})
  const cycle: Record<string, unknown> = {}
  cycle.self = cycle
  const accessor = Object.defineProperty({}, 'note', {
    enumerable: true,
    get() {
      throw new Error('Must not invoke getters')
    },
  })
  for (const value of [
    NaN,
    Infinity,
    -Infinity,
    -0,
    undefined,
    1.5,
    Number.MAX_SAFE_INTEGER + 1,
    1n,
    () => {},
    new Date(),
    new Map(),
    Symbol('x'),
    cycle,
    accessor,
    [, 1],
    { [Symbol('x')]: 1 },
    {
      toJSON() {
        return null
      },
    },
    '\ud800',
  ]) {
    await assert.rejects(
      native.invoke('prepare', { original: { note: value } }),
      /Delegation request/,
    )
  }
  assert.equal(encodeRequest({ note: null }), '{"note":null}')
  assert.equal(encodeRequest({}), '{}')
  const input = {
    text: 'Fable: café 🦊 — 東京',
    integers: [Number.MIN_SAFE_INTEGER, 0, Number.MAX_SAFE_INTEGER],
    flags: [true, false, null],
  }
  assert.deepEqual(JSON.parse(encodeRequest(input)), input)
})

test('bridge preserves a multibyte review split between stdout chunks', async () => {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'delegation-unicode-'))
  try {
    const executable = path.join(root, 'fixture.cjs')
    await fs.writeFile(
      executable,
      `#!/usr/bin/env node
const value = { status: 'terminal', turn: { responseParts: [{ kind: 'markdown', content: 'Fable: café 🦊 — 東京' }] } }
const bytes = Buffer.from(JSON.stringify(value))
const split = bytes.indexOf(Buffer.from('🦊')) + 1
process.stdout.write(bytes.subarray(0, split))
setTimeout(() => process.stdout.write(bytes.subarray(split)), 50)
`,
      { mode: 0o700 },
    )
    const native = new NativeDelegation(executable, root, {})
    const result = await native.invoke<{
      turn: { responseParts: { content: string }[] }
    }>('result', {})
    assert.equal(result.turn.responseParts[0]!.content, 'Fable: café 🦊 — 東京')
  } finally {
    await fs.rm(root, { recursive: true, force: true })
  }
})
