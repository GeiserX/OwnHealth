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
	/** The rows an accept on the picked day takes: those held only for their dates, and clean ones. */
	rows: number;
}

const DAY = /^\d{4}-\d{2}-\d{2}$/;

/**
 * The day picker for a document, or null. It shows only while a row waits for its dates alone and the
 * dates have a problem. While the page offers the order choice (logic/date_order.ts) for an unclear
 * order, that choice comes first: it may settle every date, and the server then reads the problems again.
 */
export function datePick(
	flags: Record<string, unknown> | null | undefined,
	rows: readonly { reasons: readonly string[]; row_conf?: number | null }[],
	minRowConf: number,
	orderChoiceShown: boolean
): DatePick | null {
	const d = flags?.dates as { problems?: unknown; chosen?: unknown } | undefined;
	if (!d || typeof d !== 'object' || !Array.isArray(d.problems)) return null;
	const problems = DATE_PROBLEMS.filter((p) => (d.problems as unknown[]).includes(p));
	if (!problems.length || (orderChoiceShown && problems.includes('date_order_unclear'))) return null;
	if (!rows.some((r) => r.reasons.length && r.reasons.every((x) => x === 'date_invalid'))) return null;
	const n = rows.filter((r) => r.reasons.every((x) => x === 'date_invalid') && (r.row_conf ?? 0) >= minRowConf).length;
	return { problems, chosen: typeof d.chosen === 'string' && DAY.test(d.chosen) ? d.chosen : '', rows: n };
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
