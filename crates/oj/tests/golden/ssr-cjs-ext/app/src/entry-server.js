export async function render() {
  const { page } = await import("./page.js");
  return page();
}
