import { createFileRoute, lazyRouteComponent, lazyFn } from '@tanstack/react-router'
const $$splitComponentImporter = () => import('./other')
export const Route = createFileRoute('/x')({
  component: () => <div/>,
  errorComponent: lazyRouteComponent(() => import('./e'), 'E'),
  loader: lazyFn(() => import('./l'), 'loader'),
})
