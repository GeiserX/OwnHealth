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

/** Which sentence a document that carries another tool's OCR layer gets (`scannerLayerNote`). */
export type ScannerLayerNote = 'unused' | 'read';

/**
 * The note for a scan whose own invisible OCR layer was not used. The document flag
 * `scanner_ocr_layer` lists the pages that carry such a layer. `'unused'` says only that the layer was
 * not used. `'read'` adds that OwnHealth's OCR read the page: it needs `pagesInfo`, and an `ocr` entry
 * in the own flags of every listed page. The Documents list is sent no page details, so it can only
 * ever get `'unused'`. A missing or malformed flag gives no note.
 */
export function scannerLayerNote(
	flags: Record<string, unknown> | null | undefined,
	pagesInfo?: readonly { page_no: number; flags?: Record<string, unknown> | null }[] | null
): ScannerLayerNote | null {
	const pages: unknown = flags?.scanner_ocr_layer;
	if (!Array.isArray(pages) || !pages.length) return null;
	if (!pages.every((n) => Number.isInteger(n) && n > 0)) return null;
	if (!pagesInfo) return 'unused';
	const read = (n: number) =>
		pagesInfo.some((p) => p.page_no === n && !!p.flags && typeof p.flags === 'object' && 'ocr' in p.flags);
	return pages.every(read) ? 'read' : 'unused';
}
