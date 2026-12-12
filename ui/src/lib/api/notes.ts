// Long notes (current state, profile narrative, visit preparation, briefs) and care directives:
// /api/profiles/{p}/notes and /api/profiles/{p}/directives (server routes/private_records.rs).
import { get, p, post } from './core';
import type { IsoDate, IsoDateTime, Lifecycle, Uuid } from './types';

/** The kinds a person writes here. Older kinds (priorities, journal, finding comments) stay readable. */
export const NOTE_KINDS = [
	'current_state',
	'profile_narrative',
	'visit_prep',
	'doctor_brief',
	'records_request',
	'visit_note',
	'note'
] as const;
export type NoteKind = (typeof NOTE_KINDS)[number];
/** One current version per profile: a new one replaces it. */
export const SINGLETON_KINDS: readonly string[] = ['current_state', 'profile_narrative'];
/** Kinds that can point at the appointment they prepare for or follow up. */
export const APPOINTMENT_KINDS: readonly string[] = ['visit_prep', 'visit_note', 'doctor_brief', 'records_request'];
export const NARRATIVE_MAX = 24000;
export const SHORT_MAX = 4000;
export const TITLE_MAX = 500;
export const MAX_SOURCES = 20;

export interface NoteQuote {
	id: Uuid;
	src_id: string;
	page_no: number;
	bbox: number[] | null;
	origin: string;
	quoted_text: string;
	clipped: boolean;
}

/** A quote as a correction sends it back: a correction replaces the quotes it is given. */
export type NoteQuoteIn = Pick<NoteQuote, 'src_id' | 'page_no' | 'bbox' | 'origin' | 'quoted_text'>;

export const keepQuotes = (quotes: NoteQuote[]): NoteQuoteIn[] =>
	quotes.map(({ src_id, page_no, bbox, origin, quoted_text }) => ({ src_id, page_no, bbox, origin, quoted_text }));

/** A list row: no body. */
export interface NoteSummary {
	id: Uuid;
	kind: string;
	title: string | null;
	written_at: IsoDateTime;
	author_kind: 'person' | 'agent' | 'import';
	lang: string | null;
	visit_id: Uuid | null;
	appointment_id: Uuid | null;
	relative_ids: Uuid[];
	quote_count: number;
	status: Lifecycle;
	status_reason: string | null;
	supersedes: Uuid | null;
	sensitivity: string[];
	src: string | null;
	recorded_at: IsoDateTime;
}

/** One version with its body and the citations this person can open. */
export interface NoteVersion extends Omit<NoteSummary, 'quote_count'> {
	body: string;
	effective_at: IsoDateTime | null;
	sources: string[];
}

export interface NoteDetail extends NoteVersion {
	quotes: NoteQuote[];
}

export interface NoteEdit {
	kind: string;
	title: string | null;
	body: string;
	effective_at: IsoDateTime | null;
	appointment_id: Uuid | null;
	visit_id: Uuid | null;
	relative_ids: Uuid[];
	sensitivity: string[];
	/** Absent on a correction: the server keeps the earlier list as it is. */
	sources?: string[];
	quotes?: NoteQuoteIn[];
	reason?: string;
	/** Add only: the current version a singleton note replaces. */
	supersedes?: Uuid | null;
}

const notes = (profile: string) => p(profile) + '/notes';

export const listNotes = (profile: string, q: { kind?: string; appointment_id?: Uuid; lifecycle?: 'current' | 'history' | 'all' } = {}) =>
	get<{ items: NoteSummary[] }>(notes(profile), q);

export const getNote = (profile: string, id: Uuid) => get<NoteDetail>(notes(profile) + '/' + id);

/** Every version, newest first, as far back as this person may read. */
export const noteHistory = (profile: string, id: Uuid) => get<{ items: NoteVersion[] }>(notes(profile) + '/' + id + '/history');

export function saveNote(profile: string, edit: NoteEdit, previous?: Uuid) {
	if (previous) {
		const { supersedes: _, ...body } = edit;
		return post<NoteDetail>(notes(profile) + '/' + previous + '/correct', body);
	}
	const { reason: _, ...body } = edit;
	return post<NoteDetail>(notes(profile), body);
}

export const retractNote = (profile: string, id: Uuid, reason: string) =>
	post<{ id: Uuid; status: 'retracted' }>(notes(profile) + '/' + id + '/retract', { reason });

// ---- care directives ----

export const DIRECTIVE_STATUSES = ['active', 'retired'] as const;
export const DIRECTIVE_MAX = 4000;

export interface Directive {
	id: Uuid;
	title: string;
	body: string;
	directive_status: (typeof DIRECTIVE_STATUSES)[number];
	effective_on: IsoDate | null;
	author_kind: 'person' | 'agent' | 'import';
	lifecycle: Lifecycle;
	status_reason: string | null;
	supersedes: Uuid | null;
	sensitivity: string[];
	src: string;
	recorded_at: IsoDateTime;
}

export interface DirectiveEdit {
	title: string;
	body: string;
	status: Directive['directive_status'];
	effective_on: IsoDate | null;
	sensitivity: string[];
	reason?: string;
}

const directives = (profile: string) => p(profile) + '/directives';

export const listDirectives = (profile: string) => get<{ items: Directive[] }>(directives(profile), { lifecycle: 'all' });

export function saveDirective(profile: string, edit: DirectiveEdit, previous?: Uuid) {
	if (previous) return post<Directive>(directives(profile) + '/' + previous + '/correct', edit);
	const { reason: _, ...body } = edit;
	return post<Directive>(directives(profile), body);
}

export const retractDirective = (profile: string, id: Uuid, reason: string) =>
	post<{ id: Uuid; status: 'retracted' }>(directives(profile) + '/' + id + '/retract', { reason });
