import { createFileRoute } from '@tanstack/react-router'
function Same() { return <div/> }
export const Route = createFileRoute('/x')({
  component: Same,
  errorComponent: Same,
  notFoundComponent: Same,
})
