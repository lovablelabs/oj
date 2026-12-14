import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({
  codeSplitGroupings: [['component'], ['component']],
  component: () => <div/>,
})
