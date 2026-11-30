import { createFileRoute } from "@tanstack/react-router";
import { useEffect, useState } from "react";

import initMul from "../wasm/mul.wasm?init";
import mulUrl from "../wasm/mul.wasm?url";

// Vite's own wasm forms, in a route the Worker renders too: `?init` (in the
// browser Vite's helper fetches and instantiates the emitted file; on the
// Worker the Cloudflare plugin rewrites it into an import of the module) and
// `?url` (the emitted asset's URL). The module is over the inline limit, so
// both sides emit it as a file.
export const Route = createFileRoute("/about")({
  component: About,
});

function About() {
  const [product, setProduct] = useState<number | null>(null);
  useEffect(() => {
    initMul().then((instance) => {
      const mul = instance.exports.mul as (a: number, b: number) => number;
      setProduct(mul(6, 7));
    });
  }, []);
  return (
    <section>
      <h1>about</h1>
      <p>{product ?? "…"}</p>
      <a href={mulUrl}>mul.wasm</a>
    </section>
  );
}
