import { createFileRoute, type RouteComponent } from '@tanstack/react-router'
const Page = (() => <div/>) satisfies RouteComponent
export const Route = createFileRoute('/x')({
  component: Page,
  notFoundComponent: (() => <p>nf</p>) satisfies RouteComponent,
})
