import { createFileRoute } from '@tanstack/react-router'
let cache: number | undefined
let count = 0
export const Route = createFileRoute('/x')({
  loader: () => { cache ??= 1; count++; return cache },
  component: () => <div>{cache}{count}</div>,
})
