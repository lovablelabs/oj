import { createFileRoute } from '@tanstack/react-router'
import { list, map } from './data'
for (const item of list) { console.log(item) }
for (const key in map) { console.log(key) }
for (let i = 0; i < 2; i++) {}
const total = list.length
export const Route = createFileRoute('/x')({
  component: () => <div>{total}</div>,
})
