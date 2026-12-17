import Page, { Err } from './page'
import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({ component: Page, errorComponent: Err })
