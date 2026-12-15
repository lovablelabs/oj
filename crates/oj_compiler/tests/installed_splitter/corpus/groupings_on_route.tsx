import { createFileRoute } from '@tanstack/react-router'
import { fetchA } from './a'
const shared = { x: 1 }
export const Route = createFileRoute('/x')({
  codeSplitGroupings: [['component', 'loader'], ['errorComponent']],
  loader: () => fetchA(shared.x),
  component: () => <div>{shared.x}</div>,
  errorComponent: () => <p>{shared.x}</p>,
  pendingComponent: () => <p>{shared.x}</p>,
})
