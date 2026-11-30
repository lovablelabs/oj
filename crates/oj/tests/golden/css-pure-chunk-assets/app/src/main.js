export async function both() {
  const [{ a }, { b }] = await Promise.all([import("./a.js"), import("./b.js")]);
  return a + b;
}

both().then((text) => console.log(text));
