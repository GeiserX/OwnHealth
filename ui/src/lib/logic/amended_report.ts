// #650: a changed value of a newer report (`amended_report`), which replaces the result of the earlier one.
// Pure helpers for Import & review; tests/amended_report.test.ts runs them under node.

import { rowDate } from './date_order.ts';
import { undated } from './date_problems.ts';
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
	/**
	 * The day of the earlier result, which the accept has to name when no date was read for the new value (#648): the
	 * server takes it on no other day. '' when that result was withdrawn, so that nothing can be accepted. Null for a
	 * value with a date of its own.
	 */
	takeOn: string | null;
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
	const beforeDay = text(item.payload.old_effective_date);
	const noDate = undated(item.payload);
	return {
		name: text(seen.printed_name),
		after: [text(seen.printed_value), text(seen.printed_unit)].filter(Boolean).join(' '),
		before: old ? [old, unit].filter(Boolean).join(' ') : null,
		corrected,
		// without a date the row holds the moment of its import, which is no day of the value
		day: noDate ? '' : text(seen.effective_at).slice(0, 10),
		beforeDay,
		takeOn: noDate ? beforeDay : null
	};
}

/** A field that reads another way in the earlier result than in the new one. '' stands for no value. */
export interface EarlierField {
	/** The dict key of the field's name. */
	key: string;
	before: string;
	after: string;
	/** The dict key of what an empty side says. */
	absent: string;
}
type Fields = Record<string, unknown>;

/**
 * What the accept of a changed value replaces beside the value and the day: the fields of the earlier result, as it is
 * stored now, that differ from the new one. `number` writes a limit of a range for the reader. The server leaves out a
 * range that the reader may not see, so an empty range says only that none is shown. No field when the server names none.
 */
export function earlierFields(
	item: { kind: string; payload: Record<string, unknown> },
	number: (value: number, decimals: number) => string
): EarlierField[] {
	const old = item.payload.old_fields as Fields | null | undefined;
	if (item.kind !== 'amended_report' || !old) return [];
	const seen = (item.payload.observation ?? {}) as Fields;
	const text = (v: unknown) => (typeof v === 'string' ? v.trim() : '');
	const out: EarlierField[] = [];
	const add = (key: string, before: string, after: string, absent = 'i2_ar_none') => {
		if (before !== after) out.push({ key, before, after, absent });
	};
	const same = ['ref_low', 'ref_high'].every((k) => limit(old[k]) === limit(seen[k]));
	const range = (f: Fields) => {
		const printed = text(f.printed_ref_range);
		const limits = limitsOf(f, number);
		// the same print can stand for other limits, which a person can correct
		return printed && limits && !same ? `${printed} (${limits})` : printed || limits;
	};
	add('i2_range', range(old), range(seen), 'i2_ar_no_range');
	add('i2_ar_flag', text(old.printed_flag), text(seen.printed_flag));
	// the clock of a row without a date is the one of its import
	const [was, is] = [storedClock(old), undated(item.payload) ? { time: '', offset: '' } : printedClock(seen.effective_at, item.payload.effective_precision)];
	const zoned = was.time === is.time && was.offset !== is.offset;
	const clock = (c: Clock) => (c.time && zoned ? `${c.time} ${c.offset}` : c.time);
	add('i2_a_time', clock(was), clock(is));
	add('i2_h_name', text(old.printed_name), text(seen.printed_name));
	add('i2_loinc_code', text(old.loinc), text(seen.loinc));
	// the part after the @ names the lab, which the reader may not be allowed to see
	const group = (f: Fields) => text(f.alias_group).split('@')[0];
	add('i2_group_key', group(old), group(seen));
	add('i2_ar_specimen', text(old.specimen), text(seen.specimen));
	add('i2_rd_f_method', text(old.method), text(seen.method));
	add('i2_ar_code', text(old.value_code), text(seen.value_code));
	return out;
}

/** A limit is a decimal in a text or a number: 70 and "70.0" are the same one. */
function limit(v: unknown): number | null {
	return v === null || v === undefined || v === '' || Number.isNaN(Number(v)) ? null : Number(v);
}
function limitsOf(f: Fields, number: (value: number, decimals: number) => string): string {
	const [low, high] = [limit(f.ref_low), limit(f.ref_high)].map((n) => (n === null ? '' : number(n, decimalsOf(n))));
	return low && high ? `${low}–${high}` : low ? `≥${low}` : high ? `≤${high}` : '';
}

/** The time of day of a result, '' when it has a day alone, with its offset from UTC. */
interface Clock {
	time: string;
	offset: string;
}
/** A time as `HH:MM`, with its seconds only when it has some. Midnight counts as a time only when it is stated as one. */
function clockOf(wall: string, precision: unknown, offset: string): Clock {
	const time = wall.endsWith(':00') ? wall.slice(0, 5) : wall;
	const none = !/^\d\d:\d\d/.test(time) || precision === 'date' || (precision !== 'exact' && time === '00:00');
	return none ? { time: '', offset: '' } : { time, offset };
}
/** A row holds its time as it is written: the offset is in the text. */
function printedClock(at: unknown, precision: unknown): Clock {
	const text = typeof at === 'string' ? at : '';
	const offset = /([+-]\d\d:\d\d)$/.exec(text)?.[1] ?? '+00:00';
	return clockOf(text.slice(11, 19), precision, offset);
}
/** A stored result holds the instant in UTC, and the offset of its place in minutes. */
function storedClock(f: Fields): Clock {
	const at = typeof f.effective_at === 'string' ? Date.parse(f.effective_at) : NaN;
	if (Number.isNaN(at)) return { time: '', offset: '' };
	const minutes = typeof f.effective_offset_minutes === 'number' ? f.effective_offset_minutes : 0;
	const two = (n: number) => String(n).padStart(2, '0');
	const offset = `${minutes < 0 ? '-' : '+'}${two(Math.floor(Math.abs(minutes) / 60))}:${two(Math.abs(minutes) % 60)}`;
	return clockOf(new Date(at + minutes * 60_000).toISOString().slice(11, 19), f.effective_precision, offset);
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
