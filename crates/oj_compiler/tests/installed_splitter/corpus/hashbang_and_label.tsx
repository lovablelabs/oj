#!/usr/bin/env node
import { createFileRoute } from '@tanstack/react-router'
const x = 1
outer: for (const i of [1]) { if (i) break outer }
export const Route = createFileRoute('/x')({ component: () => <div>{x}</div> })
