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
    const directory = await fs.mkdtemp(
      path.join(os.tmpdir(), 'delegation-call-'),
    )
    try {
      const file = path.join(directory, 'request.json')
      await fs.writeFile(file, JSON.stringify(request), { mode: 0o600 })
      // No cancellation signal is attached to the dispatch owner. Closing a
      // Glade observer must not become an implicit remote cancellation.
      const child = spawn(this.binary, ['action', verb, this.store, file], {
        stdio: ['ignore', 'pipe', 'pipe'],
      })
      let stdout = ''
      let stderr = ''
      child.stdout.on('data', (bytes: Buffer) => {
        stdout += bytes.toString()
      })
      child.stderr.on('data', (bytes: Buffer) => {
        stderr += bytes.toString()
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
        const config = this.targets[request.target]
        if (!config)
          throw new Error(`Unknown delegation target: ${request.target}`)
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
  return {
    reference: call.reference,
    submissionId: call.submissionId,
    callId: call.callId,
    recordedInput: call.recordedInput,
  }
}
