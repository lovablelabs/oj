const PATHS: Record<string, string> = {
  menu: "M2 4h12M2 8h12M2 12h12",
  dot: "M8 8m-2 0a2 2 0 1 0 4 0a2 2 0 1 0-4 0",
  bold: "M4 2h5a3 3 0 0 1 0 6H4zM4 8h6a3 3 0 0 1 0 6H4z",
};

export function Icon({ name }: { name: keyof typeof PATHS }) {
  return (
    <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true">
      <path d={PATHS[name]} fill="none" stroke="currentColor" />
    </svg>
  );
}
