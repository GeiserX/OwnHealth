// The Cycle page's API: the history view, daily entries, stored periods and the CSV import.
// Every route needs read:records and read:sensitive on one grant (server/crates/ownhealth-api/src/routes/cycle.rs).
import { get, p, post } from './core';
import type { IsoDate, IsoDateTime, Lifecycle, Uuid } from './types';

export const CYCLE_FLOWS = ['none', 'spotting', 'light', 'medium', 'heavy'] as const;
export const INTERVAL_PRECISIONS = ['day', 'month', 'year'] as const;
export const INTERVAL_CLASSIFICATIONS = ['recorded', 'reported', 'inferred'] as const;

export type Flow = (typeof CYCLE_FLOWS)[number];
export type Precision = (typeof INTERVAL_PRECISIONS)[number];
export type DateBasis = (typeof INTERVAL_CLASSIFICATIONS)[number];

interface Version {
	id: Uuid;
	lifecycle: Lifecycle;
	status_reason: string | null;
	supersedes: Uuid | null;
	src: string;
	recorded_at: IsoDateTime;
}

export interface CycleEntry extends Version {
	date: IsoDate;
	flow: Flow | null;
	pain: number | null;
	symptoms: string[];
	note: string | null;
}

export interface CyclePeriod extends Version {
	start_on: IsoDate;
	end_on: IsoDate | null;
	start_precision: Precision;
	end_precision: Precision | null;
	classification: DateBasis;
}

export interface PeriodCycle {
	start_on: IsoDate;
	start_precision?: Precision;
	next_start_on: IsoDate;
	length_days: number;
	uncertain: boolean;
	gap: boolean;
}

export interface Coverage {
	days: number;
	logged: number;
	in_period_only: number;
	unknown: number;
}

export interface CycleHistory {
	from: IsoDate;
	to: IsoDate;
	as_of: IsoDate;
	entries: CycleEntry[];
	intervals: CyclePeriod[];
	period_cycles: PeriodCycle[];
	coverage: Coverage;
	corroboration: { entries: Record<Uuid, string[]>; intervals: Record<Uuid, string[]> };
	symptoms_catalog: string[];
}

export interface EntryInput {
	date: IsoDate;
	flow: Flow | null;
	pain: number | null;
	symptoms: string[];
	note: string | null;
}

export interface PeriodInput {
	start_on: IsoDate;
	end_on: IsoDate | null;
	start_precision: Precision;
	end_precision: Precision | null;
	classification: DateBasis;
}

export type ImportAction = 'new' | 'unchanged' | 'corroborate' | 'conflict' | 'invalid';

export interface ImportRow {
	line: number;
	record: 'day' | 'period' | 'unknown';
	item_id: string | null;
	action: ImportAction;
	values: Record<string, unknown> | null;
	existing: Record<string, unknown> | null;
	problems: { code: string; field: string | null; message: string; values?: string[]; more?: number }[];
	ignored: string[];
	/** Other lines that would write to the same stored record (the first few), and how many more. */
	same_record?: number[];
	same_record_more?: number;
}

export interface ImportPlan {
	sha256: string;
	columns: string[];
	unknown_columns: string[];
	rows: ImportRow[];
	counts: Record<'days' | 'periods' | ImportAction, number>;
	fingerprint: string;
}

export interface ImportOutcome {
	days_added: number;
	periods_added: number;
	days_replaced: number;
	periods_replaced: number;
	linked: number;
	unchanged: number;
	kept: number;
	unresolved: number;
	invalid: number;
}

const c = (profile: string) => p(profile) + '/cycle';

export const cycleHistory = (profile: string, from: IsoDate, to: IsoDate, asOf: IsoDate) =>
	get<CycleHistory>(c(profile) + '/history', { from, to, as_of: asOf });

export const saveEntry = (profile: string, body: EntryInput, previous?: Uuid, reason?: string) =>
	post<CycleEntry>(previous ? `${c(profile)}/${previous}/correct` : c(profile), previous ? { ...body, reason } : body);

export const retractEntry = (profile: string, id: Uuid, reason: string) => post(`${c(profile)}/${id}/retract`, { reason });

export const entryVersions = (profile: string, id: Uuid) => get<{ versions: CycleEntry[] }>(`${c(profile)}/${id}/versions`);

export const listPeriods = (profile: string) => get<{ items: CyclePeriod[] }>(c(profile) + '/intervals');

export const savePeriod = (profile: string, body: PeriodInput, previous?: Uuid, reason?: string) =>
	post<CyclePeriod>(
		previous ? `${c(profile)}/intervals/${previous}/correct` : c(profile) + '/intervals',
		previous ? { ...body, reason } : body
	);

export const retractPeriod = (profile: string, id: Uuid, reason: string) => post(`${c(profile)}/intervals/${id}/retract`, { reason });

export const periodVersions = (profile: string, id: Uuid) =>
	get<CyclePeriod & { versions: CyclePeriod[] }>(`${c(profile)}/intervals/${id}`).then((r) => ({ versions: r.versions }));

export const previewImport = (profile: string, csv: string, filename: string) =>
	post<ImportPlan>(c(profile) + '/import/preview', { csv, filename });

export const commitImport = (
	profile: string,
	body: { csv: string; filename: string; fingerprint: string; resolutions: Record<number, 'keep' | 'replace'>; reason: string | null }
) => post<{ document_id: Uuid | null; outcome: ImportOutcome }>(c(profile) + '/import', body);

/** A plain link: the browser downloads it with the session cookie. */
export const exportUrl = (profile: string) => '/api' + c(profile) + '/export';
