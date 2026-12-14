import { createFileRoute } from '@tanstack/react-router'
import Comp from './comp'
import './comp'
import { loaderFn } from './loader'
import './loader'
export const Route = createFileRoute('/x')({
  codeSplitGroupings: [['loader'], ['component']],
  component: Comp,
  loader: loaderFn,
})
