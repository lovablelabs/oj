import { createFileRoute } from '@tanstack/react-router'
import { Comp as Imported } from './c'
const Comp = () => <Imported/>
export const Route = createFileRoute('/x')({ component: Comp, pendingComponent: Imported })
