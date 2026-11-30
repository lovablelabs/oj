export interface Prefs {
  dark: boolean;
  compact: boolean;
}

const KEY = "prefs";

export function readPrefs(): Prefs {
  try {
    const raw = typeof localStorage === "undefined" ? null : localStorage.getItem(KEY);
    return raw ? (JSON.parse(raw) as Prefs) : { dark: false, compact: false };
  } catch {
    return { dark: false, compact: false };
  }
}

export function writePrefs(prefs: Prefs): Prefs {
  if (typeof localStorage !== "undefined") localStorage.setItem(KEY, JSON.stringify(prefs));
  return prefs;
}
