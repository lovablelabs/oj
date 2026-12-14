import { createFileRoute } from '@tanstack/react-router'
import { base } from './base'
const extra = { staticData: { a: 1 } }
export const Route = createFileRoute('/x')({
  ...base,
  ...extra,
  component: () => <div>{extra.staticData.a}</div>,
  loader: () => extra.staticData,
})
