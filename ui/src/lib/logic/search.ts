// Documents, Genome, Biomarkers and the drug check take the top-bar term in page state, never in the
// address (#490): a document term, a gene, an rsID, a lab name or a drug then reaches no link,
// bookmark or browser history, and a reload drops it. The page and the parameter that carry the term:
const TERM_IN_STATE = new Map<string, 'q' | 'drug'>([
	['/documents', 'q'],
	['/genome', 'q'],
	['/biomarkers', 'q'],
	['/drug-check', 'drug']
]);

/** How the top bar opens a target: the term moves from the address into page state. */
export function searchNav(href: string): { url: string; state: { q?: string; drug?: string } } {
	const u = new URL(href, 'http://h');
	const key = TERM_IN_STATE.get(u.pathname);
	const v = key ? u.searchParams.get(key) : null;
	if (!key || v === null) return { url: href, state: {} };
	u.searchParams.delete(key);
	return { url: u.pathname + u.search + u.hash, state: { [key]: v } };
}

// Where the top-bar search sends a typed term. The term always travels on, so no page opens unfiltered.
export function searchTarget(term: string): string | null {
	const v = term.trim();
	if (!v) return null;
	const q = encodeURIComponent(v);
	const l = v.toLowerCase();
	if (/clopi|drug|warf|codein|fármaco|farmaco|statin|estatin|omepra|ibupro/.test(l)) return `/drug-check?drug=${q}`;
	if (/^(apoe|hfe|cyp|gene|gen$|genom|rs\d)/.test(l)) return `/genome?q=${q}`;
	// Long names match anywhere; short ones (ALT, T4, PCR…) only as a whole word, so 'salt' stays a search.
	if (/ldl|hdl|chol|colest|hba1c|gluc|ferrit|tsh|vitamin|creat|triglic|trigly|lp\(a\)|lipoprot|hemoglob|plaquet|platelet|leuco|egfr|filtrado|albúm|albumin/.test(l)) return `/biomarkers?q=${q}`;
	if (/(^|[^\p{L}\d])(lpa|pcr|crp|alt|ast|ggt|vcm|mcv|b12|t4)($|[^\p{L}\d])/u.test(l)) return `/biomarkers?q=${q}`;
	return `/documents?q=${q}`;
}
