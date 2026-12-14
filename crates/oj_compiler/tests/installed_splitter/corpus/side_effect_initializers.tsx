import { createFileRoute } from '@tanstack/react-router'
import { createTracker, register } from './track'
const tracker = createTracker()
const registered = register(tracker)
export const Route = createFileRoute('/x')({
  component: () => <div>{tracker.n}{registered}</div>,
})
