import { createFileRoute } from '@tanstack/react-router'
import { queryOptions } from '@tanstack/react-query'
const postQuery = (id: string) => queryOptions({ queryKey: ['p', id], queryFn: () => fetch('/p/' + id) })
export const Route = createFileRoute('/posts/$postId')({
  beforeLoad: ({ context, params: { postId } }) => { context.auth.check(postId) },
  loader: async ({ params: { postId }, context: { queryClient } }) => queryClient.ensureQueryData(postQuery(postId)),
  component: PostComponent,
})
function PostComponent() {
  const { postId } = Route.useParams()
  const q = postQuery(postId)
  return <div>{String(q.queryKey)}</div>
}
