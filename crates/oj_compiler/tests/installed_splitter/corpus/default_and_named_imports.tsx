import { createFileRoute } from '@tanstack/react-router'
import Page, { Err } from './page'
import '../side'
export const Route = createFileRoute('/x')({
  component: Page,
  errorComponent: Err,
})
