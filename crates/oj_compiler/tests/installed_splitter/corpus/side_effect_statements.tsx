import { createFileRoute } from '@tanstack/react-router'
import './styles.css'
import { track } from './track'
const shared = { n: 1 }
track('load', shared)
console.log('module evaluated')
shared.n++
export const Route = createFileRoute('/x')({
  loader: () => shared.n,
  component: () => <div>{shared.n}</div>,
})
