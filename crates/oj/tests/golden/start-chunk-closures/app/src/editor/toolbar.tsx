import { Button } from "@app/ui/button";
import { Icon } from "@app/ui/icon";
import type { Model } from "./model";

export function Toolbar({ model }: { model: Model }) {
  return (
    <div className="toolbar">
      <Icon name="bold" />
      {model.plugins.map((p) => (
        <Button key={p.name} label={p.name} onClick={() => model.apply(p.name)} />
      ))}
    </div>
  );
}
