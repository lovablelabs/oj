import { createFileRoute } from '@tanstack/react-router'
import { S } from './s'
export const Route = createFileRoute('/x')({
  'component': () => <div/>,
  "loader": () => S,
  'server': { handlers: {} },
  "ssr": false,
})
