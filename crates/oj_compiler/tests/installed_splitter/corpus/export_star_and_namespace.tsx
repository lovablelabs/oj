import { createFileRoute } from '@tanstack/react-router'
export * as helpers from './helpers'
export * from './more'
import * as all from './all'
export namespace NS { export const n = 1 }
export const Route = createFileRoute('/x')({
  component: () => <div>{all.x}{NS.n}</div>,
})
