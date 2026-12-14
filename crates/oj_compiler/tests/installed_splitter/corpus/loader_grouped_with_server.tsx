import { createFileRoute } from '@tanstack/react-router'
import { db } from '../db'
const q = { sql: 'select 1' }
export const Route = createFileRoute('/x')({
  codeSplitGroupings: [['loader', 'component']],
  server: { handlers: { GET: () => db.run(q.sql) } },
  loader: () => db.run(q.sql),
  component: () => <div>{q.sql}</div>,
})
