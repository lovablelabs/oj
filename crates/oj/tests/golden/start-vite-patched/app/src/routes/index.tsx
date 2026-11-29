import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute("/")({
  component: Index,
});

function Index() {
  return <h1>{import.meta.env.VITE_TITLE}</h1>;
}
