export const LOCALES = ["en", "fr"] as const;

export type Locale = (typeof LOCALES)[number];

export function detectLocale(): Locale {
  const wanted = typeof navigator === "undefined" ? "en" : navigator.language.slice(0, 2);
  return LOCALES.includes(wanted as Locale) ? (wanted as Locale) : "en";
}
