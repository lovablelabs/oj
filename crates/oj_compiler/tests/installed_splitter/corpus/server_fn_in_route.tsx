import { createFileRoute } from '@tanstack/react-router'
import { createServerFn } from '@tanstack/react-start'
import { db } from '../db'
const getCount = createServerFn({ method: 'GET' }).handler(async () => db.count())
const increment = createServerFn({ method: 'POST' }).handler(async () => db.inc())
export const Route = createFileRoute('/x')({
  loader: async () => await getCount(),
  component: Home,
  server: { handlers: { GET: async () => new Response('hi' + db.count()) } },
  headers: () => ({ 'x-a': String(db.count()) }),
  ssr: 'data-only',
  staticData: { title: 'x' },
})
function Home() {
  const state = Route.useLoaderData()
  return <button onClick={() => increment()}>{state}</button>
}
