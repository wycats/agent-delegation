import { z } from 'zod'
import type { ProductTool, ProductToolOutcome } from '@vercel/glade/products'
import { NativeDelegation } from './native.ts'

const reference = z.object({
  version: z.literal(1),
  operation: z.string(),
  key: z.string(),
  kind: z.literal('start'),
})
const startInput = z.object({ target: z.string(), prompt: z.string() })
const actionInput = z.object({ action: reference })
const collectionInput = z.object({ assignment: reference })
const outcome = (value: unknown): ProductToolOutcome => ({
  output: { type: 'json', value: JSON.parse(JSON.stringify(value)) },
  isError: false,
  contributions: [{ format: 'delegation-v1', value }],
  interactions: [],
})

/** Host-managed reviews. Product authors hold references, never owner processes. */
export function managedReviewTools(
  delegation: NativeDelegation,
): ProductTool[] {
  async function inspect(input: unknown) {
    const status = await delegation.status(actionInput.parse(input).action)
    const { pid: _pid, ...owner } = status.owner
    return outcome({ ...status, owner })
  }
  async function collect(input: unknown) {
    const { assignment } = collectionInput.parse(input)
    const saved = await delegation.result(assignment)
    if (saved.status === 'terminal') return outcome(saved)
    if (saved.status !== 'unknown')
      throw new Error('Invalid collection response')
    await delegation.reconcile(assignment)
    return outcome(await delegation.result(assignment))
  }
  return [
    {
      declaration: {
        type: 'function',
        name: 'start_review',
        description:
          'Start an independent review. Its host keeps skills available after this caller moves on.',
        inputSchema: {
          type: 'object',
          properties: {
            target: { type: 'string' },
            prompt: { type: 'string' },
          },
          required: ['target', 'prompt'],
          additionalProperties: false,
        },
      },
      executionMode: 'parallel',
      async execute(call) {
        const request = startInput.parse(call.input)
        const review = delegation.forCall(call)
        await review.prepare(['review'])
        return outcome(await review.launch('review', request))
      },
      async recover({ original }) {
        const saved = await delegation.recover(original)
        if (!Object.hasOwn(saved, 'review'))
          throw new Error('Recovery omitted review')
        return outcome(saved.review)
      },
    },
    {
      declaration: {
        type: 'function',
        name: 'inspect_review',
        description:
          'Read the review owner’s latest saved observation, timestamped by owner.updatedAt, without taking over its conversation or skill service. This does not make a fresh remote query.',
        inputSchema: {
          type: 'object',
          properties: { action: { type: 'object' } },
          required: ['action'],
          additionalProperties: false,
        },
      },
      executionMode: 'parallel',
      execute: ({ input }) => inspect(input),
      recover: ({ original }) => inspect(original.recordedInput),
    },
    {
      declaration: {
        type: 'function',
        name: 'collect_review',
        description:
          'Collect one exact review, including a result retained after its owner exits.',
        inputSchema: {
          type: 'object',
          properties: { assignment: { type: 'object' } },
          required: ['assignment'],
          additionalProperties: false,
        },
      },
      executionMode: 'parallel',
      execute: ({ input }) => collect(input),
      recover: ({ original }) => collect(original.recordedInput),
    },
  ]
}
