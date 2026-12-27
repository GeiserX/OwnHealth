// Changing the language: the strings come first, then the page changes, so no key is ever shown.
import type { Lang, Table } from './langs.ts';

/** `shown`, `failed` (the strings could not be read, the page keeps its language) or `replaced` (a later
 *  pick came first). */
export type Switched = 'shown' | 'failed' | 'replaced';

/** One switch for the page. Only the last pick counts, also when an earlier one arrives after it. */
export function switcher(load: (lang: Lang) => Promise<Table>, show: (lang: Lang, table: Table) => void): (lang: Lang) => Promise<Switched> {
	let last = 0;
	return async (lang) => {
		const mine = ++last;
		const table = await load(lang).catch(() => null);
		if (mine !== last) return 'replaced';
		if (!table) return 'failed';
		show(lang, table);
		return 'shown';
	};
}
