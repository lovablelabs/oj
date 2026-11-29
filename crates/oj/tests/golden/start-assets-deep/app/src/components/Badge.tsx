"use client";

// A component file opening with a module directive, also read as text.
export function Badge({ label }: { label: string }) {
  return <span className="badge">{label}</span>;
}
