// The receipt of one upload: what happened to each file, how many entries its import counted, and what to
// do next. Pure: tests/receipt.test.ts runs it under node; UploadPanel.svelte turns the keys into words.
//
// An import job's result holds three counters (server ownhealth-core ingest.rs, ImportSummary): `accepted`,
// `queued` (review items made) and `skipped`. Their sum is the total the server reports. A reader who may not open
// every file of the household gets `total` in their place, except for a PDF (import_total.rs):
// the receipt then says how many entries were read, and never what became of them.
// A result without usable counters has a total that is not known, and the receipt says so. A file is
// "imported" only when its finished job proves it: `accepted` is above zero. An item the import made for a person,
// or a row it skipped, saved nothing by itself.
import type { ImportItem, JobInfo } from '../api/types.ts';
import { exportNothing, exportSummary, isActivityExportJob } from './garmin_import.ts';
import { jobSettled } from './poll.ts';

/** What happened to one file, in the order the receipt lists them. Every file has exactly one. `running` is an
 * import the panel follows; `unseen` is any other file whose import nothing here proves. */
export const OUTCOMES = ['imported', 'review', 'repeated', 'skipped', 'failed', 'running', 'unseen'] as const;
export type Outcome = (typeof OUTCOMES)[number];

/** The entries an import counted: `total` is always the sum of the four after it. `read` is the entries of a file
 * whose result gives the total alone. `out` is the rows its result names as left out of those counters. */
export interface Entries {
	total: number;
	imported: number;
	review: number;
	skipped: number;
	read: number;
	out: number;
}

/** The next step for a file: `key` is its dictionary key, `href` its link, `again` the "send again" button. */
export interface NextStep {
	key: string;
	href?: string;
	again?: boolean;
}

export interface ReceiptInput {
	item: ImportItem;
	job?: JobInfo;
	/** The document this file made, only where the server named it to this reader. */
	doc?: string;
	/** Items of that document still open for this reader; undefined when the page has not read it yet. */
	open?: number;
	/** The open item that asks a person to type in the document's values: its link opens the form. */
	entry?: string;
	/** The document's earlier import failed (its reason is in Other items). */
	failedBefore?: boolean;
	/** The archive's own file while the source files sent with it are still being imported. */
	wait?: boolean;
	/** The panel stopped asking for its jobs, because the answers failed. */
	lost?: boolean;
}

export interface ReceiptRow {
	outcome: Outcome;
	/** The entries this file adds to the totals; null when they are not known or counted on another file. */
	entries: Entries | null;
	/** A sentence about the file, as a dictionary key. */
	note: string | null;
	next: NextStep;
	doc?: string;
}

export interface Receipt {
	rows: ReceiptRow[];
	files: Record<Outcome, number>;
	/** The entries of every file whose count is known. */
	entries: Entries;
	/** The files whose count is not known. */
	unknown: number;
	/** The files whose count leaves out scanned pages: another job reads those. */
	partial: number;
}

/** The states with something to show. `failed` can still become `done` (jobSettled), and the row then follows it. */
const ENDED = new Set(['done', 'failed', 'dead']);
export const jobEnded = (job: JobInfo | undefined): boolean => !!job && ENDED.has(job.state);

/** The jobs after one more answer of the poll, by id: a job answered again takes its own place. */
export const withJobs = (jobs: Record<number, JobInfo>, answer: JobInfo[]): Record<number, JobInfo> => ({
	...jobs,
	...Object.fromEntries(answer.map((job) => [job.id, job]))
});

/** Reasons that say the run did not read the file, so its zeros count nothing: each with its sentence. */
const NOT_READ: Record<string, string> = {
	moved: 'rc_moved',
	retracted: 'rc_moved',
	not_assigned_or_retracted: 'rc_moved',
	encrypted_original: 'rc_locked'
};

/** The whole export is held as one item, until a person confirms its birth date. */
const HELD_WHOLE = 'birth_date_one_day';

/** Reasons that make the counters something else than the file's entries: the file was read before, or the
 * whole export is held as one item. */
const NOT_A_COUNT = ['already_imported', HELD_WHOLE, ...Object.keys(NOT_READ)];

/** Items about the whole file that `queued` counts too: values to type in, and "probably the same as" another file. */
const ABOUT_THE_FILE = ['pending_document', 'near_duplicate'];

/** The genome page counts and shows genome results on its own terms: the receipt gives no number, no
 * "already imported" and no link for them. */
const GENOME = 'import.genome_facts';

/** The imports of device readings. */
const READINGS = ['import.fit', 'import.cgm_csv', 'import.gadgetbridge'];
const readsDevice = (job: JobInfo | undefined): boolean => !!job && (READINGS.includes(job.kind) || isActivityExportJob(job.kind));

const isCount = (v: unknown): v is number => typeof v === 'number' && Number.isSafeInteger(v) && v >= 0;

function reason(job: JobInfo | undefined, code: string): number {
	const n = (job?.result?.reasons as Record<string, unknown> | null | undefined)?.[code];
	return isCount(n) ? n : 0;
}

/** The entries a finished import counted, or null when its result does not tell (or is not for this reader). */
export function entriesOf(job: JobInfo | undefined): Entries | null {
	if (job?.state !== 'done' || !job.result || job.kind === GENOME) return null;
	const r = job.result;
	if (r.accepted === undefined && isCount(r.total)) {
		if (NOT_A_COUNT.some((code) => reason(job, code) > 0)) return null;
		return { total: r.total, imported: 0, review: 0, skipped: 0, read: r.total, out: leftOut(r) };
	}
	// a device export with no readings at all is answered without `queued`: those imports queue nothing
	const queued = r.queued === undefined && isActivityExportJob(job.kind) ? 0 : r.queued;
	if (!isCount(r.accepted) || !isCount(queued) || !isCount(r.skipped)) return null;
	if (NOT_A_COUNT.some((code) => reason(job, code) > 0)) return null;
	const asked = ABOUT_THE_FILE.reduce((n, code) => n + reason(job, code), 0);
	const review = queued - asked;
	if (review < 0) return null;
	const total = r.accepted + review + r.skipped;
	// a job of its own reads the scanned pages: the other pages keep their count, and a scan alone has none, as a
	// file that only waits for a person has none
	if (total === 0 && (asked > 0 || reason(job, 'ocr_queued') > 0)) return null;
	return { total, imported: r.accepted, review, skipped: r.skipped, read: 0, out: leftOut(r) };
}

/** The rows a result names as left out of its counters. */
function leftOut(r: NonNullable<JobInfo['result']>): number {
	const other = (r.cgm_csv as { other_rows?: unknown } | undefined)?.other_rows;
	return isCount(other) ? other : (exportSummary(r)?.rows_left_out ?? 0);
}

/** Genome facts are in when the job took some (server ownhealth-genome ingest.rs, `summary.accepted`). */
function factsIn(job: JobInfo): boolean {
	const n = job.result?.accepted;
	return isCount(n) && n > 0;
}

/** The runs that did not link every raw file: one is missing, or the facts were known and no file was looked at
 * (server ownhealth-genome ingest.rs). */
const FILES_NOT_LINKED = ['raw_file_missing', 'duplicate_facts_file', 'structural_facts_read_late'];

/** The files the server only stores, for a preview or beside one: no job imports them. */
const ONLY_STORED = ['clinical_archive_jsonl', 'archive_support'];

/** The document a finished import names in its result, for the imports whose upload answer names none. */
export function resultDoc(job: JobInfo | undefined): string | undefined {
	if (job?.state !== 'done' || job.kind === GENOME) return undefined;
	// a run that did not read the file: its document is withdrawn or on another profile
	if (Object.keys(NOT_READ).some((code) => reason(job, code) > 0)) return undefined;
	const id = job.result?.document_id;
	return typeof id === 'string' && id ? id : undefined;
}

function outcomeOf(row: ReceiptInput, entries: Entries | null): Outcome {
	const { item, job } = row;
	const open = row.open ?? 0;
	if (item.job_id == null) {
		if (item.duplicate && row.doc && row.failedBefore) return 'failed';
		if (open > 0) return 'review';
		return item.duplicate && !ONLY_STORED.includes(item.kind) ? 'repeated' : 'unseen';
	}
	if (!job || !jobEnded(job)) return row.lost ? 'unseen' : 'running';
	if (job.state !== 'done') return 'failed';
	if (Object.keys(NOT_READ).some((code) => reason(job, code) > 0)) return 'skipped';
	if (open > 0) return 'review';
	if (reason(job, 'already_imported') > 0) return 'repeated';
	if (exportNothing(job)) return 'skipped';
	// what the import queued, until the page has read the document and knows what is still open
	const queued = job.kind === GENOME ? 0 : job.result?.queued;
	if (row.open === undefined && ((isCount(queued) && queued > 0) || reason(job, HELD_WHOLE) > 0)) return 'review';
	if (job.kind === GENOME) return factsIn(job) ? 'imported' : 'unseen';
	if (!entries) return 'unseen';
	if (entries.imported > 0) return 'imported';
	// nothing was saved by the import itself: what a person decided, or what the scanned pages brought, is in the document
	if (entries.review > 0 || entries.read > 0 || reason(job, 'ocr_queued') > 0) return 'unseen';
	return entries.skipped > 0 && storedBefore(job) === entries.skipped ? 'repeated' : 'skipped';
}

/** The skipped entries that are stored from an earlier file. Other imports also skip what still waits for review. */
const storedBefore = (job: JobInfo): number =>
	job.kind === 'import.pdf' ? reason(job, 'duplicate') + reason(job, 'identical_in_earlier_edition')
	: readsDevice(job) ? reason(job, 'duplicate') : 0;

function noteOf(row: ReceiptInput, outcome: Outcome, entries: Entries | null): string | null {
	const { item, job } = row;
	if (outcome === 'skipped') {
		for (const [code, key] of Object.entries(NOT_READ)) if (reason(job, code) > 0) return key;
	}
	if (job?.state === 'done' && reason(job, 'ocr_queued') > 0) return 'rc_reading';
	if (entries || item.duplicate || item.attached_to || !['imported', 'review', 'unseen'].includes(outcome)) return null;
	// a result the server did not send gets no sentence of its own: the page cannot say why it is missing
	if (job && !job.result) return null;
	return 'rc_unknown';
}

function nextOf(row: ReceiptInput, outcome: Outcome, doc: string | undefined): NextStep {
	const link = doc ? `?doc=${doc}` : undefined;
	if (row.wait) return { key: 'rc_wait' };
	if (row.item.attached_to && outcome !== 'unseen') return { key: outcome === 'running' ? 'rc_wait' : 'rc_none' };
	switch (outcome) {
		case 'review':
			if (row.entry) return { key: 'rc_go', href: `?item=${row.entry}` };
			return link ? { key: 'rc_go', href: link } : { key: 'rc_none' };
		case 'failed':
			return link ? { key: 'rc_why', href: link } : { key: 'rc_again', again: true };
		case 'running':
			return { key: 'rc_wait' };
		case 'unseen':
			return link ? { key: 'rc_open', href: link } : { key: 'rc_docs', href: '/documents' };
		case 'skipped':
			if (Object.keys(NOT_READ).some((code) => reason(row.job, code) > 0)) return { key: 'rc_docs', href: '/documents' };
			// a report or a bundle is kept as a document, also when it brought no entry
			return link && !readsDevice(row.job) ? { key: 'rc_open', href: link } : { key: 'rc_pick' };
		default:
			return link ? { key: 'rc_open', href: link } : { key: 'rc_none' };
	}
}

/**
 * The receipt of the files of one upload. A document counts once, however many files name it: the file that
 * brought the most keeps the count, the others are repeated files. So a run that finds the readings another
 * run just stored adds nothing, whichever of the two ends first.
 */
export function receipt(input: ReceiptInput[]): Receipt {
	const rows: ReceiptRow[] = [];
	for (const [k, row] of input.entries()) {
		// the same bytes twice in one upload: the server starts one job, and answers the second file with the
		// document it repeats or with neither. It is a repeated file once the first one is in, and shares any
		// other outcome of it; the first one's row holds the button to send it again
		const at =
			row.item.duplicate || (row.item.job_id == null && !row.item.document_id && !row.item.attached_to)
				? input.findIndex((other, n) => n < k && other.item.sha256 === row.item.sha256)
				: -1;
		const twin: ReceiptRow | undefined = rows[at];
		const entries = entriesOf(row.job);
		const outcome = !twin ? outcomeOf(row, entries) : ['imported', 'review', 'repeated'].includes(twin.outcome) ? 'repeated' : twin.outcome;
		const doc = row.doc ?? twin?.doc;
		const next = !twin || outcome === 'repeated' ? nextOf(row, outcome, doc) : twin.next.again ? { key: 'rc_none' } : twin.next;
		rows.push({ outcome, entries, note: twin ? 'rc_counted' : noteOf(row, outcome, entries), next, doc });
	}
	const best = new Map<string, ReceiptRow>();
	const brought = (e: Entries) => e.imported + e.review + e.read;
	for (const row of rows) {
		if (!row.doc || !row.entries) continue;
		const held = best.get(row.doc);
		if (!held || brought(row.entries) > brought(held.entries!)) best.set(row.doc, row);
	}
	for (const [k, row] of rows.entries()) {
		if (!row.doc || !row.entries || best.get(row.doc) === row) continue;
		Object.assign(row, { outcome: 'repeated', entries: null, note: 'rc_counted', next: nextOf(input[k], 'repeated', row.doc) });
	}
	// a VCF and its index share the fate of the genome facts they came with, and are in only when that job linked
	// every file. Several facts files may differ, and nothing tells which one they belong to
	const fates = new Set(
		rows.flatMap((r, k): Outcome[] => {
			if (input[k].item.kind !== 'genome_facts' || r.outcome === 'repeated') return [];
			return [r.outcome === 'imported' && FILES_NOT_LINKED.some((code) => reason(input[k].job, code) > 0) ? 'unseen' : r.outcome];
		})
	);
	for (const [k, row] of rows.entries()) {
		if (!input[k].item.attached_to) continue;
		row.outcome = fates.size === 1 ? [...fates][0] : 'unseen';
		row.next = nextOf(input[k], row.outcome, undefined);
	}
	const files = Object.fromEntries(OUTCOMES.map((o) => [o, 0])) as Record<Outcome, number>;
	const entries: Entries = { total: 0, imported: 0, review: 0, skipped: 0, read: 0, out: 0 };
	let unknown = 0;
	let partial = 0;
	for (const [k, row] of rows.entries()) {
		files[row.outcome]++;
		if (row.entries) {
			for (const key of ['total', 'imported', 'review', 'skipped', 'read', 'out'] as const) entries[key] += row.entries[key];
			if (reason(input[k].job, 'ocr_queued') > 0) partial++;
		} else if (['imported', 'review', 'unseen'].includes(row.outcome) && row.note !== 'rc_counted' && !input[k].item.duplicate && !input[k].item.attached_to) unknown++;
	}
	return { rows, files, entries, unknown, partial };
}

/** The next document with rows to review: one of this upload first, then the page's others; never the open one. */
export function nextWaiting<T extends { id: string }>(uploaded: T[], others: T[], current: string | null): T | null {
	return [...uploaded, ...others].find((d) => d.id !== current) ?? null;
}

/** A file that was not sent, and why. */
export interface LeftOut {
	name: string;
	why: 'folder' | 'refused' | 'batch';
}

// OwnGenome folders hold reports too; only these travel.
const GENOME_FILE = /(\.json|\.ndjson|\.vcf\.gz|\.vcf\.bgz|\.tbi)$/i;

/** The files of a chosen folder that are sent, and the ones left out, each under its path in the folder. */
export function folderFiles<T extends { name: string; webkitRelativePath?: string }>(list: T[]): { files: T[]; left: LeftOut[] } {
	return {
		files: list.filter((f) => GENOME_FILE.test(f.name)),
		left: list.filter((f) => !GENOME_FILE.test(f.name)).map((f) => ({ name: f.webkitRelativePath || f.name, why: 'folder' }))
	};
}

/** The files of a refused upload: the server names the refused one ("name: why") and stores none of them. */
export function refusedFiles(names: string[], message: string): LeftOut[] {
	let at = -1;
	names.forEach((name, k) => {
		if (message.startsWith(`${name}: `) && (at < 0 || name.length > names[at].length)) at = k;
	});
	// one file sent alone is the refused one, named or not
	if (names.length === 1) at = 0;
	return names.map((name, k) => ({ name, why: k === at ? 'refused' : 'batch' }));
}

/** One upload of the panel: its rows, the files behind them in the same order, and the files it left out. */
export interface Upload<F = unknown> {
	id: number;
	items: ImportItem[];
	sent: F[];
	archive: boolean;
	left: LeftOut[];
	/** The page opens its document when its last import ends; after "send again" the page stays where it is, and the
	 * upload stays on screen with the answer. */
	opens: boolean;
	/** What the page knows of its imports: nothing yet, that each one ended, or that each answer is final too. */
	told: 'nothing' | 'ended' | 'settled';
}

export const pending = (u: Upload, jobs: Record<number, JobInfo>): boolean =>
	u.items.some((i) => i.job_id != null && !jobEnded(jobs[i.job_id]));

/** The jobs of the uploads to ask about again: each one whose answer is not final, once. */
export const toAsk = (uploads: Upload[], jobs: Record<number, JobInfo>): number[] => [
	...new Set(uploads.flatMap((u) => u.items.flatMap((i) => (i.job_id != null && !jobSettled(jobs[i.job_id]) ? [i.job_id] : []))))
];

/** What the page has to learn of an upload now, or null: that its last import ended, and later that a failure among
 * them is final. The review item of a failure and the entries of an import saved after all are there only then. */
export function newsOf(u: Upload, jobs: Record<number, JobInfo>): 'ended' | 'settled' | null {
	if (pending(u, jobs)) return null;
	const now = toAsk([u], jobs).length ? 'ended' : 'settled';
	return u.told === now ? null : now;
}

/** The uploads with a new one first. A file that its answer covers leaves the earlier ones, so no file is shown,
 * counted or offered to send again twice. */
export function withUpload<F>(added: Upload<F>, earlier: Upload<F>[]): Upload<F>[] {
	const taken = (i: ImportItem) => i.job_id != null || i.duplicate;
	// a VCF and its index go with their facts: while an earlier upload keeps the facts, "send again" there needs them
	const facts = added.items.some((i) => i.kind === 'genome_facts' && taken(i));
	const covered = new Set(added.items.filter((i) => taken(i) || (i.attached_to && facts)).map((i) => i.sha256));
	return [
		added,
		...earlier.map((u) => {
			const stays = (_: unknown, k: number) => !covered.has(u.items[k].sha256);
			return { ...u, opens: true, items: u.items.filter(stays), sent: u.sent.filter(stays) };
		})
	];
}

/** What the panel shows: the newest upload, and the ones before it with an import still open, a failed file or, until
 * the next upload, a file just sent again: its answer and the focus are there. */
export const onScreen = <V extends { u: Upload; got: Receipt }>(views: V[], jobs: Record<number, JobInfo>): V[] =>
	views.filter((v, k) => k === 0 || pending(v.u, jobs) || v.got.files.failed > 0 || !v.u.opens);

/** The answers of an upload, each with the job the panel already knows for the same file. While that job waits or
 * runs the server starts no second one, and its answer names no job; the first job then says what happened.
 * `known` goes from the newest to the oldest. A settled job changes nothing: the server's answer stands. Genome facts
 * keep the answer too: the first job never gets a VCF that came only now. */
export function withKnownJobs(answers: ImportItem[], known: ImportItem[], jobs: Record<number, JobInfo>): ImportItem[] {
	return answers.map((item, k) => {
		// a second copy in the same upload follows the first one's row
		if (item.job_id != null || item.attached_to || item.kind === 'genome_facts' || answers.findIndex((a) => a.sha256 === item.sha256) < k) return item;
		const first = known.find((o) => o.job_id != null && o.sha256 === item.sha256 && o.kind === item.kind)?.job_id;
		return first == null || jobSettled(jobs[first]) ? item : { ...item, duplicate: false, job_id: first };
	});
}

/** The rows that "send again" sends: the failed file, and for genome facts the files that go with it. */
export function againWith(items: ImportItem[], k: number): number[] {
	const extra = items[k].kind === 'genome_facts' ? items.flatMap((item, n) => (item.attached_to ? [n] : [])) : [];
	return [k, ...extra].sort((a, b) => a - b);
}

/** The rows after "send again": each new answer takes the place of the row it repeats, so no file is there twice. */
export function replaceRows(items: ImportItem[], at: number[], answers: ImportItem[]): ImportItem[] {
	return items.map((item, k) => answers[at.indexOf(k)] ?? item);
}
