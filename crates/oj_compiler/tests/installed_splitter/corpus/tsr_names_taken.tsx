import { createFileRoute } from '@tanstack/react-router'
const TSRSplitComponent = 1
function TSRFastRefreshAnchor() { return null }
const TSRPendingComponent = () => <p/>
const pending = () => <p>{TSRSplitComponent}</p>
export const Route = createFileRoute('/x')({
  component: () => <div>{TSRFastRefreshAnchor()}{TSRPendingComponent()}</div>,
  pendingComponent: pending,
})
