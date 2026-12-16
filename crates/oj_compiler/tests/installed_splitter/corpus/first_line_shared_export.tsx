export const label = 'x'
import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({
  component: () => <div>{label}</div>,
  errorComponent: () => <p>{label}</p>,
})
