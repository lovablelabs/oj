import { createFileRoute } from '@tanstack/react-router'
function Comp() { return <div/> }
const helper = () => 1
const Route = createFileRoute('/x')({ component: Comp, loader: helper })
export { Route, Comp, helper }
