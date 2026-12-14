import { createFileRoute } from '@tanstack/react-router'
import { z } from 'zod'
const search = z.object({ q: z.string() })
const useQ = () => Route.useSearch().q
export const Route = createFileRoute('/x')({
  validateSearch: search,
  loader: ({ deps }) => deps,
  loaderDeps: ({ search }) => search,
  component: () => <div>{useQ()}</div>,
  errorComponent: () => <p>{useQ()}</p>,
})
