import { createFileRoute } from '@tanstack/react-router'
import * as UI from './ui'
import Icons from './icons'
export const Route = createFileRoute('/x')({
  component: () => <UI.Card><svg:rect xlink:href="#a"/><Icons.Home/><UI.Card.Body data-x="1"/></UI.Card>,
})
