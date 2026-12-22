// Documents, Genome, Biomarkers and the drug check take the top-bar term in page state, never in the
// address (#490): a document term, a gene, an rsID, a lab name or a drug then reaches no copied link,
// bookmark or history list, and a reload drops it. Only the tab's own back and forward steps keep the
// state. The page and the parameter that carry the term:
const TERM_IN_STATE = new Map<string, 'q' | 'drug'>([
	['/documents', 'q'],
	['/genome', 'q'],
	['/biomarkers', 'q'],
	['/drug-check', 'drug']
]);

/** The Documents filter a navigation sets: its term, or none, so a plain visit clears an earlier filter. */
export function docsFilter(state: { q?: string }): { q: string; applied: string } {
	const q = state.q ?? '';
	return { q, applied: q.trim() };
}

/** How the top bar opens a target: the term moves from the address into page state. */
export function searchNav(href: string): { url: string; state: { q?: string; drug?: string } } {
	const u = new URL(href, 'http://h');
	const key = TERM_IN_STATE.get(u.pathname);
	const v = key ? u.searchParams.get(key) : null;
	if (!key || v === null) return { url: href, state: {} };
	u.searchParams.delete(key);
	return { url: u.pathname + u.search + u.hash, state: { [key]: v } };
}

const ORF = '(?:C(?:[1-9]|1\\d|2[0-2]|X|Y)ORF[1-9]\\d*[A-Z]?)';
const ORF_SYMBOL = new RegExp(`^(?=(?:[A-Z0-9]+-)*${ORF}(?:-|$))(?:${ORF}|[A-Z0-9]+)(?:-(?:${ORF}|[A-Z0-9]+))*$`, 'i');

/** Whether a term is the symbol of an open reading frame gene (C9orf72, C9orf72-AS1, ZHX1-C8orf76), in any letter case. */
export function isOrfSymbol(term: string): boolean {
	return term.length <= 20 && ORF_SYMBOL.test(term);
}

/** A gene as HGNC writes it: capitals, but for the `orf` of an open reading frame gene. */
export function hgncCase(gene: string): string {
	const orf = /^(C(?:[1-9]|1\d|2[0-2]|X|Y))ORF([1-9]\d*[A-Z]?)$/;
	return gene
		.toUpperCase()
		.split('-')
		.map((part) => part.replace(orf, '$1orf$2'))
		.join('-');
}

// Where the top-bar search sends a typed term. The term always travels on, so no page opens unfiltered.
export function searchTarget(term: string): string | null {
	const v = term.trim();
	if (!v) return null;
	const q = encodeURIComponent(v);
	const l = v.toLowerCase();
	if (isOrfSymbol(v)) return `/genome?q=${q}`;
	if (/clopi|drug|warf|codein|fármaco|farmaco|statin|estatin|omepra|ibupro/.test(l)) return `/drug-check?drug=${q}`;
	if (/^(apoe|hfe|cyp|gene|gen$|genom|rs\d)/.test(l)) return `/genome?q=${q}`;
	// Long names match anywhere; short ones (ALT, T4, PCR…) only as a whole word, so 'salt' stays a search.
	if (/ldl|hdl|chol|colest|hba1c|gluc|ferrit|tsh|vitamin|creat|triglic|trigly|lp\(a\)|lipoprot|hemoglob|plaquet|platelet|leuco|egfr|filtrado|albúm|albumin/.test(l)) return `/biomarkers?q=${q}`;
	if (/(^|[^\p{L}\d])(lpa|pcr|crp|alt|ast|ggt|vcm|mcv|b12|t4)($|[^\p{L}\d])/u.test(l)) return `/biomarkers?q=${q}`;
	return `/documents?q=${q}`;
}
