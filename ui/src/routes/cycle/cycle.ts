// The Cycle page's logic, kept pure for tests/cycle.test.ts.
import type { CycleEntry, CyclePeriod, ImportPlan, PeriodCycle, Precision } from '../../lib/api/cycle.ts';

/** `YYYY-MM-DD` of a calendar date in UTC (the dates here carry no time). */
export function iso(date: Date): string {
	return date.toISOString().slice(0, 10);
}

export function parseIso(value: string): Date {
	return new Date(value + 'T00:00:00Z');
}

export function addDays(value: string, days: number): string {
	const d = parseIso(value);
	d.setUTCDate(d.getUTCDate() + days);
	return iso(d);
}

/** The month that holds `value`, as `YYYY-MM`, and its first and last day. */
export function monthOf(value: string): { month: string; first: string; last: string } {
	const month = value.slice(0, 7);
	const first = month + '-01';
	const next = parseIso(first);
	next.setUTCMonth(next.getUTCMonth() + 1);
	return { month, first, last: addDays(iso(next), -1) };
}

export function shiftMonth(month: string, by: number): string {
	const d = parseIso(month + '-01');
	d.setUTCMonth(d.getUTCMonth() + by);
	return iso(d).slice(0, 7);
}

/** The weeks of a month, Monday first; days outside the month are null. */
export function monthGrid(month: string): (string | null)[][] {
	const { first, last } = monthOf(month);
	const lead = (parseIso(first).getUTCDay() + 6) % 7;
	const days: (string | null)[] = Array.from({ length: lead }, () => null);
	for (let d = first; d <= last; d = addDays(d, 1)) days.push(d);
	while (days.length % 7) days.push(null);
	const weeks: (string | null)[][] = [];
	for (let i = 0; i < days.length; i += 7) weeks.push(days.slice(i, i + 7));
	return weeks;
}

/** A period's days known for certain: both ends known to the day. */
export function exactDays(period: CyclePeriod): [string, string] | null {
	if (period.start_precision !== 'day' || period.end_precision !== 'day' || !period.end_on) return null;
	return [period.start_on, period.end_on];
}

export type DayState = 'logged' | 'period' | 'unknown' | 'future';

/**
 * How one day is known. A day with an entry is logged. A day with no entry inside a period known to
 * the day is "in a period, not logged": the period never stands in for a daily value. Every other
 * past day is unknown: nothing recorded says nothing about bleeding.
 */
export function dayState(day: string, today: string, entries: Map<string, CycleEntry>, periods: CyclePeriod[]): DayState {
	if (entries.has(day)) return 'logged';
	if (day > today) return 'future';
	for (const p of periods) {
		const span = exactDays(p);
		if (span && day >= span[0] && day <= span[1]) return 'period';
	}
	return 'unknown';
}

export function entriesByDay(entries: CycleEntry[]): Map<string, CycleEntry> {
	return new Map(entries.filter((e) => e.lifecycle === 'current').map((e) => [e.date, e]));
}

/** One end of a period, as precise as it is known. */
export function bound(date: string, precision: Precision, locale: string): string {
	const d = parseIso(date);
	if (precision === 'year') return String(d.getUTCFullYear());
	const options: Intl.DateTimeFormatOptions =
		precision === 'month' ? { year: 'numeric', month: 'long', timeZone: 'UTC' } : { dateStyle: 'medium', timeZone: 'UTC' };
	return new Intl.DateTimeFormat(locale, options).format(d);
}

/** The bounds a precision stores: the first day of a month or year for a start, the last day for an end. */
export function storedBound(value: string, precision: Precision, end: boolean): string {
	if (precision === 'day') return value;
	const year = Number(value.slice(0, 4));
	if (precision === 'year') return end ? `${year}-12-31` : `${year}-01-01`;
	const { first, last } = monthOf(value.slice(0, 7) + '-01');
	return end ? last : first;
}

/** What the entry form sends: empty fields as null, symptoms in catalogue order. */
export function entryBody(
	date: string,
	form: { flow: string; pain: string; symptoms: Set<string>; note: string },
	catalogue: readonly string[]
) {
	const pain = form.pain.trim() === '' ? null : Number(form.pain);
	return {
		date,
		flow: (form.flow || null) as CycleEntry['flow'],
		pain: pain === null || Number.isNaN(pain) ? null : pain,
		symptoms: catalogue.filter((s) => form.symptoms.has(s)),
		note: form.note.trim() ? form.note.trim() : null
	};
}

export function entryIsEmpty(body: ReturnType<typeof entryBody>): boolean {
	return body.flow === null && body.pain === null && body.symptoms.length === 0 && body.note === null;
}

export function painIsValid(value: string): boolean {
	if (value.trim() === '') return true;
	const n = Number(value);
	return Number.isInteger(n) && n >= 0 && n <= 10;
}

/** The rows a person must decide on, and whether every choice is made. */
export function conflictLines(plan: ImportPlan): number[] {
	return plan.rows.filter((r) => r.action === 'conflict').map((r) => r.line);
}

/** How many rows would write with these choices; 0 means the import changes nothing. */
export function writes(plan: ImportPlan, choices: Record<number, 'keep' | 'replace'>): number {
	return plan.rows.filter(
		(r) => r.action === 'new' || r.action === 'corroborate' || (r.action === 'conflict' && choices[r.line] === 'replace')
	).length;
}

/** The values of a preview row as short text: daily fields for a day row, the bounds for a period row. */
export function rowSummary(values: Record<string, unknown> | null): string {
	if (!values) return '';
	const parts: string[] = [];
	for (const key of ['date', 'flow', 'pain', 'start_on', 'end_on', 'classification']) {
		const v = values[key];
		if (v !== null && v !== undefined && v !== '') parts.push(String(v));
	}
	const symptoms = values.symptoms;
	if (Array.isArray(symptoms) && symptoms.length) parts.push(symptoms.join(', '));
	return parts.join(' · ');
}

/** Days between consecutive period starts, newest first; over 90 days is a gap, not a cycle. */
export function periodCycles(periods: CyclePeriod[]): PeriodCycle[] {
	const current = periods.filter((p) => p.lifecycle === 'current').sort((a, b) => a.start_on.localeCompare(b.start_on));
	const out: PeriodCycle[] = [];
	for (let i = 1; i < current.length; i++) {
		const [a, b] = [current[i - 1], current[i]];
		const length_days = Math.round((parseIso(b.start_on).getTime() - parseIso(a.start_on).getTime()) / 86_400_000);
		out.push({
			start_on: a.start_on,
			next_start_on: b.start_on,
			length_days,
			uncertain: a.start_precision !== 'day' || b.start_precision !== 'day',
			gap: length_days > 90
		});
	}
	return out.reverse();
}
