import { createServerFn } from "@tanstack/react-start";

export const countLetters = createServerFn({ method: "GET" })
  .inputValidator((word: string) => word)
  .handler(async ({ data }) => data.length);

export const countVowels = createServerFn({ method: "GET" })
  .inputValidator((word: string) => word)
  .handler(async ({ data }) => (data.match(/[aeiou]/gi) ?? []).length);
