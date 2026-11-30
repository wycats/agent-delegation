import { spawn } from 'node:child_process'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import type {
  ProductToolInvocation,
  ProductToolRecovery,
} from '@vercel/glade/products'

export type Original = ProductToolRecovery['original']
export interface ActionRef {
  version: 1
  operation: string
  key: string
  kind: 'start'
}
export type Submission =
  | { status: 'accepted'; action: ActionRef; assignment: ActionRef }
  | { status: 'uncertain'; action: ActionRef; reason: string }
  | { status: 'not-dispatched'; action: ActionRef; reason: string }
  | {
      status: 'rejected'
      action: ActionRef
      code: 'unsupported-capability' | 'invalid-route'
      reason: string
    }
  | { status: 'not-recorded' }
export type Recoveries = Record<string, Submission>
export interface TerminalResult {
  status: 'terminal'
  assignment: ActionRef
  session: string
  chat: string
  turnId: string
  turn: {
    id: string
    state: string
    message: {
      text: string
      model: { id: string; config?: Record<string, unknown> }
    }
    responseParts: { kind: string; content?: string }[]
  }
}

/** The host owns this private store and authorizes access to its references. */
export class NativeDelegation {
  readonly binary: string
  readonly store: string
  private readonly targets: Readonly<Record<string, string>>

  constructor(
    binary: string,
    store: string,
    targets: Readonly<Record<string, string>>,
  ) {
    this.binary = binary
    this.store = store
    this.targets = targets
  }

  async invoke<T>(verb: string, request: unknown): Promise<T> {
    const encoded = encodeRequest(request)
    const directory = await fs.mkdtemp(
      path.join(os.tmpdir(), 'delegation-call-'),
    )
    try {
      const file = path.join(directory, 'request.json')
      await fs.writeFile(file, encoded, { mode: 0o600 })
      // No cancellation signal is attached to the dispatch owner. Closing a
      // Glade observer must not become an implicit remote cancellation.
      const child = spawn(this.binary, ['action', verb, this.store, file], {
        stdio: ['ignore', 'pipe', 'pipe'],
      })
      let stdout = ''
      let stderr = ''
      child.stdout.setEncoding('utf8')
      child.stderr.setEncoding('utf8')
      child.stdout.on('data', (text: string) => {
        stdout += text
      })
      child.stderr.on('data', (text: string) => {
        stderr += text
      })
      const code = await new Promise<number | null>((resolve, reject) => {
        child.once('error', reject)
        child.once('close', resolve)
      })
      if (code !== 0)
        throw new Error(`Delegation ${verb} failed: ${stderr.trim()}`)
      return JSON.parse(stdout) as T
    } finally {
      await fs.rm(directory, { recursive: true, force: true })
    }
  }

  forCall(call: ProductToolInvocation) {
    const original = originalCall(call)
    return {
      prepare: (keys: readonly string[]) =>
        this.invoke('prepare', { original, keys }),
      start: (key: string, request: { target: string; prompt: string }) => {
        const config = this.targets[request.target] ?? null
        return this.invoke<Submission>('start', {
          original,
          key,
          kind: 'start',
          ...request,
          config,
        })
      },
    }
  }

  recover(original: Original): Promise<Recoveries> {
    return this.invoke('recover', { original })
  }

  reconcile(action: ActionRef): Promise<Submission> {
    return this.invoke('reconcile', { action })
  }

  result(
    assignment: ActionRef,
  ): Promise<TerminalResult | { status: 'unknown'; reason: string }> {
    return this.invoke('result', { assignment })
  }
}

export function originalCall(call: ProductToolInvocation): Original {
  const original = {
    reference: call.reference,
    submissionId: call.submissionId,
    callId: call.callId,
    recordedInput: call.recordedInput,
  }
  // Capture the validated original before the author's asynchronous work.
  return JSON.parse(encodeRequest(original)) as Original
}

/** Reject values JSON.stringify would change or omit; Rust alone hashes them. */
export function encodeRequest(value: unknown): string {
  const ancestors = new Set<object>()
  function validate(value: unknown): void {
    if (value === null || typeof value === 'boolean') return
    if (typeof value === 'string' && value.isWellFormed()) return
    if (
      typeof value === 'number' &&
      Number.isSafeInteger(value) &&
      !Object.is(value, -0)
    )
      return
    if (typeof value !== 'object' || value === null)
      throw new Error(
        'Delegation request requires lossless JSON with safe integers',
      )
    if (ancestors.has(value))
      throw new Error('Delegation request cannot contain cycles')
    const array = Array.isArray(value)
    const prototype = Object.getPrototypeOf(value)
    if (
      prototype !== (array ? Array.prototype : Object.prototype) &&
      !(prototype === null && !array)
    )
      throw new Error('Delegation request requires plain JSON objects')
    if (Object.getOwnPropertySymbols(value).length)
      throw new Error('Delegation request cannot contain symbol properties')
    const descriptors = Object.getOwnPropertyDescriptors(value)
    if (array) {
      delete descriptors.length
      if (
        Object.keys(descriptors).length !== value.length ||
        Array.from({ length: value.length }, (_, index) => String(index)).some(
          (key) => !Object.hasOwn(descriptors, key),
        )
      )
        throw new Error(
          'Delegation request arrays must be dense and contain only indexed values',
        )
    }
    ancestors.add(value)
    for (const [key, descriptor] of Object.entries(descriptors)) {
      if (
        !key.isWellFormed() ||
        !descriptor.enumerable ||
        !Object.hasOwn(descriptor, 'value')
      )
        throw new Error(
          'Delegation request requires enumerable JSON data properties',
        )
      validate(descriptor.value)
    }
    ancestors.delete(value)
  }
  validate(value)
  return JSON.stringify(value)
}
