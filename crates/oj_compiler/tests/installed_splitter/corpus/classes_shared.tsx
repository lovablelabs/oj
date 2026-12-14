import { createFileRoute } from '@tanstack/react-router'
export class Model { static n = 1 }
abstract class Base { abstract run(): number }
class Impl extends Base { run() { return Model.n } }
export const Route = createFileRoute('/x')({
  loader: () => new Impl().run(),
  component: () => <div>{new Impl().run()}</div>,
})
