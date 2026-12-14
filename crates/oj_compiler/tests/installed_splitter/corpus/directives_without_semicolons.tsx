'use client'
'use strict'
import { createFileRoute } from '@tanstack/react-router'
const a = 1
export const Route = createFileRoute('/x')({
  loader: () => a,
  component: () => <div>{a}</div>,
})
