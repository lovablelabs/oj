import { createFileRoute } from '@tanstack/react-router'
const Comp = () => <div/>
export const Route = createFileRoute('/x')({
  component: Comp,
  pendingComponent: Comp,
})
