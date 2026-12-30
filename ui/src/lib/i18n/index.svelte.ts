const browser = typeof window !== 'undefined';
import { dict, type Key } from './dict';
import { BROWSER_DEFAULT, dirOf, intlLocale, loadTable, pickLang, type Lang, type Table } from './langs';
import { switcher, type Switched } from './switch';
import { saved } from '#lib/storage';

export type { Key, Lang };

function initialLang(): Lang {
	if (!browser) return 'en';
	return pickLang(new URLSearchParams(location.search).get('lang'), saved.getItem('oh.lang'), navigator.language);
}

/** Current UI language. Read `i18n.lang`; change it with `setLang`. */
export const i18n = $state<{ lang: Lang }>({ lang: initialLang() });

export async function setLang(lang: Lang): Promise<Switched> {
	const done = await change(lang);
	if (done === 'shown' && browser) {
		saved.setItem('oh.lang', lang);
		markPage(lang);
	}
	return done;
}

// The strings read so far. `i18n.lang` names a language that is here, except before `langReady`.
const words: Partial<Record<Lang, Table>> = { en: dict.en, es: dict.es };
const change = switcher(
	async (lang) => words[lang] ?? loadTable(lang),
	(lang, table) => {
		words[lang] = table;
		i18n.lang = lang;
	}
);

/** Settles when the first language can be shown; routes/+layout.ts waits for it, so nothing is drawn
 *  before. If its strings cannot be read, the page starts in BROWSER_DEFAULT and the saved choice stays. */
export const langReady: Promise<void> = words[i18n.lang]
	? Promise.resolve()
	: change(i18n.lang).then((done) => {
			if (done === 'failed') i18n.lang = BROWSER_DEFAULT;
		});

/** `<html lang dir>` for a language. src/app.html sets them before the first paint, by the same rule. */
export function markPage(lang: Lang): void {
	document.documentElement.lang = lang;
	document.documentElement.dir = dirOf(lang);
}

/** Translate a key in the current language (the key itself when no language has it). Every registry
 *  language has every key (langs.ts), so there is no fallback to English for a single key. */
export function t(key: Key | string): string {
	return ((words[i18n.lang] ?? dict.en) as Record<string, string>)[key] ?? key;
}

/** Format a number the way the current language writes it (decimal comma in Spanish). */
export function fmtNum(value: number, digits?: number): string {
	return new Intl.NumberFormat(intlLocale(i18n.lang), {
		minimumFractionDigits: digits,
		maximumFractionDigits: digits ?? 2
	}).format(value);
}
