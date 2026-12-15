import { createFileRoute } from '@tanstack/react-router'
enum Status { Ok, Err }
namespace Util { export const f = () => Status.Ok }
const use = () => Util.f()
export const Route = createFileRoute('/x')({
  loader: () => use(),
  component: () => <div>{use()}{Status.Err}</div>,
})
