// #453: a lab PDF held for its dates says what is wrong with them in plain words, and lets the person
// pick the collection day. Pure helpers for Import & review; tests/date_problems.test.ts runs them under node.

/** The codes the server writes to a document's `flags.dates.problems`, in the order it checks them. */
export const DATE_PROBLEMS = [
	'date_missing',
	'date_future',
	'report_future',
	'before_birth',
	'after_report',
	'report_only',
	'mixed_date_formats',
	'date_order_unclear',
	'short_year_date'
] as const;
export type DateProblem = (typeof DATE_PROBLEMS)[number];

/** The day picker Import & review offers for a document. */
export interface DatePick {
	/** What is wrong with the dates, each a code with its own words. */
	problems: DateProblem[];
	/** The day picked before (`flags.dates.chosen`), else ''. */
	chosen: string;
	/** The loaded rows an accept on the picked day takes: those held only for their dates, and clean ones. */
	rows: number;
}

/**
 * Whether no date was read for a waiting row, so the day it holds is the one of its import (#648). The server refuses
 * its accept until a person gives the day. An earlier version did not say so in the check of a page that mixes date
 * formats, but the key of its report has `nodate` in place of the day. The rule is the server's own, `undated` in
 * ownhealth-core/src/review.rs: change both.
 */
export function undated(payload: Record<string, unknown>): boolean {
	const checks = payload.checks as { name?: string; ok?: boolean; detail?: string | null }[] | undefined;
	const dates = Array.isArray(checks) ? checks.find((c) => c.name === 'dates') : undefined;
	if (dates?.ok !== false) return false;
	const key = (payload.observation as { report_key?: unknown } | null | undefined)?.report_key;
	return !!dates.detail?.includes('no collection date') || (typeof key === 'string' && key.split(':').at(-2) === 'nodate');
}

type Held = { reasons: readonly string[]; row_conf?: number | null };
/** The rows that an accept on the picked day takes: those held only for their dates, and clean ones. The server asks the same. */
export const dayRows = <T extends Held>(rows: readonly T[], minRowConf: number): T[] =>
	rows.filter((r) => r.reasons.every((x) => x === 'date_invalid') && (r.row_conf ?? 0) >= minRowConf);

const DAY = /^\d{4}-\d{2}-\d{2}$/;

/**
 * The date problems of a document and its day picker, or null. They show while a row is held for its
 * dates and the dates have a problem, also when that row waits for something else too: the problems still
 * need their words, and dayAccept decides apart whether the accept is offered. While the page offers the
 * order choice (logic/date_order.ts) for an unclear order, that choice comes first: it may settle every
 * date, and the server then reads the problems again.
 */
export function datePick(
	flags: Record<string, unknown> | null | undefined,
	rows: readonly Held[],
	minRowConf: number,
	orderChoiceShown: boolean
): DatePick | null {
	const d = flags?.dates as { problems?: unknown; chosen?: unknown } | undefined;
	if (!d || typeof d !== 'object' || !Array.isArray(d.problems)) return null;
	const problems = DATE_PROBLEMS.filter((p) => (d.problems as unknown[]).includes(p));
	if (!problems.length || (orderChoiceShown && problems.includes('date_order_unclear'))) return null;
	if (!rows.some((r) => r.reasons.includes('date_invalid'))) return null;
	return { problems, chosen: typeof d.chosen === 'string' && DAY.test(d.chosen) ? d.chosen : '', rows: dayRows(rows, minRowConf).length };
}

/**
 * The accept on the picked day: whether the page offers it, and the count its label states. The server
 * accepts across the whole document, while the page holds only the first page of the queue. So with rows
 * not loaded (`notLoaded`, the document's open items minus the loaded ones) the count is unknown (null)
 * and the label names the whole document instead; the accept is offered, as those rows may qualify.
 */
export function dayAccept(pick: Pick<DatePick, 'rows'>, notLoaded: number): { offered: boolean; n: number | null } {
	if (notLoaded > 0) return { offered: true, n: null };
	return { offered: pick.rows > 0, n: pick.rows };
}

/** Today's date in UTC (`YYYY-MM-DD`), read when called: a page left open past UTC midnight reads the new day. */
export function utcDay(now: Date = new Date()): string {
	return now.toISOString().slice(0, 10);
}

/**
 * Whether `day` can be sent as `collected_on`: a real calendar day, not after `today` (both `YYYY-MM-DD`).
 * The server refuses a day after its own UTC date, so the page passes the UTC date as `today`.
 */
export function pickableDay(day: string, today: string): boolean {
	if (!DAY.test(day)) return false;
	const t = new Date(`${day}T00:00:00Z`);
	return !Number.isNaN(t.getTime()) && t.toISOString().slice(0, 10) === day && day <= today;
}

/** The bulk-accept body: `collected_on` only when a day was picked, so a plain bulk accept stays as it was. */
export function bulkAcceptBody(documentId: string, minRowConf: number, collectedOn?: string): Record<string, string | number> {
	const body: Record<string, string | number> = { document_id: documentId, min_row_conf: minRowConf };
	if (collectedOn) body.collected_on = collectedOn;
	return body;
}
