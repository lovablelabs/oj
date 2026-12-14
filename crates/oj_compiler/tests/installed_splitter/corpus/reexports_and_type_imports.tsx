import { createFileRoute } from '@tanstack/react-router'
import type { Foo } from './types'
import { type Bar, baz } from './bar'
export { something } from './other'
export * from './star'
export type { Foo }
export const Route = createFileRoute('/x')({
  component: () => <div>{baz as Bar as Foo}</div>,
})
