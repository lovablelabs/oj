import { createFileRoute } from "@tanstack/react-router";

export const Route = createFileRoute("/catalog")({
  loader: () => ({ currency: "EUR" }),
});
