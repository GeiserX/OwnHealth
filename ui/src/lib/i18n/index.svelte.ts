const browser = typeof window !== 'undefined';
import type { Key } from './dict';
import { dirOf, intlLocale, pickLang, tableOf, type Lang } from './langs';
import { saved } from '#lib/storage';

export type { Key, Lang };

function initialLang(): Lang {
	if (!browser) return 'en';
	return pickLang(new URLSearchParams(location.search).get('lang'), saved.getItem('oh.lang'), navigator.language);
}

/** Current UI language. Read `i18n.lang`; change it with `setLang`. */
export const i18n = $state<{ lang: Lang }>({ lang: initialLang() });

export function setLang(lang: Lang): void {
	i18n.lang = lang;
	if (browser) {
		saved.setItem('oh.lang', lang);
		markPage(lang);
	}
}

/** `<html lang dir>` for a language. src/app.html sets them before the first paint, by the same rule. */
export function markPage(lang: Lang): void {
	document.documentElement.lang = lang;
	document.documentElement.dir = dirOf(lang);
}

/** Translate a key in the current language (the key itself when no language has it). Every registry
 *  language has every key (langs.ts), so there is no fallback to English. */
export function t(key: Key | string): string {
	return (tableOf(i18n.lang) as Record<string, string>)[key] ?? key;
}

/** Format a number the way the current language writes it (decimal comma in Spanish). */
export function fmtNum(value: number, digits?: number): string {
	return new Intl.NumberFormat(intlLocale(i18n.lang), {
		minimumFractionDigits: digits,
		maximumFractionDigits: digits ?? 2
	}).format(value);
}
