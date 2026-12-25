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

function isOrder(v: unknown): v is DateOrder {
	return v === 'day_first' || v === 'month_first';
}

/**
 * The choice Import & review offers for a document: its printed dates and both readings. Null unless
 * the document's `flags.date_order` says the page left the order unclear or a person already chose
 * one (so the choice can still be changed), and only for dates the two orders read differently.
 */
export function dateOrderChoice(flags: Record<string, unknown> | null | undefined, lang: string): DateOrderChoice | null {
	const f = flags?.date_order as Partial<DateOrderFlag> | undefined;
	if (!f || typeof f !== 'object' || !f.printed || !f.readings) return null;
	const chosen = isOrder(f.chosen) ? f.chosen : null;
	if (!f.unclear && !chosen) return null;
	const fmt = new Intl.DateTimeFormat(isLang(lang) ? intlLocale(lang) : lang, { dateStyle: 'long', timeZone: 'UTC' });
	const long = (v: unknown): string => (typeof v === 'string' && /^\d{4}-\d{2}-\d{2}$/.test(v) ? fmt.format(new Date(`${v}T00:00:00Z`)) : '');
	const lines: DateOrderLine[] = [];
	for (const field of ['birth', 'collected', 'reported'] as const) {
		const printed = f.printed[field];
		if (typeof printed !== 'string' || !printed.trim()) continue;
		const line = { field, printed, day_first: long(f.readings.day_first?.[field]), month_first: long(f.readings.month_first?.[field]) };
		if (line.day_first !== line.month_first) lines.push(line);
	}
	if (!lines.length) return null;
	return { lines, current: chosen ?? (isOrder(f.read_as) ? f.read_as : 'day_first'), chosen };
}

/** Whether the server refused an accept because nobody answered the date order of the document (#647). */
export function asksDateOrder(e: unknown): boolean {
	return e instanceof Error && (e as { code?: unknown }).code === 'date_order_unanswered';
}
