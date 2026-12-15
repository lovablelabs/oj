import { createFileRoute } from '@tanstack/react-router'
let Comp = () => <div/>
if (import.meta.env.DEV) { Comp = () => <div>dev</div> }
export const Route = createFileRoute('/x')({ component: Comp })
