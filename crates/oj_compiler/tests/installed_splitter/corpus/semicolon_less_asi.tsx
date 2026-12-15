import { createFileRoute } from '@tanstack/react-router'
import { fx } from './fx'
const used = fx()
const gone = fx()
;[1, 2].forEach((n) => fx(n))
;(() => fx())()
export const Route = createFileRoute('/x')({
  component: () => <div>{gone}</div>,
  loader: () => used,
})
