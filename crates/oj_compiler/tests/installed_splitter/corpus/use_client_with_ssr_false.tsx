'use client'
import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({
  component: () => <div/>,
  ssr: false,
})
