import { createFileRoute } from '@tanstack/react-router'
import { Spinner } from '@/components/spinner'
import { wait } from '@/lib/wait'
export const Route = createFileRoute('/x')({
  loader: async () => { await wait(10); return Spinner.name },
  pendingComponent: Spinner,
  component: () => <Spinner/>,
})
