// A computed specifier the bundler is told to leave alone, in a function
// no build-time code calls.
export function loadLocale(locale: string): Promise<{ default: Record<string, string> }> {
  const specifier = `/locales/${locale}.js`;
  return import(/* @vite-ignore */ specifier);
}
