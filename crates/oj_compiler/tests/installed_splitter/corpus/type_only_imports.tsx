import { createFileRoute } from '@tanstack/react-router'
import type { T } from './t'
import { type U, v } from './u'
import W from './w'
const asT = (x: unknown) => x as T
export const Route = createFileRoute('/x')({
  loader: (): U => v as U,
  component: () => <div>{String(asT(1))}<W/></div>,
})
