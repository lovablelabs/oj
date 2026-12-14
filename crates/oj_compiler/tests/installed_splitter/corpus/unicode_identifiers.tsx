import { createFileRoute } from '@tanstack/react-router'
const données = { n: 1 }
const Página = () => <div>{données.n} 日本語</div>
function ошибка() { return <p>Ошибка</p> }
export const Route = createFileRoute('/x')({
  loader: () => données,
  component: Página,
  errorComponent: ошибка,
})
