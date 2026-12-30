// The UI language registry. Adding a language is one data PR:
// - its file next to this one (`de.ts`: `export const de: Table = { ... }`, every key of dict.en),
//   its entry below and its line in tables.ts. The Table type fails `pnpm run check` on a missing or
//   unknown key, and tests/langs.test.ts fails on an empty one;
// - its code in the server registry, `ownhealth_core::langs::LANGS` (a server test keeps the two lists
//   equal), its strings in data/ and its wording-lint patterns (the server tests name each one missing).
// en and es stay in dict.ts, where every UI slice adds its keys.
// The browser fetches a language when it is shown: this file imports no table but dict.ts, and tables.ts
// (every language at once) is for the tests. English and Spanish share dict.ts, so both are always there.
import { dict, type Key } from './dict.ts';

/** Every UI string of one language. */
export type Table = Readonly<Record<Key, string>>;

export interface LangEntry {
	/** ISO 639-1, the code the server and the URL (`?lang=`) use. */
	code: string;
	/** The picker button. */
	label: string;
	/** The language's own name for itself (the picker's tooltip). */
	name: string;
	/** The BCP 47 locale for numbers, dates and plurals. */
	intl: string;
	/** Fetches its strings. Rejects when the file cannot be read, as with no connection. */
	load: () => Promise<Table>;
}

/** The languages, in picker order. The first is the default of a new login on the server. */
export const LANGS = [
	{ code: 'es', label: 'ES', name: 'Español', intl: 'es-ES', load: async () => dict.es },
	{ code: 'en', label: 'EN', name: 'English', intl: 'en-GB', load: async () => dict.en },
	{ code: 'de', label: 'DE', name: 'Deutsch', intl: 'de-DE', load: async () => (await import('./de.ts')).de },
	{ code: 'fr', label: 'FR', name: 'Français', intl: 'fr-FR', load: async () => (await import('./fr.ts')).fr },
	{ code: 'ca', label: 'CA', name: 'Català', intl: 'ca-ES', load: async () => (await import('./ca.ts')).ca },
	{ code: 'it', label: 'IT', name: 'Italiano', intl: 'it-IT', load: async () => (await import('./it.ts')).it },
	{ code: 'pt', label: 'PT', name: 'Português', intl: 'pt-PT', load: async () => (await import('./pt.ts')).pt }
] as const satisfies readonly LangEntry[];

export type Lang = (typeof LANGS)[number]['code'];

/** The registry languages written right to left (none yet). The page's `dir` follows it. */
export const RTL: readonly string[] = [];

/** The writing direction of a language, for `<html dir>`. */
export function dirOf(lang: string): 'ltr' | 'rtl' {
	return RTL.includes(lang) ? 'rtl' : 'ltr';
}

/** The languages MCP speaks (`api_token.lang`), es and en whatever LANGS holds (server `MCP_LANGS`). */
export type McpLang = 'es' | 'en';

/** A server text in every registry language: `{ es, en }`. */
export type Localized<T = string> = Record<Lang, T>;
/** The same under a stem: `Suffixed<'short'>` is `{ short_es, short_en }`. */
export type Suffixed<P extends string, T = string> = { [K in Lang as `${P}_${K}`]: T };

const byCode = new Map<string, (typeof LANGS)[number]>(LANGS.map((l) => [l.code, l]));

export function isLang(v: unknown): v is Lang {
	return typeof v === 'string' && byCode.has(v);
}

/** Fetches the strings of a registry language. */
export function loadTable(lang: Lang): Promise<Table> {
	return byCode.get(lang)!.load();
}

/** The Intl locale of a registry language. */
export function intlLocale(lang: Lang): string {
	return byCode.get(lang)!.intl;
}

/** The language of a browser whose languages the registry lacks (server `BROWSER_DEFAULT`; a server
 * test keeps the two equal). */
export const BROWSER_DEFAULT: Lang = 'en';

/** The first language: `?lang=`, then the saved choice, then the browser's language, else BROWSER_DEFAULT. */
export function pickLang(query: string | null, saved: string | null, browser: string | undefined): Lang {
	if (isLang(query)) return query;
	if (isLang(saved)) return saved;
	const base = browser?.toLowerCase().split('-')[0];
	return isLang(base) ? base : BROWSER_DEFAULT;
}

/** What a table lacks against English: keys missing, keys with empty text, and keys English has not. */
export function missingKeys(table: Table): { missing: string[]; empty: string[]; extra: string[] } {
	const t = table as Record<string, string>;
	const en = Object.keys(dict.en);
	return {
		missing: en.filter((k) => !(k in t)),
		empty: en.filter((k) => k in t && !String(t[k]).trim()),
		extra: Object.keys(t).filter((k) => !(k in dict.en))
	};
}
