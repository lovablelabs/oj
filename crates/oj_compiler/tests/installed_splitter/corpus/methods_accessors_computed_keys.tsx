import { createFileRoute } from '@tanstack/react-router'
import { fetchPosts } from '../posts'
export const Route = createFileRoute('/x')({
  async loader({ params }) { return fetchPosts(params) },
  component() { return <div>posts</div> },
  get errorComponent() { return ErrorView },
  ['notFoundComponent']: NF,
  'pendingComponent': () => <p>..</p>,
})
function ErrorView() { return <p>err</p> }
function NF() { return <p>nf</p> }
