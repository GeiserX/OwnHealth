// The Documents page: every file imported for the profile, newest first.

/**
 * The year groups of the Documents page, in list order. A document goes under the year of its
 * evidence day (its collection day, else its report day), the day the Done picker and the timeline
 * show; a document with neither date goes to one `undated` group.
 */
export function isGenomeDocument(docType: string | null | undefined): boolean {
	return docType === 'genome' || docType === 'genomics' || docType === 'vcf';
}

export function documentYears<D extends { evidence_day?: string | null }>(rows: D[], undated: string): [string, D[]][] {
	const out = new Map<string, D[]>();
	for (const d of rows) {
		const y = d.evidence_day?.slice(0, 4) || undated;
		const g = out.get(y);
		if (g) g.push(d);
		else out.set(y, [d]);
	}
	return [...out];
}

/**
 * Whether the import-review page opens its upload panel now for the profile on screen. It opens once
 * per profile, when that profile's own queue has come back empty: a queue still on its way, or the one
 * of the profile before (shown until the new one arrives), decides nothing. `shown` holds the profiles
 * already decided, so coming back to one never opens its panel again; a profile is added to it here.
 */
export function uploadStartsOpen(
	shown: Set<string>,
	slug: string,
	queue: { slug: string; items: readonly unknown[] } | null,
	loading: boolean,
	openingDocument: boolean
): boolean {
	if (!slug || shown.has(slug) || !queue || loading || queue.slug !== slug) return false;
	shown.add(slug);
	return !queue.items.length && !openingDocument;
}

/** The address of this page with the search term set to `q`, or without one when `q` is blank. */
export function withDocsQuery(url: { href: string }, q: string): string {
	const u = new URL(url.href);
	const v = q.trim();
	if (v) u.searchParams.set('q', v);
	else u.searchParams.delete('q');
	return u.pathname + u.search + u.hash;
}
