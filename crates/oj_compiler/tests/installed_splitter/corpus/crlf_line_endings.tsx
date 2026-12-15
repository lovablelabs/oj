import { createFileRoute } from '@tanstack/react-router'
const s = { n: 1 }
export const Route = createFileRoute('/x')({
  loader: () => s.n,
  component: () => <div>{s.n}</div>,
})
