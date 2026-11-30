import type { ReactNode } from "react";

import styles from "./card.module.css";

export function Card({ title, children }: { title: string; children: ReactNode }) {
  return (
    <article className={`${styles.card} animate-rise`}>
      <h2 className={styles.title}>{title}</h2>
      {children}
    </article>
  );
}
