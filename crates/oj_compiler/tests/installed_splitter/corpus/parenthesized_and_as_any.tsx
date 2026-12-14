import { createFileRoute } from '@tanstack/react-router'
const Comp = () => <div/>
const Err = () => <p/>
export const Route = createFileRoute('/x')({
  component: (Comp),
  errorComponent: (Err as any),
})
