import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({ component: Comp, errorComponent: Err })
var Comp = () => <div/>
var Err = function () { return <p/> }
