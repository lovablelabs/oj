import { createMiddleware, createStart } from "@tanstack/react-start";

// A request middleware stamping every response the server sends (a copy: a
// redirect's headers are immutable), and a function middleware handing every
// server function a context entry.
const stampResponse = createMiddleware({ type: "request" }).server(async ({ next }) => {
  const result = await next();
  const response = new Response(result.response.body, result.response);
  response.headers.set("x-request-middleware", "golden");
  return { ...result, response };
});

const stampContext = createMiddleware({ type: "function" }).server(({ next }) =>
  next({ context: { stamp: "golden" } }),
);

// No SSR unless a route asks for it.
export const startInstance = createStart(() => ({
  defaultSsr: false,
  requestMiddleware: [stampResponse],
  functionMiddleware: [stampContext],
}));
