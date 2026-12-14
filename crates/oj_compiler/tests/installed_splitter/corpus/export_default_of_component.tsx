import { createFileRoute } from '@tanstack/react-router'
const Page = () => <div/>
export default Page
export const Route = createFileRoute('/x')({ component: Page, loader: () => 1 })
