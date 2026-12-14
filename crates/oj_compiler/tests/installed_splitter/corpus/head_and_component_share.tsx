import { createFileRoute } from '@tanstack/react-router'
const titles = { home: 'Home' }
const Comp = () => <h1>{titles.home}</h1>
export const Route = createFileRoute('/x')({
  head: () => ({ meta: [{ title: titles.home }] }),
  component: Comp,
})
