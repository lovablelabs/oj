import { createStart, createMiddleware } from "@tanstack/react-start";

const logMiddleware = createMiddleware().server(async ({ next }) => next());

export const startInstance = createStart(() => ({
  requestMiddleware: [logMiddleware],
}));
