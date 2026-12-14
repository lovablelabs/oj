import { createFileRoute } from '@tanstack/react-router'
import { makeBits } from './bits'
const { component: MyComp, loader: myLoader, pending } = makeBits()
export const Route = createFileRoute('/x')({
  component: MyComp,
  loader: myLoader,
  pendingComponent: pending,
})
