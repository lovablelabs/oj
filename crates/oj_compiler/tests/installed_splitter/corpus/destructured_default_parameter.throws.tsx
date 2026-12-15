import { createFileRoute } from '@tanstack/react-router'
interface Props { m: string }
export const Route = createFileRoute('/x')({
  component: ({}: Props = { m: 'b' }) => <div/>,
})
