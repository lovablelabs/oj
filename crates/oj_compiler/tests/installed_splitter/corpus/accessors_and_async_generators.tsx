import { createFileRoute } from '@tanstack/react-router'
const cfg = { get n() { return 1 }, set n(v) {}, async *gen() { yield 1 } }
async function* stream() { yield cfg.n }
export const Route = createFileRoute('/x')({
  loader: () => stream(),
  component: () => <div>{cfg.n}</div>,
})
