export async function notify(text: string): Promise<string> {
  const title = text.length > 0 ? text : "empty push";
  return `push: ${title}`;
}
