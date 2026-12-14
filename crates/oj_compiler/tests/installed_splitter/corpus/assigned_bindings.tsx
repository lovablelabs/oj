import { createFileRoute } from '@tanstack/react-router'
let a = 1
a = 2
var b = 1
var b = 2
const c = 1
export const Route = createFileRoute('/x')({
  component: () => <div>{a}{b}{c}</div>,
})
