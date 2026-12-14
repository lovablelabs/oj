import { createFileRoute } from '@tanstack/react-router'
const Page = () => <div/>
const Route = createFileRoute('/x')({
  component: Page,
  loader: () => 1,
})
export { Route }
