import { createFileRoute } from '@tanstack/react-router'
type Item = { id: string }
interface Loaded { items: Item[] }
const parse = (x: unknown): Loaded => x as Loaded
export const Route = createFileRoute('/x')({
  loader: async (): Promise<Loaded> => parse(await fetch('/i')),
  component: () => { const d: Loaded = Route.useLoaderData(); const i: Item = d.items[0]; return <div>{i.id}</div> },
})
