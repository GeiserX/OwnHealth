import type { CarePlan, CarePlanKind } from '../../lib/api/care-plans.ts';
import type { RecordOut } from '../../lib/api/types.ts';

export const MAX_TEXT = 500;
export const MAX_PREP = 4000;

export function splitVersions(rows: CarePlan[]) {
	return {
		planned: rows.filter((row) => row.status === 'current' && row.kind === 'appointment' && row.appointment_status === 'planned').reverse(),
		completed: rows.filter((row) => row.status === 'current' && row.kind === 'appointment' && row.appointment_status === 'completed'),
		cancelled: rows.filter((row) => row.status === 'current' && row.kind === 'appointment' && row.appointment_status === 'cancelled'),
		plans: rows.filter((row) => row.status === 'current' && row.kind === 'supplement_plan'),
		history: rows.filter((row) => row.status === 'superseded' || row.status === 'retracted')
	};
}

/** Only use records the server returned for this profile. Keep older visible versions for resolving links. */
export function linkTargets(kind: CarePlanKind, records: RecordOut[]) {
	const visible = records.filter((record) => {
		if (record.status === 'provisional') return false;
		return kind === 'appointment' ? record.kind === 'visit' : record.kind === 'medication' && record.detail.kind === 'supplement';
	});
	return {
		byId: new Map(visible.map((record) => [record.id, record])),
		current: visible.filter((record) => record.status === 'current')
	};
}

export function targetDate(target: RecordOut, locale: string): string | null {
	const date = target.kind === 'visit' ? target.detail.period_start : target.detail.started;
	if (typeof date !== 'string') return null;
	if (target.kind !== 'visit') return date.slice(0, 10);
	const instant = new Date(date);
	return Number.isNaN(instant.getTime()) ? null : new Intl.DateTimeFormat(locale, { dateStyle: 'medium' }).format(instant);
}

export function linkedId(row: CarePlan): string | null {
	return row.kind === 'appointment' ? row.visit_id : row.course_id;
}

/** datetime-local represents browser wall time. Keep the original instant when its field hasn't changed. */
export function localTime(instant: string | null): string {
	if (!instant) return '';
	const date = new Date(instant);
	return new Date(date.getTime() - date.getTimezoneOffset() * 60_000).toISOString().slice(0, 16);
}

export function appointmentTime(local: string, original: string | null): string | null {
	if (!local) return null;
	return original && local === localTime(original) ? original : new Date(local).toISOString();
}

export function linkChange<K extends 'visit_id' | 'course_id'>(key: K, selected: string, previous: CarePlan | null) {
	// A null in the response can also mean that access to the linked record was withheld.
	if (previous && selected === (linkedId(previous) ?? '')) return { keep_link: true } as const;
	return { [key]: selected || null } as { [P in K]: string | null };
}
