// The Genome screen's PGx gene grid: the words of one gene box, in the reader's language.
import { hgncCase, isOrfSymbol } from './search.ts';

/** The parts of a pgx_grid row these helpers read. */
export interface GridRow {
	status: 'found' | 'not_assessed' | 'withheld';
	diplotype: string | null;
	phenotype: string | null;
	markers: { marker: string; present: boolean | null }[];
	/** Why a row the file holds for the gene is no call: its site was not read. */
	call_state?: string | null;
	coverage: { state: string; reason: string | null } | null;
	sv_coverage?: { state: string; reason: string | null } | null;
}

type T = (key: string) => string;

/** A finding whose site was not read is unknown, whatever result it carries (`is_unread` on the server). */
export function isUnread(callState: string | null | undefined): boolean {
	return callState === 'no_call' || callState === 'not_on_array' || callState === 'not_covered';
}

/**
 * A genome fact's phenotype term in the reader's language ("Rapid Metabolizer" -> "Metabolizador rápido"),
 * from the `pgx_ph_<term>` strings (the words of data/genome/phenotypes.yaml). An allele result keeps its
 * allele ("HLA-B*58:01 negative" -> "HLA-B*58:01 negativo"); a term with no words shows as written. The
 * fact, the API and the exports keep the CPIC term: this is for the screen only.
 */
export function phenotypeText(term: string | null | undefined, t: T): string | null {
	if (term == null) return null;
	const words = term.trim().split(/\s+/);
	const own = (k: string) => {
		const key = 'pgx_ph_' + k;
		const s = t(key);
		return s === key ? null : s;
	};
	const whole = own(words.join('_').toLowerCase().replace(/-/g, '_'));
	if (whole) return whole;
	const last = words.length > 1 ? words[words.length - 1].toLowerCase() : '';
	const end = last === 'positive' || last === 'negative' ? own(last) : null;
	return end ? `${words.slice(0, -1).join(' ')} ${end}` : term;
}

/** The coverage reasons OwnGenome writes (genomics.md, genome-facts coverage[].reason). */
export const COVERAGE_REASONS = [
	'not_on_array',
	'low_depth',
	'paralog',
	'sv_not_callable',
	'no_bam',
	'required_positions_missing',
	'not_run',
	'assay_cannot_detect',
	'other'
] as const;

/** A coverage reason in the reader's words; null for a code we have no words for (never the raw code). */
export function reasonText(code: string | null | undefined, t: T): string | null {
	if (!code) return null;
	const k = 'gen_grid_reason_' + code;
	const s = t(k);
	return s === k ? null : s;
}

/** A coverage state and its reason: "partial coverage · a similar gene nearby (paralog)". */
function coverageText(state: string, reason: string | null | undefined, t: T): string {
	const word = state === 'partial' ? t('gen_grid_partial') : t('gen_grid_not_assessed');
	return [word, reasonText(reason, t)].filter(Boolean).join(' · ');
}

/** An HLA marker's presence: a value the file does not state as true or false is unknown, never absent. */
function markerWord(p: unknown, t: T): string {
	return p === true ? t('i2_present') : p === false ? t('i2_absent') : t('gen_grid_marker_unknown');
}

/** The call of one gene box, or why there is none. For a minor the box never says that the file holds no
 *  call: the minor rule may keep one back, and the words are the same for every child. */
export function gridCall(r: GridRow, t: T, minor = false): string {
	if (r.status === 'withheld') return t('gen_grid_withheld');
	if (r.status === 'not_assessed') {
		// the gene was read, in whole or in part, and the file holds no call: the coverage says how far
		const why = r.coverage?.reason;
		if (r.coverage?.state === 'assessed') return isUnread(r.call_state) ? coverageText('not_assessed', r.call_state, t) : t(minor ? 'gen_grid_not_shown' : 'gen_grid_no_finding');
		if (r.coverage?.state === 'partial') return coverageText('partial', why, t);
		return why === 'not_in_coverage_map' ? t('gen_grid_not_in_map') : coverageText('not_assessed', why, t);
	}
	if (r.markers.length && !r.phenotype) {
		return r.markers.map((m) => `${m.marker.replace(/^HLA-/, '')} ${markerWord(m.present, t)}`).join(' · ');
	}
	return [r.diplotype, phenotypeText(r.phenotype, t)].filter(Boolean).join(' · ') || '—';
}

/** The gene's structural variants when they were not fully assessed (CYP2D6 from a chip or without a BAM). */
export function svNote(r: GridRow, t: T): string | null {
	const sv = r.sv_coverage;
	if (!sv || sv.state === 'assessed') return null;
	return `${t('gen_grid_sv')}: ${coverageText(sv.state, sv.reason, t)}`;
}

/** The parts of a finding the result cell reads. */
export interface ResultRow {
	category: string;
	diplotype?: string | null;
	phenotype?: string | null;
	call_state?: string | null;
	zygosity?: string | null;
	condition?: { name?: string | null } | null;
	value?: Record<string, unknown> | null;
	prs?: { status: string; reason_code: string | null } | null;
}

type TF = (key: string, vars: Record<string, string>) => string;

/** A file's size for the file list: a BAM or CRAM runs to tens of gigabytes. */
export function dataSize(n: number | null | undefined): string {
	if (n == null || n < 0) return '';
	if (n >= 1073741824) return `${(n / 1073741824).toFixed(1)} GB`;
	if (n >= 1048576) return `${(n / 1048576).toFixed(1)} MB`;
	return `${Math.max(1, Math.round(n / 1024))} KB`;
}

/** The datasets that name at least one file or input; an import from before the list was kept names none. */
export function datasetsWithFiles<T extends { files: unknown[]; inputs: unknown[] }>(datasets: T[] | undefined): T[] {
	return (datasets ?? []).filter((d) => d.files.length > 0 || d.inputs.length > 0);
}

/** The result cell of one finding. A refused PRS, and a finding whose site was not read, say so before anything the fact carries.
 *  `num` writes the rank of a score, which can have a decimal, the way the language does. */
export function resultCell(f: ResultRow, t: T, tf: TF, num: (n: number) => string = String): string {
	const v = (k: string) => f.value?.[k] as string | number | boolean | string[] | undefined;
	if (f.category === 'prs' && f.prs?.status === 'not_interpretable') return t('gen_prs_ni');
	if (isUnread(f.call_state)) return [f.category === 'hla' ? v('marker') : null, t('gen_grid_not_assessed')].filter(Boolean).join(' · ');
	if (f.diplotype || f.phenotype) return [f.diplotype, phenotypeText(f.phenotype, t)].filter(Boolean).join(' · ');
	const rank = v('percentile');
	if (f.category === 'prs') return tf('i2_prs_pct', { p: typeof rank === 'number' ? num(rank) : String(rank ?? '—'), pop: String(v('most_similar_pop') ?? '') });
	if (f.category === 'hla') return `${(v('alleles') as string[] | undefined)?.join(' · ') ?? ''} · ${v('marker')} ${markerWord(v('present'), t)}`;
	if (f.category === 'trait') return `${v('trait') ?? ''} ${v('call') ?? ''}`.trim();
	return [f.zygosity ? t('i2_zyg_' + f.zygosity) : null, f.condition?.name].filter(Boolean).join(' · ');
}

/** The parts of the overview the empty state reads. */
export interface OverviewLike {
	findings: unknown[];
	locked: unknown[];
	withheld: { minor_rule?: number | null };
	pgx_grid?: { status: string }[] | null;
}

/** No genome data to show: no dataset, or a dataset with nothing in the table, nothing locked, nothing
 *  withheld for a minor and no call in the gene grid (which also reads calls below the table level). */
export function genomeEmpty(g: OverviewLike, hasDataset: boolean): boolean {
	if (!hasDataset) return true;
	return !g.findings.length && !g.locked.length && !g.withheld.minor_rule && !(g.pgx_grid ?? []).some((r) => r.status === 'found');
}

/** Limitation codes the Genome screen words itself; any other line shows the server's text. */
const LIMIT_KEYS: Record<string, string> = {
	no_genome: 'i2_lim_no_genome',
	no_vcf: 'i2_lim_no_vcf',
	variant_only_vcf: 'i2_lim_variant_only',
	chip_unconfirmed: 'gen_lim_chip',
	no_cram: 'i2_lim_no_cram'
};

/** The limitation lines under the coverage note, in the reader's language. Two datasets can give the same line; it shows once. */
export function limitLines(
	texts: string[],
	codes: ({ code: string; assay?: string | null } | null | undefined)[] | null | undefined,
	tf: TF
): string[] {
	const lines = texts.map((text, i) => {
		const c = codes?.[i];
		const key = c && LIMIT_KEYS[c.code];
		return key ? tf(key, { kind: (c.assay ?? '').toUpperCase() }) : text;
	});
	return [...new Set(lines)];
}

/** The parts of a finding the HLA grouping reads. */
export interface HlaLike {
	id: string;
	category: string;
	gene: string | null;
	sensitive?: boolean;
	confidence?: string | null;
	call_state?: string | null;
	confirm_clinically?: boolean;
	evidence?: string | null;
	drugs?: string[] | null;
	stale?: unknown;
	value?: Record<string, unknown> | null;
	src?: string;
	summary?: { text: string } | null;
	confidence_basis?: string | null;
	condition?: { name?: string | null } | null;
	limitations?: { text: string }[] | null;
}

/**
 * One tested allele of a grouped HLA row: its own finding id, so it can still be linked and withdrawn, its own
 * source (each fact id may come from a different genome file), the typing its finding reported, and what the
 * same finding says about it.
 */
export interface HlaMarker {
	id: string;
	marker: string;
	present: boolean | null;
	/** Its site was not read. A read result can be unknown too: then `present` is null and this is false. */
	unread?: boolean;
	src?: string;
	alleles: string[];
	/** None for a marker that was not read: the summary could pass for a result. */
	summary?: { text: string } | null;
	confidence_basis?: string | null;
	condition?: string;
	limits?: string[];
}

const CONFIDENCE_RANK: Record<string, number> = { unconfirmed: 0, low: 1, medium: 2, high: 3 };

/**
 * OwnGenome writes one HLA finding per tested allele (HLA-B*58:01, *57:01, *15:02), each with the same typing.
 * The table shows one row per HLA gene: the typing once, then every tested allele. The row keeps the lowest
 * confidence of its markers, reads `alt` when any marker is present, keeps `confirm_clinically` when any
 * finding requires it, unions `drugs`, and collects every distinct `evidence` level. Each marker keeps its own
 * source and typing; the row's own `value` is its first finding's. A marker whose site was not read is neither
 * present nor absent and brings no typing, drug, summary or call state while another marker was read. Every other finding passes unchanged, in its place.
 */
export function groupHla<F extends HlaLike>(findings: F[]): (F & { hla_markers?: HlaMarker[]; hla_evidences?: string[] })[] {
	const out: (F & { hla_markers?: HlaMarker[]; hla_evidences?: string[] })[] = [];
	const rows = new Map<string, F & { hla_markers: HlaMarker[]; hla_evidences: string[] }>();
	for (const f of findings) {
		if (f.category !== 'hla' || !f.gene) {
			out.push(f);
			continue;
		}
		const v = f.value ?? {};
		const unread = isUnread(f.call_state);
		const marker: HlaMarker = {
			id: f.id,
			marker: String(v.marker ?? f.gene),
			present: typeof v.present === 'boolean' && !unread ? v.present : null,
			unread,
			src: f.src,
			alleles: Array.isArray(v.alleles) && !unread ? v.alleles.map(String) : [],
			summary: unread ? null : f.summary,
			confidence_basis: f.confidence_basis,
			condition: f.condition?.name?.trim() ?? '',
			limits: (f.limitations ?? []).map((l) => l.text.trim()).filter(Boolean)
		};
		const key = `${f.gene}|${f.sensitive ? 1 : 0}`;
		const row = rows.get(key);
		if (!row) {
			const first = {
				...f,
				...(f.drugs ? { drugs: unread ? [] : [...f.drugs] } : {}),
				...(unread ? { value: { ...v, alleles: [] }, summary: null } : {}),
				hla_markers: [marker],
				hla_evidences: f.evidence ? [f.evidence] : []
			};
			// The first marker raises the row's call state as every later one does, so the order never matters.
			if (marker.present === true) (first as HlaLike).call_state = 'alt';
			rows.set(key, first);
			out.push(first);
			continue;
		}
		row.hla_markers.push(marker);
		if (f.evidence && !row.hla_evidences.includes(f.evidence)) row.hla_evidences.push(f.evidence);
		// The row is our own copy: aggregate conservatively without mutating the input finding.
		const r: HlaLike = row;
		if ((CONFIDENCE_RANK[f.confidence ?? ''] ?? 9) < (CONFIDENCE_RANK[r.confidence ?? ''] ?? 9)) r.confidence = f.confidence;
		if (marker.present === true) r.call_state = 'alt';
		else if (isUnread(r.call_state) && !unread) r.call_state = f.call_state;
		if (f.confirm_clinically) r.confirm_clinically = true;
		if (f.stale && !r.stale) r.stale = f.stale;
		if (f.drugs?.length && !unread) {
			const drugs = [...(r.drugs ?? [])];
			for (const d of f.drugs) if (!drugs.includes(d)) drugs.push(d);
			r.drugs = drugs;
		}
	}
	return out;
}

/**
 * The typing of a grouped HLA row: each distinct complete typing its markers reported, in order, kept whole
 * (a homozygous `B*07:02 · B*07:02` stays two alleles). Two files that disagree show both, split by ` / `,
 * never a mix neither reported. `fallback` is the row's own typing when no marker carries one.
 */
export function hlaTyping(fallback: string[] | undefined, markers: HlaMarker[]): string {
	const seen = new Map<string, string[]>();
	for (const m of markers) if (m.alleles.length && !seen.has(JSON.stringify(m.alleles))) seen.set(JSON.stringify(m.alleles), m.alleles);
	const typings = seen.size ? [...seen.values()] : fallback?.length ? [fallback] : [];
	return typings.map((a) => a.join(' · ')).join(' / ');
}

/** What the genome file says about a finding (`summary`) and why it gives that confidence (`basis`). */
export interface FindingText {
	/** The tested alleles the text is about, in a grouped HLA row; empty for any other finding. */
	label: string;
	summary: string;
	basis: string;
}

/**
 * The file's own words on a table row, as plain text to show beside our label: a category alone does not say that
 * a call is uncertain. A grouped HLA row keeps the words of every tested allele; alleles with the same words share
 * one entry. A finding whose file has no words gives none.
 */
export function findingTexts(f: Pick<HlaLike, 'summary' | 'confidence_basis'> & { hla_markers?: HlaMarker[] }): FindingText[] {
	const words = (x: Pick<HlaLike, 'summary' | 'confidence_basis'>) => ({ summary: (x.summary?.text ?? '').trim(), basis: (x.confidence_basis ?? '').trim() });
	const markers = f.hla_markers ?? [];
	if (markers.length < 2) return [{ label: '', ...words(f) }].filter((w) => w.summary || w.basis);
	const out: (Omit<FindingText, 'label'> & { labels: string[] })[] = [];
	for (const m of markers) {
		const w = words(m);
		if (!w.summary && !w.basis) continue;
		const label = m.marker.replace(/^HLA-/, '');
		const same = out.find((o) => o.summary === w.summary && o.basis === w.basis);
		if (!same) out.push({ labels: [label], ...w });
		else if (!same.labels.includes(label)) same.labels.push(label);
	}
	return out.map(({ labels, summary, basis }) => ({ label: labels.join(', '), summary, basis }));
}

/** One tested allele of a grouped HLA row and whether it is there. */
export function hlaMarkerText(m: HlaMarker, t: T): string {
	return `${m.marker.replace(/^HLA-/, '')} ${markerWord(m.present, t)}`;
}

/** The result cell of a grouped HLA row: the typing once, then each tested allele and whether it is there. */
export function hlaResult(alleles: string[] | undefined, markers: HlaMarker[], t: T): string {
	return [hlaTyping(alleles, markers), ...markers.map((m) => hlaMarkerText(m, t))].filter(Boolean).join(' · ');
}

/** What a row adds about one marker, under the marker and its result. The summary itself stands in the row (`findingTexts`). */
export interface HlaFileNote {
	id: string;
	result: string;
	/** Why the row shows no summary for it: its site was not read, or the file has none. */
	missing: 'unread' | 'none' | null;
	limits: string[];
}

export function hlaFileNotes(markers: HlaMarker[], t: T): HlaFileNote[] {
	return markers
		.map((m): HlaFileNote => ({
			id: m.id,
			result: hlaMarkerText(m, t),
			missing: m.unread ? 'unread' : m.summary?.text.trim() ? null : 'none',
			limits: m.limits ?? []
		}))
		.filter((n) => n.missing || n.limits.length);
}

/** Each condition the file names for the markers of a row, always with their results: a name alone reads as a diagnosis. */
export function hlaConditions(markers: HlaMarker[], t: T): string[] {
	const by = new Map<string, string[]>();
	for (const m of markers) if (m.condition) by.set(m.condition, [...(by.get(m.condition) ?? []), hlaMarkerText(m, t)]);
	return [...by].map(([name, results]) => `${name}: ${results.join(' · ')}`);
}

/** HLA genes OwnGenome types whose results its facts file does not carry yet (HLA-C, class II, coeliac DQ). */
export const HLA_NOT_IN_FILE = ['HLA-C', 'HLA-DRB1', 'HLA-DQA1', 'HLA-DQB1'] as const;

/** True when the file has HLA results but none for HLA-C or the class II genes: the page then says where they are. */
export function hlaMoreInOwnGenome(findings: HlaLike[]): boolean {
	const genes = new Set(findings.filter((f) => f.category === 'hla').map((f) => f.gene));
	return genes.size > 0 && !HLA_NOT_IN_FILE.some((g) => genes.has(g));
}

/**
 * The release part of the Genome subtitle, in the genome file's order. ClinVar is the release in use: the newest
 * the weekly check compared, else the genome file's own. A genome file that names no ClinVar release still shows
 * the compared one.
 */
export function releaseParts(dbVersions: Record<string, string>, clinvarNow: string | null): string[] {
	const parts = Object.entries(dbVersions)
		.filter(([k]) => k === 'clinvar' || k === 'cpic')
		.map(([k, v]) => (k === 'clinvar' ? `ClinVar ${clinvarNow ?? v}` : `CPIC ${v}`));
	return clinvarNow && !('clinvar' in dbVersions) ? [...parts, `ClinVar ${clinvarNow}`] : parts;
}

/**
 * The line of a genome whose ClinVar changes are compared anew for a minor's guardians after an upgrade: before the
 * first release that is compared, and with its day from then on.
 */
export function comparisonStart(d: { starts_next?: boolean; starts_release?: string | null }): 'starts_next' | 'starts' | null {
	if (d.starts_next) return 'starts_next';
	return d.starts_release ? 'starts' : null;
}

/** The withdrawal draft once a submission ends: the submitted draft closes, a draft opened meanwhile
 * (another finding, another profile) stays open. Drafts are compared by identity. */
export function draftAfterSubmit<D>(current: D | null, submitted: D): D | null {
	return current === submitted ? null : current;
}

/**
 * Raw genome data OwnHealth does not read: sequencing reads and alignments (FASTQ, BAM, CRAM, SAM, ORA) and a
 * plain-text VCF. The upload panel refuses them by name before sending, so a file of many gigabytes is never
 * uploaded only to be refused; OwnGenome turns them into the genome-facts.json OwnHealth imports. A bgzipped
 * VCF (`.vcf.gz`) and its `.tbi` travel as before, beside their facts file.
 */
export const RAW_GENOME_FILE = /\.(bam|bai|cram|crai|sam|ora|fastq|fq|fastq\.gz|fq\.gz|fastq\.bz2|fq\.bz2|vcf)$/i;

/** The first file of `names` that is raw genome data, if any. */
export function rawGenomeFile(names: string[]): string | null {
	return names.find((n) => RAW_GENOME_FILE.test(n)) ?? null;
}

/** Words that only say "the genome page" (the top-bar search sends them here) and name no gene. */
const GENOME_WORDS = /^(gene|genes|gen|genome|genomes|genoma|genomas|genomic|genomics|genómica|genomica|genetic|genetics|genética|genetica)$/i;

/**
 * What a ?q= from the top-bar search asks of the genome page: an rsID to look up, a gene to find on the
 * page, or nothing ("genome", or a term that cannot be a gene symbol). A gene comes back as HGNC writes it:
 * capitals, but for the `orf` of an open reading frame gene (C9orf72).
 */
export function genomeQuery(q: string | null | undefined): { rsid: string } | { gene: string } | null {
	const v = (q ?? '').trim();
	if (/^rs\d+$/i.test(v)) return { rsid: v.toLowerCase() };
	if (isOrfSymbol(v)) return { gene: hgncCase(v) };
	if (!v || GENOME_WORDS.test(v) || !/^[A-Za-z][A-Za-z0-9-]{1,14}$/.test(v)) return null;
	return { gene: v.toUpperCase() };
}

/**
 * The identity of one variant lookup (the Loader key): another profile or another rsID clears the last
 * answer at once, so one person's genotype never stays on screen under another's while the new call runs.
 */
export function lookupKey(slug: string, rsid: string): string {
	return `${slug}:${rsid.trim().toLowerCase()}`;
}
