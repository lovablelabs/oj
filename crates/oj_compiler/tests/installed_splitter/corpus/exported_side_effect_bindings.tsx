import { createFileRoute } from '@tanstack/react-router'
import { make } from './m'
export const store = make()
export let counter = 0
export const Route = createFileRoute('/x')({
  component: () => <div>{store.n}{counter}</div>,
})
