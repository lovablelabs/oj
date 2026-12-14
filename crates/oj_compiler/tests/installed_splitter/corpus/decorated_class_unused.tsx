import { createFileRoute } from '@tanstack/react-router'
import { injectable } from './di'
@injectable()
class Service {}
class Plain {}
const inst = new Plain()
export const Route = createFileRoute('/x')({
  component: () => <div>{String(inst)}</div>,
})
