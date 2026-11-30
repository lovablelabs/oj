export interface Token {
  kind: "word" | "space" | "punct";
  text: string;
  offset: number;
}

const WORD = /^[\p{L}\p{N}_#*]+/u;
const SPACE = /^\s+/;

export function tokenize(source: string): Token[] {
  const tokens: Token[] = [];
  let offset = 0;
  let rest = source;
  while (rest.length > 0) {
    const word = WORD.exec(rest);
    const space = SPACE.exec(rest);
    const match = word ?? space;
    if (match) {
      tokens.push({ kind: word ? "word" : "space", text: match[0], offset });
      offset += match[0].length;
      rest = rest.slice(match[0].length);
    } else {
      tokens.push({ kind: "punct", text: rest[0], offset });
      offset += 1;
      rest = rest.slice(1);
    }
  }
  return tokens;
}
