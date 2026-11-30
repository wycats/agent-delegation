import { z } from 'zod'
import type { ProductTool, ProductToolOutcome } from '@vercel/glade/products'
import { NativeDelegation } from './native.ts'

const requests = z.object({ fable: z.string(), neon: z.string() })
const reference = z.object({
  version: z.literal(1),
  operation: z.string(),
  key: z.string(),
  kind: z.literal('start'),
})

function outcome(value: unknown): ProductToolOutcome {
  return {
    output: { type: 'json', value: JSON.parse(JSON.stringify(value)) },
    isError: false,
    contributions: [{ format: 'delegation-v1', value }],
    interactions: [],
  }
}

/** What a Glade product author writes; transport and journal ownership stay in the host. */
export function reviewTools(
  delegation: NativeDelegation,
): [ProductTool, ProductTool] {
  return [
    {
      declaration: {
        type: 'function',
        name: 'start_reviews',
        description:
          'Start separate Fable and Neon reviews; return each acceptance independently.',
        inputSchema: {
          type: 'object',
          properties: {
            fable: { type: 'string' },
            neon: { type: 'string' },
            note: { type: 'string' },
          },
          required: ['fable', 'neon'],
          additionalProperties: false,
        },
      },
      executionMode: 'sequential',
      async execute(call) {
        const input = requests.parse(call.input)
        const reviews = delegation.forCall(call)
        await reviews.prepare(['fable', 'neon'])
        const fable = await reviews.start('fable', {
          target: 'work-fable',
          prompt: input.fable,
        })
        const neon = await reviews.start('neon', {
          target: 'work-neon',
          prompt: input.neon,
        })
        return outcome({ fable, neon })
      },
      async recover({ original }) {
        return outcome(await delegation.recover(original))
      },
    },
    {
      declaration: {
        type: 'function',
        name: 'collect_review',
        description:
          'Collect one exact accepted review by its saved reference.',
        inputSchema: {
          type: 'object',
          properties: { assignment: { type: 'object' } },
          required: ['assignment'],
          additionalProperties: false,
        },
      },
      executionMode: 'parallel',
      async execute({ input }) {
        const { assignment } = z.object({ assignment: reference }).parse(input)
        return outcome(await delegation.result(assignment))
      },
    },
  ]
}
