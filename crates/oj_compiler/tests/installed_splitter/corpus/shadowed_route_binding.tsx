import { createFileRoute } from '@tanstack/react-router'
const util = { n: 1 }
export const Route = createFileRoute('/x')({
  loader: () => util.n,
  component: () => { const Route = util; return <div>{Route.n}</div> },
})
