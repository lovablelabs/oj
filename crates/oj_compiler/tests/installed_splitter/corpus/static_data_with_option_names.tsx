import { createFileRoute } from '@tanstack/react-router'
const meta = { component: 'not-a-route-option', loader: 1 }
export const Route = createFileRoute('/x')({
  staticData: { component: 'x', loader: 'y' },
  component: () => <div>{meta.component}</div>,
  loader: () => meta.loader,
})
