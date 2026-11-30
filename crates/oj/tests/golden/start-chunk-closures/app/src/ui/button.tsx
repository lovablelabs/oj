import { Icon } from "./icon";

export function Button({ label, onClick }: { label: string; onClick?: () => void }) {
  return (
    <button type="button" className="button" onClick={onClick}>
      <Icon name="dot" />
      {label}
    </button>
  );
}
