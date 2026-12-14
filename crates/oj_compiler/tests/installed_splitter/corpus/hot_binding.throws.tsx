import { createFileRoute } from '@tanstack/react-router'
const hot = 1
const hotData = 2
export const Route = createFileRoute('/x')({
  loader: () => hot + hotData,
  component: () => <div>{hot}</div>,
})
