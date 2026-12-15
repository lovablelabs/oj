import { createFileRoute } from '@tanstack/react-router'
const API = import.meta.env.VITE_API_URL
const dev = import.meta.env.DEV
export const Route = createFileRoute('/x')({
  loader: () => fetch(API + '/x'),
  component: () => <div>{API}{dev ? 'dev' : 'prod'}</div>,
})
