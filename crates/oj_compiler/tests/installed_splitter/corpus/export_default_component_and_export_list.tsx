import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({
  component: Page,
  errorComponent: Err,
})
export default function Page() { return <div>page</div> }
function Err() { return <p>e</p> }
export { Err }
