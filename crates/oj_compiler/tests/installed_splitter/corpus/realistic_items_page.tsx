import { createFileRoute, Link, useNavigate } from '@tanstack/react-router'
import { useQuery } from '@tanstack/react-query'
import { z } from 'zod'
import { itemsQuery } from '@/lib/queries'
import { Button } from '@/components/ui/button'
const searchSchema = z.object({ page: z.number().catch(1) })
export const Route = createFileRoute('/items')({
  validateSearch: searchSchema,
  loaderDeps: ({ search: { page } }) => ({ page }),
  loader: ({ context: { queryClient }, deps: { page } }) => queryClient.ensureQueryData(itemsQuery(page)),
  component: ItemsPage,
  pendingComponent: () => <div className="p-4">Loading…</div>,
  errorComponent: ({ error, reset }) => <div><p>{error.message}</p><Button onClick={reset}>Retry</Button></div>,
  notFoundComponent: () => <p>Not found</p>,
  head: () => ({ meta: [{ title: 'Items' }] }),
})
function ItemsPage() {
  const { page } = Route.useSearch()
  const navigate = useNavigate({ from: Route.fullPath })
  const { data } = useQuery(itemsQuery(page))
  return (
    <div>
      {data?.map((i) => <Link key={i.id} to="/items/$id" params={{ id: i.id }}>{i.name}</Link>)}
      <Button onClick={() => navigate({ search: { page: page + 1 } })}>Next</Button>
    </div>
  )
}
