import { createFileRoute } from '@tanstack/react-router'
import { cfg } from './cfg'
const { a, b = 1, ...rest } = cfg
const [x, , y = 2, ...zs] = cfg.list
const { nested: { deep } } = cfg
export const Route = createFileRoute('/x')({
  loader: () => a,
  component: () => <div>{b}{rest}{x}{y}{zs}{deep}</div>,
})
