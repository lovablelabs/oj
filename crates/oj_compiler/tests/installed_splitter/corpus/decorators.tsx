import { createFileRoute } from '@tanstack/react-router'
function dec(target: any, ctx?: any) { return target }
@dec
class Service { @dec run() { return 1 } }
const svc = new Service()
export const Route = createFileRoute('/x')({
  loader: () => svc.run(),
  component: () => <div>{svc.run()}</div>,
})
