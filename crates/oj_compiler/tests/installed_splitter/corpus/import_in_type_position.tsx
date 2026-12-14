import { createFileRoute } from '@tanstack/react-router'
import { Schema, type Infer } from './schema'
import { z } from 'zod'
type Data = Infer<typeof Schema>
const parse = (d: unknown): Data => Schema.parse(d)
export const Route = createFileRoute('/x')({
  component: () => <div>{String(parse(1))}</div>,
  loader: (): z.infer<typeof Schema> => parse(2),
})
