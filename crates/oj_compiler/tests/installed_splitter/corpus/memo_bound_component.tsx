import { createFileRoute } from '@tanstack/react-router'
import { memo } from 'react'
const Comp = memo(function Comp() { return <div/> })
export const Route = createFileRoute('/x')({ component: Comp })
