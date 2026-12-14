import { createFileRoute } from '@tanstack/react-router'
function fib(n: number): number { return n < 2 ? n : fib(n - 1) + fib(n - 2) }
function ping() { return pong() }
function pong() { return ping() }
const helper = () => fib(3)
export const Route = createFileRoute('/x')({
  component: () => <div>{helper()}</div>,
})
