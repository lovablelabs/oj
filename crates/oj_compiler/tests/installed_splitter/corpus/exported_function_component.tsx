import { createFileRoute } from '@tanstack/react-router'
export function Comp() { return <div/> }
export const Route = createFileRoute('/x')({ component: Comp, errorComponent: () => <p/> })
