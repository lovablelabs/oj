import { createFileRoute } from '@tanstack/react-router'
declare const __VERSION__: string
declare function gtag(...a: any[]): void
export const Route = createFileRoute('/x')({
  loader: () => { gtag('load'); return __VERSION__ },
  component: () => <div>{__VERSION__}</div>,
})
