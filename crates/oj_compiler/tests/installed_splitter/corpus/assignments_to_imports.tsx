import { createFileRoute } from '@tanstack/react-router'
import { mutable } from './m'
import * as ns from './n'
mutable.x = 1
ns.y = 2
export const Route = createFileRoute('/x')({
  component: () => <div>{mutable.x}{ns.y}</div>,
})
