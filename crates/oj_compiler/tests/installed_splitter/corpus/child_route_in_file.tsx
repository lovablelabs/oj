import { createFileRoute, createRoute } from '@tanstack/react-router'
import { rootRoute } from './root'
const child = createRoute({ getParentRoute: () => Route, path: 'c', component: () => <div/> })
export const Route = createFileRoute('/x')({
  component: () => <div>{child.path}</div>,
  loader: () => child.path,
})
