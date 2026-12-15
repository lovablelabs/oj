import { createFileRoute } from '@tanstack/react-router'
const img = new URL('./a.png', import.meta.url).href
const Comp: React.FC = () => <img src={img}/>
export const Route = createFileRoute('/x')({ component: Comp, head: () => ({ links: [{ rel: 'preload', href: img }] }) })
