import { createFileRoute } from "@tanstack/react-router";

import "./about.scss";
import "./prose.css";

export const Route = createFileRoute("/about")({
  component: () => (
    <section className="about">
      <h1 className="about__title mt-2">about</h1>
      <div className="prose">
        <p>a paragraph</p>
        <blockquote>a quote</blockquote>
      </div>
    </section>
  ),
});
