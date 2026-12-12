import type { LogRecord } from '../../lib/api/health-log.ts';
import type { RecordOut } from '../../lib/api/types.ts';

/** How one field is entered. The server checks every value again and names the field it refuses. */
export interface FieldUi {
	name: string;
	type: 'text' | 'textarea' | 'enum' | 'datetime' | 'date' | 'number' | 'int' | 'list' | 'link';
	required?: boolean;
	options?: readonly string[];
	/** For a link: the records it may point to (`/records/<kind>`). */
	recordKind?: RecordOut['kind'] | 'cycle_entry';
	/** A time here turns the paired date into a single timestamp on the wire. */
	dateField?: string;
	min?: number;
	max?: number;
}

/** A link target: a record (labelled by `courseLabel` in the picker) or a browser-only cycle day. */
export type LinkOption = Pick<RecordOut, 'id' | 'title'> & { record?: RecordOut };

export interface KindUi {
	kind: string;
	/** REST collection under /profiles/{p}/. */
	collection: string;
	fields: FieldUi[];
	/** The field naming a record in the list. */
	titleField: string;
	/** An enum shown as a chip next to the title. */
	chipField?: string;
	/** The fields that place a record in time, first present wins. */
	whenFields: string[];
}

export const DOSE_STATES = ['taken', 'skipped', 'unknown'] as const;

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
		kind: 'symptom_episode',
		collection: 'symptom-episodes',
		titleField: 'symptom',
		whenFields: ['started_at', 'started_on'],
		fields: [
			{ name: 'symptom', type: 'text', required: true, max: 500 },
			{ name: 'site', type: 'text', max: 200 },
			{ name: 'started_on', type: 'date', required: true },
			{ name: 'started_at', type: 'datetime', dateField: 'started_on' },
			{ name: 'ended_on', type: 'date' },
			{ name: 'ended_at', type: 'datetime', dateField: 'ended_on' },
			{ name: 'intensity', type: 'int', min: 0, max: 10 },
			{ name: 'scale', type: 'text', max: 100 },
			{ name: 'triggers', type: 'list' },
			{ name: 'condition_id', type: 'link', recordKind: 'condition' },
			{ name: 'cycle_entry_id', type: 'link', recordKind: 'cycle_entry' },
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
	if (field.type === 'list' && Array.isArray(value)) return value.join('\n');
	return String(value);
}

export function draftOf(spec: KindUi, row: LogRecord | null): Record<string, string> {
	const draft = Object.fromEntries(spec.fields.map((f) => [f.name, draftValue(f, row?.[f.name])]));
	for (const field of spec.fields) {
		if (!field.dateField || !draft[field.name]) continue;
		const [date, time] = draft[field.name].split('T');
		draft[field.dateField] = date;
		draft[field.name] = time;
	}
	return draft;
}

/** The stored value for the form's text (`null` for an empty field). */
export function wireValue(field: FieldUi, text: string, original: unknown): unknown {
	const trimmed = text.trim();
	if (!trimmed) return null;
	if (field.type === 'datetime') return instant(trimmed, original);
	if (field.type === 'number') return Number(trimmed.replace(',', '.'));
	if (field.type === 'int') return Number(trimmed);
	if (field.type === 'list') return [...new Set(trimmed.split('\n').map((s) => s.trim()).filter(Boolean))];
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
	const values = { ...draft };
	for (const field of spec.fields) {
		if (field.dateField && draft[field.name]) {
			values[field.name] = draft[field.dateField] + 'T' + draft[field.name];
			values[field.dateField] = '';
		}
	}
	for (const field of spec.fields) {
		if (field.type === 'link' && !canChangeLink) continue;
		const value = wireValue(field, values[field.name] ?? '', previous?.[field.name]);
		if (!previous) {
			if (value !== null) out[field.name] = value;
			continue;
		}
		const before = previous[field.name] ?? null;
		const same = field.type === 'list'
			? JSON.stringify(before ?? []) === JSON.stringify(value ?? [])
			: field.type === 'number' && before !== null ? Number(before) === value : before === value;
		if (!same) out[field.name] = value;
	}
	return out;
}

/** The required fields the draft leaves empty. */
export function missing(spec: KindUi, draft: Record<string, string>): string[] {
	const required = new Set(spec.fields.filter((f) => f.required).map((f) => f.name));
	for (const f of spec.fields) {
		if (f.dateField && draft[f.name]) required.add(f.dateField);
	}
	return [...required].filter((key) => !(draft[key] ?? '').trim());
}

/** The field a server error names (`dose: must be at least 0`), when it is one of this kind's. */
export function errorField(spec: KindUi, message: string): string | null {
	const name = /^([a-z_]+)[:[.]/.exec(message)?.[1];
	return name && spec.fields.some((f) => f.name === name) ? name : null;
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

/** Only two instants give a measured duration. A date alone never implies midnight. */
export function elapsedMinutes(row: LogRecord): number | null {
	if (typeof row.started_at !== 'string' || typeof row.ended_at !== 'string') return null;
	return (Date.parse(row.ended_at) - Date.parse(row.started_at)) / 60_000;
}
