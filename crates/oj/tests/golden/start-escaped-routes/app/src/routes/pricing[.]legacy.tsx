import { createFileRoute, Link } from "@tanstack/react-router";

import { formatPrice } from "./-helpers";
import "../pricing.css";

// `pricing[.]legacy.tsx`: the escaped dot is part of the path, not a route
// separator, so this is the page `/pricing.legacy`, not `/pricing/legacy`.
export const Route = createFileRoute("/pricing.legacy")({
  head: () => ({ meta: [{ title: "Legacy pricing" }] }),
  component: Pricing,
});

const plans = [
  { name: "starter", cents: 900 },
  { name: "team", cents: 4900 },
];

function Pricing() {
  return (
    <section className="pricing">
      <h1>Legacy pricing</h1>
      <ul>
        {plans.map((plan) => (
          <li key={plan.name}>
            {plan.name}: <span className="legacy">{formatPrice(plan.cents)}</span>
          </li>
        ))}
      </ul>
      <Link to="/">home</Link>
    </section>
  );
}
