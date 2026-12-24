// What the top-bar search suggests while the person types: the views whose name matches, then the
// profile's own biomarkers, medicines and documents that match, and always a last row that runs the
// search as Enter always did. Each row is a link, so a suggestion never changes data.
import { drugOf, type Identified } from './meds.ts';

export type SuggestKind = 'view' | 'marker' | 'med' | 'doc' | 'all';
export interface Suggestion {
	/** Stable across answers, so the chosen row stays chosen when results arrive or reorder. */
	id: string;
	kind: SuggestKind;
	label: string;
	hint?: string;
	href: string;
}

/** Fewer letters than this ask the server nothing: one letter matches nearly everything. */
export const SUGGEST_MIN = 2;
const PER_KIND = 5;

// Accents and case do not count, so "colesterol" finds "Colesterol" and "hemoglobina" finds "Hemoglobína".
const norm = (s: string) => s.normalize('NFD').replace(/\p{M}/gu, '').toLowerCase();
export const matches = (text: string, term: string): boolean => {
	const q = norm(term.trim());
	return q.length > 0 && norm(text).includes(q);
};

export function viewSuggestions(views: { path: string; label: string }[], term: string): Suggestion[] {
	return views.filter((v) => matches(v.label, term)).slice(0, PER_KIND).map((v) => ({ id: `view:${v.path}`, kind: 'view', label: v.label, href: v.path }));
}

/**
 * One row per biomarker the server matched (it searches names and synonyms, so no second filter here),
 * with the day of its newest value; it opens that biomarker's detail.
 */
export function markerSuggestions(items: { name: string; alias_group: string; date: string }[]): Suggestion[] {
	const newest = new Map<string, { name: string; date: string }>();
	for (const o of items) {
		const cur = newest.get(o.alias_group);
		if (!cur || o.date > cur.date) newest.set(o.alias_group, o);
	}
	return [...newest.entries()]
		.sort(([, a], [, b]) => a.name.localeCompare(b.name))
		.slice(0, PER_KIND)
		.map(([group, o]) => ({ id: `marker:${group}`, kind: 'marker', label: o.name, hint: o.date, href: `/biomarkers?code=${encodeURIComponent(group)}` }));
}

/** The medicines and supplements on record whose name, ingredient or drug matches; each opens the drug check for its drug. */
export function medSuggestions(records: Identified[], term: string): Suggestion[] {
	const text = (v: unknown) => (typeof v === 'string' && v.trim() ? v.trim() : null);
	const seen = new Set<string>();
	const out: Suggestion[] = [];
	for (const r of records) {
		const name = text(r.detail.name) ?? r.title;
		const drug = drugOf(r);
		if (![name, text(r.detail.ingredient) ?? '', drug].some((x) => matches(x, term)) || seen.has(norm(name))) continue;
		seen.add(norm(name));
		out.push({ id: `med:${norm(name)}`, kind: 'med', label: name, href: `/drug-check?drug=${encodeURIComponent(drug)}` });
	}
	return out.sort((a, b) => a.label.localeCompare(b.label)).slice(0, PER_KIND);
}

/** The documents the server's search returned; each opens the document list searched for the term. */
export function docSuggestions(docs: { id: string; name: string; day: string | null }[], term: string): Suggestion[] {
	const href = `/documents?q=${encodeURIComponent(term.trim())}`;
	return docs.slice(0, 3).map((d) => ({ id: `doc:${d.id}`, kind: 'doc', label: d.name || d.id.slice(0, 8), hint: d.day ?? undefined, href }));
}

/** The row the keyboard lands on after an arrow key, wrapping at both ends; -1 is "none yet". */
export function moveActive(active: number, count: number, down: boolean): number {
	if (count <= 0) return -1;
	if (down) return active + 1 >= count ? 0 : active + 1;
	return active <= 0 ? count - 1 : active - 1;
}

/**
 * What a set of answers was asked for: the profile and the term. Answers are shown only under the same
 * key, so a late answer for another profile or an older term never shows, and a profile switch hides
 * the last profile's rows at once.
 */
export const suggestKey = (slug: string, term: string): string => `${slug}\u0000${term.trim()}`;

export function boundRows(found: { key: string; rows: Suggestion[] } | null, key: string): Suggestion[] {
	return found && found.key === key ? found.rows : [];
}

/**
 * What stays on screen while a new answer is asked for: the last answer only when it was for this same
 * profile and term (a refresh), so the list does not blink; anything else is dropped at once.
 */
export function keptWhileAsking<T extends { key: string }>(found: T | null, key: string | null): T | null {
	return found && key !== null && found.key === key ? found : null;
}
