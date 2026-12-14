import { createFileRoute } from '@tanstack/react-router'
class Store { n = 1; get() { return this.n } }
enum Mode { A = 'a', B = 'b' }
type Shape = { n: number }
interface Props { m: Mode }
declare const injected: string
const store = new Store()
export const Route = createFileRoute('/x')({
  loader: (): Shape => ({ n: store.get() + Mode.A.length + injected.length }),
  component: (props: Props) => <div>{store.get()}{Mode.B}{injected}{props.m}</div>,
})
