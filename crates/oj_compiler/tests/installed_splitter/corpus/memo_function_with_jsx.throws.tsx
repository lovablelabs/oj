import { createFileRoute } from '@tanstack/react-router'
import { memo } from 'react'
export const Route = createFileRoute('/x')({
  component: () => <div/>,
  errorComponent: memo(function Err() { return <p/> }),
})
