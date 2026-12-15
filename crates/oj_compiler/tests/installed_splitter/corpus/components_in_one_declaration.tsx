import { createFileRoute } from '@tanstack/react-router'
const Comp = () => <div/>, Err = () => <p/>, NF = () => <p/>
export const Route = createFileRoute('/x')({ component: Comp, errorComponent: Err, notFoundComponent: NF })
