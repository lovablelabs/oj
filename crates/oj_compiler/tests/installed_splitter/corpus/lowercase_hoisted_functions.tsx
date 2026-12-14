import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({
  component: page,
  errorComponent: errorView,
  pendingComponent: pending,
})
function page() { return <div>{pending()}</div> }
function errorView() { return <p/> }
const pending = () => <p/>
