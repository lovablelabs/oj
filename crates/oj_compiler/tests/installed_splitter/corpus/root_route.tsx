import { createRootRoute, Outlet } from '@tanstack/react-router'
import { Nav } from './nav'
function shell({ children }: { children: React.ReactNode }) { return <html><body>{children}</body></html> }
export const Route = createRootRoute({
  shellComponent: shell,
  component: () => <><Nav/><Outlet/></>,
  notFoundComponent: NotFound,
  errorComponent: function errorBoundary() { return <p>e</p> },
  server: { handlers: {} },
  ssr: false,
  headers: () => ({}),
})
function NotFound() { return <p>404</p> }
