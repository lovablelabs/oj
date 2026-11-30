// `__mark` is not a function anywhere: a plugin's transform parses this
// module and replaces the call with the string it computes.
export const mark = __mark("alpha");

export function marked(label: string): boolean {
  return label.endsWith("#");
}
