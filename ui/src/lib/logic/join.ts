// A household link (/join#code=…). The code rides in the fragment, which a browser never sends to a
// server, a proxy log or a Referer; the page reads it once and takes it out of the address bar.
import type { Lang } from '../i18n/langs';

/** The code a link's fragment carries, or '' when there is none. */
export function codeFromHash(hash: string): string {
	const h = hash.startsWith('#') ? hash.slice(1) : hash;
	for (const part of h.split('&')) {
		const [k, v] = part.split('=');
		if (k === 'code' && v) return decodeURIComponent(v);
	}
	return '';
}

/**
 * The language the page shows: the one the link suggests, until the visitor picks another. `start` is
 * the language when the page opened, `now` the current one.
 */
export function joinLang(suggested: Lang | undefined, start: Lang, now: Lang): Lang {
	return now !== start || !suggested ? now : suggested;
}
