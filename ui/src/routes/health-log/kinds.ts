import type { LogRecord } from '../../lib/api/health-log.ts';
import type { RecordOut } from '../../lib/api/types.ts';

/** How one field is entered. The server checks every value again and names the field it refuses. */
export interface FieldUi {
	name: string;
	type: 'text' | 'textarea' | 'enum' | 'datetime' | 'date' | 'number' | 'link';
	required?: boolean;
	options?: readonly string[];
	/** For a link: the records it may point to (`/records/<kind>`). */
	recordKind?: RecordOut['kind'];
	max?: number;
}

export interface KindUi {
	kind: string;
	/** REST collection under /profiles/{p}/. */
	collection: string;
	fields: FieldUi[];
	/** The field naming a record in the list. Without one, every record is named after its kind. */
	titleField?: string;
	/** Every record of this kind carries a sensitivity label: only a reader of sensitive records sees any. */
	sensitive?: true;
	/** An enum shown as a chip next to the title. */
	chipField?: string;
	/** The fields that place a record in time, first present wins. */
	whenFields: string[];
}

export const DOSE_STATES = ['taken', 'skipped', 'unknown'] as const;
export const START_PRECISIONS = ['day', 'month', 'year'] as const;
export const PREGNANCY_OUTCOMES = ['live_birth', 'miscarriage', 'termination', 'stillbirth', 'ectopic', 'other', 'unknown'] as const;
export const DATING_SOURCES = ['lmp', 'ultrasound', 'assisted_reproduction', 'clinician', 'other'] as const;

export const KINDS: KindUi[] = [
	{
		kind: 'dose_event',
		collection: 'dose-events',
		titleField: 'medicine',
		chipField: 'dose_state',
		whenFields: ['occurred_at', 'scheduled_at'],
		fields: [
			{ name: 'course_id', type: 'link', recordKind: 'medication' },
			{ name: 'medicine', type: 'text', max: 500 },
			{ name: 'dose_state', type: 'enum', required: true, options: DOSE_STATES },
			{ name: 'scheduled_at', type: 'datetime' },
			{ name: 'occurred_at', type: 'datetime' },
			{ name: 'dose', type: 'number' },
			{ name: 'unit', type: 'text', max: 50 },
			{ name: 'route', type: 'text', max: 100 },
			{ name: 'reason', type: 'text', max: 500 },
			{ name: 'note', type: 'textarea', max: 4000 }
		]
	},
	{
		kind: 'pregnancy_episode',
		collection: 'pregnancy-episodes',
		chipField: 'outcome',
		sensitive: true,
		whenFields: ['start_on', 'estimated_due_on', 'ended_on'],
		fields: [
			{ name: 'start_on', type: 'date' },
			{ name: 'start_precision', type: 'enum', options: START_PRECISIONS },
			{ name: 'estimated_due_on', type: 'date' },
			{ name: 'ended_on', type: 'date' },
			{ name: 'outcome', type: 'enum', options: PREGNANCY_OUTCOMES },
			{ name: 'dating_source', type: 'enum', options: DATING_SOURCES },
			{ name: 'note', type: 'textarea', max: 4000 }
		]
	}
];

export const kindUi = (kind: string) => KINDS.find((k) => k.kind === kind);

/** i18n keys: the label of a field, and of one of its values. */
export const fieldKey = (kind: string, field: string) => `hl_${kind}_f_${field}`;
export const optionKey = (kind: string, field: string, value: string) => `hl_${kind}_${field}_${value}`;

export function split(rows: LogRecord[]) {
	return {
		current: rows.filter((row) => row.status === 'current'),
		history: rows.filter((row) => row.status === 'superseded' || row.status === 'retracted')
	};
}

/** datetime-local holds browser wall time. Keep the original instant when its field has not changed. */
export function localTime(instant: unknown): string {
	if (typeof instant !== 'string' || !instant) return '';
	const date = new Date(instant);
	if (Number.isNaN(date.getTime())) return '';
	return new Date(date.getTime() - date.getTimezoneOffset() * 60_000).toISOString().slice(0, 16);
}

/** Preserve all significant digits of the amount received from the API. */
export function amount(value: number, locale: string): string {
	return new Intl.NumberFormat(locale, { maximumSignificantDigits: 21 }).format(value);
}

export function courseLabel(target: RecordOut, status: string, locale: string): string {
	const at = new Date(target.recorded_at).toLocaleString(locale);
	const plan = target.kind === 'medication' ? [target.detail.dose_text, target.detail.started] : [];
	return [target.title, ...plan, status, at].filter(Boolean).join(' · ');
}

export class InvalidLocalTime extends RangeError {}

export function instant(local: string, original: unknown): string | null {
	if (!local) return null;
	if (typeof original === 'string' && local === localTime(original)) return original;
	if (localTime(local) !== local) throw new InvalidLocalTime();
	return new Date(local).toISOString();
}

/** The form's text for a stored value. */
export function draftValue(field: FieldUi, value: unknown): string {
	if (value === null || value === undefined) return '';
	if (field.type === 'datetime') return localTime(value);
	return String(value);
}

/** The stored value for the form's text (`null` for an empty field). */
export function wireValue(field: FieldUi, text: string, original: unknown): unknown {
	const trimmed = text.trim();
	if (!trimmed) return null;
	if (field.type === 'datetime') return instant(trimmed, original);
	if (field.type === 'number') return Number(trimmed.replace(',', '.'));
	return trimmed;
}

/**
 * The request body. A new record sends every filled field. A correction sends only the fields that
 * changed: the server keeps the others, so a link this reader cannot see is never cleared by accident.
 * A link is left out entirely when the writer may not change links.
 */
export function body(
	spec: KindUi,
	draft: Record<string, string>,
	previous: LogRecord | null,
	canChangeLink: boolean
): Record<string, unknown> {
	const out: Record<string, unknown> = {};
	for (const field of spec.fields) {
		if (field.type === 'link' && !canChangeLink) continue;
		const value = wireValue(field, draft[field.name] ?? '', previous?.[field.name]);
		if (!previous) {
			if (value !== null) out[field.name] = value;
			continue;
		}
		const before = previous[field.name] ?? null;
		const same = field.type === 'number' && before !== null ? Number(before) === value : before === value;
		if (!same) out[field.name] = value;
	}
	return out;
}

/** The required fields the draft leaves empty. */
export function missing(spec: KindUi, draft: Record<string, string>): string[] {
	return spec.fields.filter((f) => f.required && !(draft[f.name] ?? '').trim()).map((f) => f.name);
}

/** The field a server error names (`dose: must be at least 0`), when it is one of this kind's. */
export function errorField(spec: KindUi, message: string): string | null {
	const name = /^([a-z_]+)[:[.]/.exec(message)?.[1];
	return name && spec.fields.some((f) => f.name === name) ? name : null;
}

/** A date without a time (`YYYY-MM-DD`): shown as a day, never as midnight in some time zone. */
export const isDay = (value: string) => /^\d{4}-\d{2}-\d{2}$/.test(value);

/** Whether this reader may see records of the kind at all (a sensitive kind needs `read:sensitive`). */
export function readableBy(spec: KindUi, scopes: readonly string[]): boolean {
	return scopes.includes('read:records') && (!spec.sensitive || scopes.includes('read:sensitive'));
}

/** When a record happened: its first time field present. */
export function when(spec: KindUi, row: LogRecord): string | null {
	for (const name of spec.whenFields) {
		const value = row[name];
		if (typeof value === 'string' && value) return value;
	}
	return null;
}

/** Show only projected fields on an import review card. Keep the raw resource and identifiers out. */
export function reviewFields(payload: Record<string, unknown>) {
	if (payload.projection !== 'health_log') return null;
	const spec = kindUi(String(payload.record_kind));
	const record = payload.record as Record<string, unknown> | undefined;
	if (!spec || !record) return null;
	const fields = spec.fields
		.filter((field) => field.type !== 'link' && record[field.name] != null)
		.map(({ name }) => ({ name, value: record[name] }));
	return { kind: spec.kind, fields };
}
