import { localTime, occurrences } from './calendar.ts';

export type Period = { period_start?: string; period_end?: string | null };

// The records API stores day-only manual visits at noon UTC without an end.
export function visitDate(stored: Record<string, unknown>) {
	const start = stored.period_start;
	if (typeof start !== 'string' || !Number.isFinite(Date.parse(start))) return null;
	const dateOnly = !stored.period_end && (/^\d{4}-\d\d-\d\d$/.test(start) || /T12:00:00(?:\.0+)?Z$/.test(start));
	return { dateOnly, start, day: dateOnly ? start.slice(0,10) : localTime(start).slice(0,10) };
}

export function visitPeriod(day: string | null | undefined, stored: Record<string, unknown> = {}, occurrence = ''): Period {
	if (!day) return {};
	const visit = visitDate(stored);
	if (visit?.day === day) return { period_start: visit.start };
	if (!visit || visit.dateOnly) return { period_start: day + 'T12:00:00Z' };
	const options = occurrences(day + localTime(visit.start).slice(10));
	const choice = options.length === 1 ? options[0] : options.find(iso => iso === occurrence);
	if (!choice) throw new RangeError('period_start');
	const original = Date.parse(visit.start);
	const moved = Date.parse(choice) + ((original % 60000) + 60000) % 60000;
	const out: Period = { period_start: new Date(moved).toISOString() };
	if (typeof stored.period_end === 'string') out.period_end = new Date(Date.parse(stored.period_end) + moved - original).toISOString();
	return out;
}
