import { createLazyFileRoute } from "@tanstack/react-router";

// Two JSON files over 10 kB, imported by default into a lazy route alone.
// Under `stringify: "auto"` the top-level array becomes `JSON.parse("…")`;
// the object, which gets a named export per key, stays a literal. The
// object is also imported as a URL: too big for the inline limit, so an
// emitted asset.
import catalog from "../data/catalog-large.json";
import catalogUrl from "../data/catalog-large.json?url";
import stock from "../data/stock-large.json";

export const Route = createLazyFileRoute("/catalog")({
  component: Catalog,
});

function Catalog() {
  const { currency } = Route.useLoaderData();
  const inStock = catalog.items.filter((item) => item.inStock);
  const onHand = new Map(stock.map((row) => [row.sku, row.onHand - row.reserved]));
  return (
    <section>
      <h1>{catalog.title}</h1>
      <p>
        {inStock.length} of {catalog.items.length} in stock, priced in {currency}; {stock.length} stock rows
      </p>
      <ul>
        {inStock.slice(0, 5).map((item) => (
          <li key={item.id}>
            {item.sku} {item.name} {item.price} {item.tags.join("/")} ({onHand.get(item.sku) ?? 0} on hand)
          </li>
        ))}
      </ul>
      <a href={catalogUrl} download>
        download
      </a>
    </section>
  );
}
