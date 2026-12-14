import { createFileRoute } from '@tanstack/react-router'
import { fetchX } from './api'
export async function loader() { return fetchX() }
export const Page = () => <div/>
export const Route = createFileRoute('/x')({
  codeSplitGroupings: [['loader', 'component']],
  loader,
  component: Page,
})
