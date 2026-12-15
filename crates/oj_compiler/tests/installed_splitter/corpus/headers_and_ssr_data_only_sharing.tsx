import { createFileRoute } from '@tanstack/react-router'
import { getToken } from '../auth'
const cacheHeaders = () => ({ 'cache-control': 'no-store', token: getToken() })
export const Route = createFileRoute('/x')({
  headers: cacheHeaders,
  ssr: 'data-only',
  loader: () => cacheHeaders(),
  component: () => <div>{String(cacheHeaders())}</div>,
})
