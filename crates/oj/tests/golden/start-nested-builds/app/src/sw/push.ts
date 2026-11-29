// The service worker a nested build bundles into one IIFE: its lazy import
// is inlined (`inlineDynamicImports`), its text minified.
const scope = self as unknown as {
  addEventListener(
    type: string,
    listener: (event: { data?: { text(): string }; waitUntil(p: Promise<unknown>): void }) => void,
  ): void;
};

scope.addEventListener("push", (event) => {
  const text = event.data?.text() ?? "";
  event.waitUntil(import("./notify").then((m) => m.notify(text)));
});
