import { createFileRoute } from '@tanstack/react-router'
const id = <T,>(x: T) => x
export const Route = createFileRoute('/x')({
  loader: () => id(1),
  component: () => <div>{id('a')}</div>,
})
