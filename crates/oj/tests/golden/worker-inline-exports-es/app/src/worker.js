export const x = 1;
export function f() {
  return x;
}
self.onmessage = () => self.postMessage(f());
