import { createFileRoute } from '@tanstack/react-router'
const config = await import('./config.json')
const label = await Promise.resolve('x')
export const Route = createFileRoute('/x')({
  loader: () => config.default,
  component: () => <div>{label}{config.default.name}</div>,
})
