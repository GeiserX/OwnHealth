// #438: a lab PDF whose printed dates read as two different days (`11/03/2026`: 11 March or
// 3 November). Pure helpers for Import & review; tests/date_order.test.ts runs them under node.

import { intlLocale, isLang } from '../i18n/langs.ts';
import type { DateOrder, DateOrderFlag } from '../api/types.ts';

export const DATE_ORDERS: readonly DateOrder[] = ['day_first', 'month_first'];

/** One printed date and what it reads as in each order, long, in the reader's language ('' when it does not read). */
export interface DateOrderLine {
	field: 'birth' | 'collected' | 'reported';
	printed: string;
	day_first: string;
	month_first: string;
}

export interface DateOrderChoice {
	lines: DateOrderLine[];
	/** The order the rows are read in now. */
	current: DateOrder;
	/** The order a person chose, or null while nobody has. */
	chosen: DateOrder | null;
}

/** The day of a waiting row (`YYYY-MM-DD`), whether its `dates` check failed, and how the printed date was read. */
export interface RowDate {
	day: string;
	failed: boolean;
	/** `clear`, or the order the date was read in (#655). Null when the row does not say, or says a value nobody knows. */
	readIn: 'clear' | DateOrder | null;
}

function isOrder(v: unknown): v is DateOrder {
	return v === 'day_first' || v === 'month_first';
}

/**
 * The choice Import & review offers for a document: its printed dates and both readings. Null unless
 * the document's `flags.date_order` says the page left the order unclear or a person already chose
 * one (so the choice can still be changed), and only for dates the two orders read differently.
 *
 * `waiting`: a row waits for the choice (dateWaits), or the server refused one for it. The choice is then always offered, also when a page
 * read later settled the order or left only dates that read the same in both. It then shows the collection date
 * too when that one reads the same in both, as the answer gives the row that day.
 */
export function dateOrderChoice(flags: Record<string, unknown> | null | undefined, lang: string, waiting = false): DateOrderChoice | null {
	const f = flags?.date_order as Partial<DateOrderFlag> | undefined;
	if (!f || typeof f !== 'object' || !f.printed || (!f.readings && !waiting)) return null;
	const chosen = isOrder(f.chosen) ? f.chosen : null;
	if (!f.unclear && !chosen && !waiting) return null;
	const fmt = new Intl.DateTimeFormat(isLang(lang) ? intlLocale(lang) : lang, { dateStyle: 'long', timeZone: 'UTC' });
	const long = (v: unknown): string => (typeof v === 'string' && /^\d{4}-\d{2}-\d{2}$/.test(v) ? fmt.format(new Date(`${v}T00:00:00Z`)) : '');
	const all: DateOrderLine[] = [];
	for (const field of ['birth', 'collected', 'reported'] as const) {
		const printed = f.printed[field];
		if (typeof printed !== 'string' || !printed.trim()) continue;
		all.push({ field, printed, day_first: long(f.readings?.day_first?.[field]), month_first: long(f.readings?.month_first?.[field]) });
	}
	let lines = all.filter((line) => line.day_first !== line.month_first || (waiting && line.field === 'collected'));
	if (!lines.length) {
		if (!waiting) return null;
		lines = all;
	}
	return { lines, current: chosen ?? (isOrder(f.read_as) ? f.read_as : 'day_first'), chosen };
}

/** The day that a review row shows (`YYYY-MM-DD`), as it is written, or null when it shows none. An accept sends it. */
export function shownDay(payload: Record<string, unknown>): string | null {
	const at = (payload.observation as { effective_at?: unknown } | null | undefined)?.effective_at;
	return typeof at === 'string' && /^\d{4}-\d{2}-\d{2}/.test(at) ? at.slice(0, 10) : null;
}

/** The date of a review row, or null when its import did not date it from the printed dates (it has no `dates` check). */
export function rowDate(payload: Record<string, unknown>): RowDate | null {
	const { checks, observation, date_read_in: read } = payload as { checks?: { name?: string; ok?: boolean }[]; observation?: { effective_at?: unknown }; date_read_in?: unknown };
	const dates = Array.isArray(checks) ? checks.find((c) => c.name === 'dates') : undefined;
	if (!dates) return null;
	const at = observation?.effective_at;
	return { day: typeof at === 'string' ? at.slice(0, 10) : '', failed: dates.ok === false, readIn: read === 'clear' || isOrder(read) ? read : null };
}

/** The day a document gives its rows in one order: its collection date, or its report date where that one does not read. */
function dayIn(f: Partial<DateOrderFlag>, o: DateOrder): string | null {
	return f.readings?.[o]?.collected ?? f.readings?.[o]?.reported ?? null;
}

/**
 * Whether the server would refuse to store the date of a row, because it is only one reading of the printed
 * dates (#647). The rule is the server's own, `guessed_day` in ownhealth-core/src/review.rs: change both.
 */
export function dateWaits(flags: Record<string, unknown> | null | undefined, row: RowDate | null): boolean {
	const f = flags?.date_order as Partial<DateOrderFlag> | undefined;
	if (!row || !f || typeof f !== 'object') return false;
	const settled = f.chosen ?? (f.unclear === false ? f.read_as : null);
	if (isOrder(settled)) {
		const day = dayIn(f, settled);
		if (!day || day === row.day) return false;
		if (row.failed) return true;
		if (row.readIn === 'clear') return false;
		if (f.chosen && row.readIn) return row.readIn !== settled;
		return dayIn(f, settled === 'day_first' ? 'month_first' : 'day_first') === row.day;
	}
	if (!row.failed || f.unclear !== true) return false;
	const read = DATE_ORDERS.map((o) => dayIn(f, o)).filter((day) => day != null);
	return !read.length || read.some((day) => day !== row.day);
}

/**
 * Whether the chosen order, given once more, takes a changed value off a result that was withdrawn. A row whose page
 * prints a clear date stays as it is, unless the document gives it that same day in either order: only the birth or
 * the report date reads two ways then. An order that reads no day changes no row. The rule is the server's own, `keeps_its_day` in
 * ownhealth-ingest-pdf/src/date_order.rs, which also compares the time: change both.
 */
export function sameAnswerFrees(flags: Record<string, unknown> | null | undefined, row: RowDate | null): boolean {
	const f = flags?.date_order as Partial<DateOrderFlag> | undefined;
	if (!row || !f || !isOrder(f.chosen) || !dayIn(f, f.chosen)) return false;
	if (row.failed || row.readIn !== 'clear') return true;
	const other = dayIn(f, f.chosen === 'day_first' ? 'month_first' : 'day_first');
	return dayIn(f, f.chosen) === row.day && (!other || other === row.day);
}

/** Whether a person chose the order that reads no day of the document, while the other order reads one (#648). */
export function otherOrderDates(flags: Record<string, unknown> | null | undefined): boolean {
	const f = flags?.date_order as Partial<DateOrderFlag> | undefined;
	if (!f || !isOrder(f.chosen) || dayIn(f, f.chosen)) return false;
	return !!dayIn(f, f.chosen === 'day_first' ? 'month_first' : 'day_first');
}

/** Whether the server refused an accept because the date order of the document waits for a person (#647). */
export function asksDateOrder(e: unknown): boolean {
	return e instanceof Error && (e as { code?: unknown }).code === 'date_order_unanswered';
}
