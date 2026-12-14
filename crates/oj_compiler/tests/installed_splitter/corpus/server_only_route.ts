import { createFileRoute } from '@tanstack/react-router'
import { json } from '@tanstack/react-start'
import { db } from '../db'
const limit = 10
export const Route = createFileRoute('/api/items')({
  server: {
    handlers: {
      GET: async () => json(await db.items(limit)),
      POST: async ({ request }) => json(await db.add(await request.json(), limit)),
    },
  },
})
