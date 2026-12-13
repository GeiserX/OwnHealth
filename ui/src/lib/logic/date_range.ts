// One rule for every record with a start and an end: the end is never before the start. The server
// keeps the same table (server/crates/ownhealth-core/src/date_range.rs) and refuses such a record with
// the code `date_range`; the forms check it first, so the person sees it beside the end date. An end on
// the start day is fine, and either date may stay empty when it is not known.

/** [record kind, start field, end field] for every kind with a range, as the server lists them. */
export const RANGES = [
	['condition', 'onset', 'abatement'],
	['medication', 'started', 'stopped'],
	['visit', 'period_start', 'period_end'],
	['appointment', 'starts_at', 'ends_at'],
	['supplement_plan', 'starts_on', 'ends_on']
] as const;

export type RangeKind = (typeof RANGES)[number][0];

/** The start and end fields of a kind, or null when it has no range. */
export function rangeFields(kind: string): { start: string; end: string } | null {
	const r = RANGES.find(([k]) => k === kind);
	return r ? { start: r[1], end: r[2] } : null;
}

type DatePair<T> = { start?: T; end?: T };

/** Apply a correction to the latest committed pair. An omitted endpoint stays as saved, an
 * explicit null clears it. Validate the resulting pair together, as FHIR review does. */
export function rangeAfterEdit<T>(saved: DatePair<T>, edits: DatePair<T>) {
	return {
		start: edits.start === undefined ? saved.start : edits.start,
		end: edits.end === undefined ? saved.end : edits.end
	};
}

/** A day ('2020-02-01'), a local time ('2020-02-01T10:00') or a time with an offset, as a number to
 * compare; null when empty or unreadable. A day compares as its own start, so the same day is fine. */
function instant(v: unknown): number | null {
	if (typeof v !== 'string' || !v.trim()) return null;
	const s = v.trim();
	const ms = /^\d{4}-\d{2}-\d{2}$/.test(s) ? Date.parse(s + 'T00:00:00Z') : Date.parse(s);
	return Number.isNaN(ms) ? null : ms;
}

/** Whether `end` is before `start` (both known). */
export function endBeforeStart(start: unknown, end: unknown): boolean {
	const a = instant(start);
	const b = instant(end);
	if (a == null || b == null) return false;
	// two days compare as days; a day against a time, by the day of the time
	if (typeof start === 'string' && typeof end === 'string' && (start.length === 10) !== (end.length === 10)) {
		return end.slice(0, 10) < start.slice(0, 10);
	}
	return b < a;
}

/** The end field of a record body whose end is before its start, or null when the range is fine. */
export function rangeError(kind: string, body: Record<string, unknown>): string | null {
	const f = rangeFields(kind);
	if (!f) return null;
	return endBeforeStart(body[f.start], body[f.end]) ? f.end : null;
}

/** The `min` of an end date input: the start day, so the browser's picker starts there. */
export function endMin(start: unknown): string | undefined {
	return typeof start === 'string' && /^\d{4}-\d{2}-\d{2}/.test(start) ? start.slice(0, 10) : undefined;
}
