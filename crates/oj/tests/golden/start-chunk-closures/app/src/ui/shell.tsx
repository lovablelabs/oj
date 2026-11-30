import type { ReactNode } from "react";

import logo from "../logo.svg?url";
import { Icon } from "./icon";

export function Shell({ children }: { children: ReactNode }) {
  return (
    <div className="shell">
      <header>
        <img src={logo} alt="" width={24} height={24} />
        <Icon name="menu" />
      </header>
      <main>{children}</main>
    </div>
  );
}
