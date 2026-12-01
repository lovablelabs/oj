import { createFileRoute } from "@tanstack/react-router";

import "./about.scss";
import "./prose.css";
// A `?inline` sheet goes through the config too, its plain `@import` inlined ahead of the plugins.
import inlineCss from "./prose-inline.css?inline";

export const Route = createFileRoute("/about")({
  component: () => (
    <section className="about">
      <h1 className="about__title mt-2">about</h1>
      <style dangerouslySetInnerHTML={{ __html: inlineCss }} />
      <div className="prose">
        <p>a paragraph</p>
        <blockquote>a quote</blockquote>
      </div>
    </section>
  ),
});
