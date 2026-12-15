import { createFileRoute } from '@tanstack/react-router'
import { Err } from './err'
export const Route = createFileRoute('/x')({
  component: undefined,
  errorComponent: null,
  notFoundComponent: false,
  pendingComponent: true,
  loader: undefined,
})
