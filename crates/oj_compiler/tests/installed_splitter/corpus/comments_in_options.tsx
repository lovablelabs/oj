import { createFileRoute } from '@tanstack/react-router'
// @ts-ignore
import { untyped } from './untyped'
/** The page. */
const Page = () => (
  // @ts-ignore
  <div>{untyped}</div>
)
export const Route = createFileRoute('/x')({
  // the component
  component: Page, // trailing
  /* block */ loader: () => 1,
  errorComponent: /* inline */ () => <p/>,
})
