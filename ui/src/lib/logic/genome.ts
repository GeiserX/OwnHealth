// The Genome screen's PGx gene grid: the words of one gene box, in the reader's language.

/** The parts of a pgx_grid row these helpers read. */
export interface GridRow {
	status: 'found' | 'no_finding' | 'partial' | 'not_assessed' | 'withheld';
	diplotype: string | null;
	phenotype: string | null;
	markers: { marker: string; present: boolean | null }[];
	coverage: { state: string; reason: string | null } | null;
	sv_coverage?: { state: string; reason: string | null } | null;
}

type T = (key: string) => string;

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

/** The call of one gene box, or why there is none. */
export function gridCall(r: GridRow, t: T): string {
	if (r.status === 'withheld') return t('gen_grid_withheld');
	if (r.status === 'no_finding') return t('gen_grid_no_finding');
	if (r.status === 'partial') return coverageText('partial', r.coverage?.reason, t);
	if (r.status === 'not_assessed') {
		const why = r.coverage?.reason;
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
	zygosity?: string | null;
	condition?: { name?: string | null } | null;
	value?: Record<string, unknown> | null;
	prs?: { status: string; reason_code: string | null } | null;
}

type TF = (key: string, vars: Record<string, string>) => string;

/** The result cell of one finding. A refused PRS says so before anything its fact carries. */
export function resultCell(f: ResultRow, t: T, tf: TF): string {
	const v = (k: string) => f.value?.[k] as string | number | boolean | string[] | undefined;
	if (f.category === 'prs' && f.prs?.status === 'not_interpretable') return t('gen_prs_ni');
	if (f.diplotype || f.phenotype) return [f.diplotype, phenotypeText(f.phenotype, t)].filter(Boolean).join(' · ');
	if (f.category === 'prs') return tf('i2_prs_pct', { p: String(v('percentile') ?? '—'), pop: String(v('most_similar_pop') ?? '') });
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
 * page, or nothing ("genome", or a term that cannot be a gene symbol).
 */
export function genomeQuery(q: string | null | undefined): { rsid: string } | { gene: string } | null {
	const v = (q ?? '').trim();
	if (/^rs\d+$/i.test(v)) return { rsid: v.toLowerCase() };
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
