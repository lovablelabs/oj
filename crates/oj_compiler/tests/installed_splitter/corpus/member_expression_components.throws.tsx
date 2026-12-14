import { createFileRoute } from '@tanstack/react-router'
import * as UI from './ui'
import * as NF from './nf'
import Icons from './icons'
export const Route = createFileRoute('/x')({
  component: () => <div/>,
  pendingComponent: UI.Spinner,
  errorComponent: Icons.Error,
  notFoundComponent: NF.default,
})
