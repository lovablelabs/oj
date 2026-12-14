import { createFileRoute, lazyRouteComponent } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({
  component: lazyRouteComponent(() => import('./x'), 'X'),
  loader: async () => (await import('./data')).load(),
})
