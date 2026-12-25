// #650: a changed value of a newer report (`amended_report`), which replaces the result of the earlier one.
// Pure helpers for Import & review; tests/amended_report.test.ts runs them under node.

import { rowDate } from './date_order.ts';

export interface AmendedValue {
	name: string;
	/** The new value with its unit, as the report prints them. */
	after: string;
	/** The value it replaces with its own unit, or null when the server does not name it. */
	before: string | null;
	/** The day of the new value (`YYYY-MM-DD`), '' when unknown. */
	day: string;
	/** The day of the value it replaces. A person can have dated that one on another day than its report. */
	beforeDay: string;
}

/** What the page shows of a changed value, or null for an item of another kind. */
export function amendedValue(item: { kind: string; payload: Record<string, unknown> }): AmendedValue | null {
	if (item.kind !== 'amended_report') return null;
	const text = (v: unknown) => (typeof v === 'string' ? v.trim() : '');
	const seen = (item.payload.observation ?? {}) as Record<string, unknown>;
	const old = text(item.payload.old_printed_value);
	return {
		name: text(seen.printed_name),
		after: [text(seen.printed_value), text(seen.printed_unit)].filter(Boolean).join(' '),
		before: old ? [old, text(item.payload.old_printed_unit)].filter(Boolean).join(' ') : null,
		day: text(seen.effective_at).slice(0, 10),
		beforeDay: text(item.payload.old_effective_date)
	};
}

/**
 * Whether the accept of a changed value leads to its document first. `waits` says whether its date waits for the date
 * order, and is null while the page has not read the document. A failed date check may then be about the order, so
 * the person opens the document, which asks the question or shows that there is none.
 */
export function amendedAsks(payload: Record<string, unknown>, waits: boolean | null): boolean {
	return waits ?? rowDate(payload)?.failed ?? false;
}
