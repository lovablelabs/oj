import { createFileRoute } from '@tanstack/react-router'
import React, { lazy } from 'react'
import { withAuth } from './auth'
const Inner = () => <div/>
const flag = Math.random() > 0.5
export const Route = createFileRoute('/x')({
  component: withAuth(Inner),
  notFoundComponent: flag ? Inner : () => <p/>,
  pendingComponent: React.lazy(() => import('./p')),
})
