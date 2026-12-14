import { createFileRoute } from '@tanstack/react-router'
import { db } from '../db'
export const Route = createFileRoute('/api/users')({
  server: { handlers: { GET: async () => Response.json(await db.users()) } },
  loader: () => db.count(),
})
