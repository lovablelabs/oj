import { createFileRoute } from '@tanstack/react-router'
export const Route = createFileRoute('/x')({
  server: { // server
    handlers: {}, // handlers
  }, // end
  component: () => <div/>, // comp
  // last
})
