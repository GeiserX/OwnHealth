import { get, p, post } from './core';
import type { IsoDateTime, Lifecycle, Uuid } from './types';

/** One version of a health log record: the kind's own fields plus the shared version metadata. */
export interface LogRecord {
	id: Uuid;
	kind: string;
	effective_at: IsoDateTime | null;
	recorded_at: IsoDateTime;
	accepted_by: string;
	status: Lifecycle;
	status_reason: string | null;
	supersedes: Uuid | null;
	superseded_at: IsoDateTime | null;
	sensitivity: string[];
	src: string;
	[field: string]: unknown;
}

const path = (profile: string, collection: string) => p(profile) + '/' + collection;

/** Current and earlier versions, current first. */
export const listLog = (profile: string, collection: string) =>
	get<{ items: LogRecord[] }>(path(profile, collection), { history: true });

/** Add a record, or correct `previous`: a correction sends only what changes (a null clears a field). */
export const saveLog = (profile: string, collection: string, body: Record<string, unknown>, previous?: Uuid) =>
	post<LogRecord>(path(profile, collection) + (previous ? '/' + previous + '/correct' : ''), body);

export const retractLog = (profile: string, collection: string, id: Uuid, reason: string) =>
	post<LogRecord>(path(profile, collection) + '/' + id + '/retract', { reason });

/** Cycle records have their own sensitive browser endpoint. Only dates appear in the picker. */
export const cycleLinks = (profile: string) =>
	get<{ items: { id: Uuid; date: string; lifecycle: Lifecycle }[] }>(p(profile) + '/cycle', { lifecycle: 'all' });
