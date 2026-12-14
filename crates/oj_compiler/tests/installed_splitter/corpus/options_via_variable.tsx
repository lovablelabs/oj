import { createFileRoute } from '@tanstack/react-router'
import { fetchX } from './api'
const helper = (n: number) => n * 2
const options = {
  loader: async ({ params }: { params: { id: string } }) => fetchX(helper(1), params.id),
  component: Page,
  errorComponent: ({ error }: { error: Error }) => <p>{String(error)} {helper(2)}</p>,
}
export const Route = createFileRoute('/x/$id')(options)
function Page() { const d = Route.useLoaderData(); return <div>{helper(3)}{d}</div> }
