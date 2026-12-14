import { createFileRoute } from '@tanstack/react-router'
const g = 'component'
export const Route = createFileRoute('/x')({
  codeSplitGroupings: [[g]],
  component: () => <div/>,
})
