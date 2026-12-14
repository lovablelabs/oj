import { createFileRoute } from '@tanstack/react-router'
const NF = () => <p/>
export const Route = createFileRoute('/x')({
  component: () => <div/>,
  notFoundComponent: NF!,
})
