import { createFileRoute } from '@tanstack/react-router'
import { util, other } from './u'
function Comp() {
  const used = util()
  const unused = other()
  return <div>{used}</div>
}
export const Route = createFileRoute('/x')({ component: Comp })
