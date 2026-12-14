import { createFileRoute, type RouteComponent } from '@tanstack/react-router'
const Page = () => <div/>
const Err = (() => <p/>) as RouteComponent
export const Route = createFileRoute('/x')({
  component: Page as RouteComponent,
  errorComponent: Err,
  loader: (() => 1) as () => number,
})
