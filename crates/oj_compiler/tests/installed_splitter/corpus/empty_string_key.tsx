import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({ '': 1, component: () => <div/> })
