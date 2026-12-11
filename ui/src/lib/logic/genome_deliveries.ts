// The Genome screen's lab deliveries: the words of one file and of an import review, in the reader's
// language. The server never sends a file's path; these helpers only name its folder.

type T = (key: string) => string;
type TF = (key: string, vars: Record<string, string | number>) => string;

export const ROLES = [
	'raw_reads',
	'alignment',
	'alignment_index',
	'variant_calls',
	'variant_calls_index',
	'gvcf',
	'gvcf_index',
	'sites',
	'sites_index',
	'rerun_calls',
	'interpretation',
	'report',
	'other'
] as const;

export const ASSAYS = ['wgs', 'wes', 'long_read', 'vcf_only', 'chip', 'chip_imputed', 'panel', 'other'] as const;

export const PROBLEMS = ['unknown_root', 'file_missing', 'size_mismatch', 'build_mismatch', 'sample_not_in_datasets', 'already_imported'] as const;

/** Problems that stop a save: the server refuses these. */
export const BLOCKING = new Set(['unknown_root', 'already_imported']);

const own = (t: T, key: string) => (t(key) === key ? null : t(key));

/** "Alignment" for `alignment`; an unknown role shows as written. */
export const roleText = (role: string, t: T) => own(t, 'gdl_role_' + role) ?? role;

/** "Whole genome" for `wgs`; an unknown assay shows in capitals. */
export const assayText = (assay: string, t: T) => own(t, 'gdl_assay_' + assay) ?? assay.toUpperCase();

/** Where a file's bytes are, in plain words: only the folder's name, never a path. */
export function storageText(f: { storage: string; root: string | null }, t: T, tf: TF): string {
	if (f.storage === 'managed') return t('gdl_stored_managed');
	if (f.storage === 'reference') return tf('gdl_stored_reference', { root: f.root ?? '—' });
	return t('gdl_stored_unavailable');
}

/** What a failed check found, or null when the file is intact, unchecked or only listed. */
export function problemText(state: string, t: T): string | null {
	return own(t, 'gdl_vs_' + state);
}

/** 1536 -> "1.5 KB"; null for an unknown size. Decimal units, as labs state them. */
export function bytesText(n: number | null | undefined, locale: string): string | null {
	if (n == null || !Number.isFinite(n) || n < 0) return null;
	const units = ['B', 'KB', 'MB', 'GB', 'TB'];
	let v = n;
	let i = 0;
	while (v >= 1000 && i < units.length - 1) {
		v /= 1000;
		i++;
	}
	const num = new Intl.NumberFormat(locale, { maximumFractionDigits: i === 0 ? 0 : 1 }).format(v);
	return `${num} ${units[i]}`;
}

/** One review problem in plain words, naming the file by its label or key. */
export function reviewProblemText(
	p: { code: string; key?: string },
	files: { key: string; role: string; label: string | null }[],
	t: T,
	tf: TF
): string {
	const f = files.find((x) => x.key === p.key);
	const file = f ? (f.label ?? roleText(f.role, t)) : (p.key ?? '');
	return own(t, 'gdl_pr_' + p.code) ? tf('gdl_pr_' + p.code, { file }) : p.code;
}

/** The datasets ticked when a review opens: the ones the server suggests. */
export const suggestedDatasets = (datasets: { id: string; suggested: boolean }[]) => datasets.filter((d) => d.suggested).map((d) => d.id);

/** The review can be saved: no problem the server would refuse. */
export const canSave = (problems: { code: string }[]) => !problems.some((p) => BLOCKING.has(p.code));

/** A review stands for exactly the manifest text it checked: any other text needs a new review. */
export const reviewFits = (reviewedFor: string | null, manifest: string) => reviewedFor !== null && reviewedFor === manifest;
