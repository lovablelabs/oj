import { createFileRoute } from '@tanstack/react-router'
const component = () => <div/>
const loader = () => 1
const errorComponent = () => <p/>
export const Route = createFileRoute('/x')({ component, loader, errorComponent })
