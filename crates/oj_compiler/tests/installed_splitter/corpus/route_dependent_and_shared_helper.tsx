import { createFileRoute } from '@tanstack/react-router'
const useData = () => Route.useLoaderData()
const format = (d: unknown) => String(d)
export const Route = createFileRoute('/x')({
  loader: () => format(1),
  component: () => <div>{format(useData())}</div>,
  errorComponent: () => <p>{format(useData())}</p>,
})
