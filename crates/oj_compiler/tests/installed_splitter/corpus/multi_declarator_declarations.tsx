import { createFileRoute } from '@tanstack/react-router'
const a = 1, b = 2, c = 3
const [d, e] = [4, 5], { f, ...rest } = { f: 6, g: 7 }
export const Route = createFileRoute('/x')({
  loader: () => a + d + f,
  component: () => <div>{a}{b}{e}{rest.g}</div>,
  errorComponent: () => <p>{c}</p>,
})
