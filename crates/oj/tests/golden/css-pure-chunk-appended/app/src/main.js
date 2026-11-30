export async function all() {
  const [{ a }, { b }, { c }] = await Promise.all([import("./a.js"), import("./b.js"), import("./c.js")]);
  return a + b + c;
}

all().then((text) => console.log(text));
