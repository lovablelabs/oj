import { RouteError } from './route-error'
import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({
  component: () => <div />,
  errorComponent: RouteError,
})
