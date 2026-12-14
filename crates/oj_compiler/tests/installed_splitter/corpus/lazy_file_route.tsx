import { createLazyFileRoute } from '@tanstack/react-router'
const helper = () => 1
export const Route = createLazyFileRoute('/x')({
  component: () => <div>{helper()}</div>,
})
