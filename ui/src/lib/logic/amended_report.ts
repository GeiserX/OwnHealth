// #650: a changed value of a newer report (`amended_report`), which replaces the result of the earlier one.
// Pure helpers for Import & review; tests/amended_report.test.ts runs them under node.

import { rowDate } from './date_order.ts';
import { unitLabel } from './format.ts';
import { displayComparator } from './manual_entry.ts';

export interface AmendedValue {
	name: string;
	/** The new value with its unit, as the report prints them. */
	after: string;
	/** The value it replaces as it is stored now, with its own unit, or null when the server does not name it. */
	before: string | null;
	/** Whether a person gave that value: its report prints another one. */
	corrected: boolean;
	/** The day of the new value (`YYYY-MM-DD`), '' when unknown. */
	day: string;
	/** The day of the value it replaces. A person can have dated that one on another day than its report. */
	beforeDay: string;
}

/**
 * What the page shows of a changed value, or null for an item of another kind. A stored value that was corrected by hand
 * shows its number, which `number` writes for the reader with that many decimals. Any other one shows as its report
 * prints it.
 */
export function amendedValue(
	item: { kind: string; payload: Record<string, unknown> },
	number: (value: number, decimals: number) => string
): AmendedValue | null {
	if (item.kind !== 'amended_report') return null;
	const text = (v: unknown) => (typeof v === 'string' ? v.trim() : '');
	const seen = (item.payload.observation ?? {}) as Record<string, unknown>;
	const stored = (item.payload.old_value ?? {}) as Record<string, unknown>;
	const corrected = item.payload.old_corrected === true;
	let old = text(stored.printed_value) || text(item.payload.old_printed_value);
	let unit = text(item.payload.old_printed_unit);
	if (corrected && typeof stored.value_num === 'number') {
		old = displayComparator(text(stored.value_cmp)) + number(stored.value_num, decimalsOf(stored.value_num));
		unit = unitLabel(text(stored.unit_ucum)) || unit;
	} else if (corrected) {
		old = text(stored.value_text) || old;
	}
	return {
		name: text(seen.printed_name),
		after: [text(seen.printed_value), text(seen.printed_unit)].filter(Boolean).join(' '),
		before: old ? [old, unit].filter(Boolean).join(' ') : null,
		corrected,
		day: text(seen.effective_at).slice(0, 10),
		beforeDay: text(item.payload.old_effective_date)
	};
}

/** The decimals a number is written with, so that a small value is never rounded: 0.005 has three, 1e-7 seven. */
function decimalsOf(value: number): number {
	const [digits, exponent] = String(value).split('e');
	return Math.min(20, Math.max(0, (digits.split('.')[1] ?? '').length - Number(exponent ?? 0)));
}

/**
 * Whether the accept of a changed value leads to its document first. `waits` says whether its date waits for the date
 * order, and is null while the page has not read the document. A failed date check may then be about the order, so
 * the person opens the document, which asks the question or shows that there is none.
 */
export function amendedAsks(payload: Record<string, unknown>, waits: boolean | null): boolean {
	return waits ?? rowDate(payload)?.failed ?? false;
}
