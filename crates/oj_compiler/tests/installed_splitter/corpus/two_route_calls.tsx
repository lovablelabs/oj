import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({ component: () => <div>x</div> })
export const Other = createFileRoute('/y')({ component: () => <div>y</div> })
