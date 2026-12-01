import "./lazy.css";

export function lazy() {
  const value = null ?? "lazy";
  return value?.toUpperCase();
}
