// REST API types. This file mirrors CONTRACTS.md "REST API": change both together.
// Ids are UUID strings, dates ISO 8601 strings, decimals arrive as JSON numbers or strings.

import type { PrintedValue } from '#lib/logic/cited';
import type { Features } from '#lib/logic/features';
import type { Lang, Localized, McpLang } from '../i18n/langs';

export type Uuid = string;
export type IsoDate = string; // 2026-11-07
export type IsoDateTime = string; // 2026-11-07T07:12:00Z
export type Role = 'owner' | 'guardian' | 'caregiver' | 'viewer';
export type Status = 'ok' | 'watch' | 'out' | 'stale' | 'nodata';
export type Lifecycle = 'provisional' | 'current' | 'superseded' | 'retracted';
export type Scope =
	| 'read:summary'
	| 'read:labs'
	| 'read:vitals'
	| 'read:wearables'
	| 'read:records'
	| 'read:genome'
	| 'read:genome_raw'
	| 'read:sensitive'
	| 'read:documents_text'
	| 'write:propose';

/** Free text that came from a document, a person or an agent. Render as text, never as HTML. */
export interface UntrustedText {
	trust: 'untrusted_text';
	origin: string;
	text: string;
}

export interface ApiErrorBody {
	detail: { code: string; message: string; allowed?: string[] } | string;
}

// ---------------------------------------------------------------- foundation ----

export interface ProfileSummary {
	id: Uuid;
	slug: string;
	display_name: string;
	initials: string;
	role: Role;
	can_manage: boolean;
	relationship: string | null;
	age: number | null;
	sex_at_birth: 'female' | 'male' | 'unknown' | null;
	country: string | null;
	is_minor: boolean;
	is_self: boolean;
	unit_pref: 'si' | 'conventional' | 'as_reported';
	genome_sensitive_ui: boolean;
	scopes: Scope[];
	/** The scopes of the caller's own grant, without what emergency access adds: the ZIP export reads with these. */
	own_scopes: Scope[];
	/** an emergency grant: it reads, and never shares (routes/shl.rs) */
	break_glass: boolean;
	/** Archive uploads require the caller's own grant, independent of emergency access. */
	archive_intake: boolean;
	flags?: number; // added by lane E when the status snapshot exists
}

export interface Me {
	user: { id: Uuid; display_name: string; locale: Lang };
	household: { id: Uuid; name: string };
	auth: { kind: 'session' | 'token' | 'dev' };
	profiles: ProfileSummary[];
	review_open: number;
	demo: boolean;
	/** The install's optional features (ownhealth-core features.rs); an older server sends none. */
	features?: Features;
}

export type SourceContentWithheld = 'step_up_required' | 'consent_required' | 'minor_rule' | 'insufficient_scope' | 'sensitive';

export interface SourceDetail {
	src_id: string;
	kind: string;
	label: string | null;
	status: Lifecycle | 'gone';
	facts: { table: string; id: Uuid; status: Lifecycle; status_reason: string | null }[];
	document: {
		id: Uuid;
		profile_id: Uuid | null;
		doc_type: string | null;
		mime: string;
		pages: number | null;
		provider_name: string | null;
		report_status: string | null;
		collected_at: IsoDateTime | null;
		reported_at: IsoDateTime | null;
		/** null when the reader may not open the file */
		sha256: string | null;
		status: string;
	} | null;
	location: { page: number; bbox: [number, number, number, number] | null; units: 'pt' } | null;
	import_ref: string | null;
	created_at: IsoDateTime;
	text: UntrustedText | null;
	content_withheld?: SourceContentWithheld;
	/** The page a corrected value was first read from; absent when the reader cannot open one. */
	printed?: {
		document: { id: Uuid; doc_type: string | null; mime: string; pages: number | null };
		location: { page: number; bbox: [number, number, number, number] | null; units: 'pt' };
	};
	/** Each edit of the value up to this version, oldest first. */
	corrections?: {
		recorded_at: IsoDateTime;
		reason: string | null;
		from: { value: string | null; unit: string | null };
		to: { value: string | null; unit: string | null };
	}[];
}

/** What is printed on file behind a citation, and what became of it. */
export interface SourcePrinted {
	/** Of the source as a whole; null for one with no printed value. A source can stand behind several results. */
	state: 'unchanged' | 'corrected' | 'withdrawn' | null;
	/** Each result, with what became of it. */
	printed: (PrintedValue & { state: 'unchanged' | 'corrected' | 'withdrawn' })[];
	/** The versions in use now that this reader can open. `replaces` is the index in `printed` of the result that each came after. */
	in_use: (PrintedValue & { src_id: string; replaces: number })[];
}

export interface Check {
	name: string;
	ok: boolean;
	reason: string | null;
	detail: string | null;
}

export interface McpChangeReview extends Record<string, unknown> {
	draft: {
		record_kind: string;
		op: 'add' | 'correct' | 'retract';
		target?: { id: string; version: string } | null;
		reason?: string | null;
		fields?: Record<string, unknown> | null;
		based_on: string[];
	};
	previous_fields: Record<string, unknown>;
	/** What approval stores for the fields it normalizes or changes without the draft naming them.
	 * Empty when a relative's change stores no field; absent on one proposed before the server sent it. */
	next_fields?: Record<string, unknown> | null;
	checks: { code: string; severity: string }[];
}

/** GET /review/{id}/family-preview. A link or change item lists the fields it would change on the
 * shared relative; a conflict item lists the values the files disagree on. Names and values appear
 * only when the reviewer can open every file behind the relative. */
export interface FamilyPreview {
	ancestor_id?: Uuid;
	digest?: Uuid;
	keep_digest?: Uuid;
	relinks?: boolean;
	/** The approval restores a relative nobody holds; its retained details stay out of the preview. */
	restores?: boolean;
	/** The approval makes the relative sensitive: readers without sensitive access lose it. */
	restricts_access?: boolean;
	display_name?: string | null;
	unavailable?: boolean;
	fields?: { field: string; current: unknown; incoming: unknown; after: unknown }[];
	candidates?: { id: Uuid; display_name: string | null }[];
	/** `withheld_by`: the other field's value that withholds this one, a reason and never a choice.
	 * `sources`: reviewer-visible source references parallel to `values`. */
	conflicts?: {
		field: string;
		current: unknown;
		values: unknown[];
		sources?: { src_id: string; document_id: Uuid; filename: string | null }[][];
		withheld_by?: { field: string; value: unknown } | null;
	}[];
	/** An adoption only: the parent links its approval drops because they would close a cycle in the
	 * pedigree. The digest covers them, so a change meanwhile sends the approval back (409). */
	dropped_edges?: {
		id: Uuid;
		from_member_id: Uuid;
		from_name?: string | null;
		to_member_id: Uuid | null;
		to_name?: string | null;
		relationship: string;
	}[];
}

export interface ReviewItem {
	id: Uuid;
	kind:
		| 'candidate_row'
		| 'agent_proposal'
		| 'mcp_change'
		| 'fhir_unmapped'
		| 'document_identity'
		| 'amended_report'
		| 'rederive_diff'
		| 'genome_reinterpretation'
		| 'job_failed'
		| 'pending_document'
		| 'restore_check_failed'
		| 'near_duplicate'
		| 'encrypted_document'
		| 'fhir_unmapped_summary'
		| 'family_proposal'
		| 'imaging_study'
		| 'source_gap'
		| 'family_link'
		| 'family_change'
		| 'family_conflict'
		| 'family_adopt';
	profile_id: Uuid | null;
	status: 'open' | 'accepted' | 'rejected' | 'dismissed';
	reasons: string[];
	/** A token of what this card shows, on an open item that holds results. Its accept sends it back. */
	seen?: string;
	document_id: Uuid | null;
	candidate_row_id: Uuid | null;
	observation_id: Uuid | null;
	/** candidate_row: {observation, src, checks: Check[], cells, page_no, bbox, row_conf, why_not, allowance} */
	payload: Record<string, unknown>;
	row_conf: number | null;
	proposed_by_token: Uuid | null;
	context_src_ids: string[] | null;
	/** v0.2: documents the proposing token read in the hour before (when the server sends them). */
	context_documents?: Uuid[] | null;
	decided_by: Uuid | null;
	decided_at: IsoDateTime | null;
	decision_reason: string | null;
	result_ids: Uuid[] | null;
	created_at: IsoDateTime;
}

export interface ImportItem {
	filename: string;
	kind: 'clinical_archive_jsonl' | 'archive_support' | 'pdf' | 'image' | 'apple_health_zip' | 'garmin_zip' | 'strava_zip' | 'fitbit_takeout' | 'fhir_json' | 'fhir_ndjson' | 'genome_facts' | 'vcf' | 'tbi' | 'fit' | 'fit_gz' | 'libreview_csv' | 'dexcom_clarity_csv' | 'ccda';
	sha256: string;
	document_id?: Uuid;
	duplicate?: boolean;
	job_id?: number | null;
	attached_to?: string;
}

export interface JobInfo {
	id: number;
	kind: string;
	state: 'queued' | 'running' | 'done' | 'failed' | 'dead';
	attempts: number;
	max_attempts: number;
	last_error: string | null;
	result: Record<string, unknown> | null;
	created_at: IsoDateTime;
	finished_at: IsoDateTime | null;
	profile_id: Uuid | null;
	filename: string | null;
	document_id: Uuid | null;
}

// ------------------------------------------------- lane E: status, dashboard ----

export interface MarkerRow {
	alias_group: string;
	name: string; // localized display name
	value: string; // as printed, or canonical in the chosen units
	unit: string;
	status: Status;
	stale: boolean;
	date: IsoDate;
	src: string; // src id
	src_label: string | null; // 'LabNorte · 2026-09-14 · p2'; null until the importer labels the source
	spark: number[];
	band: [number, number] | null;
	rule?: string | null; // rule id that set the status; src is null for wearable rows (no single source)
	assumptions?: ObservationAssumption[]; // what the judgement assumed; absent when nothing
}

export interface SystemCard {
	key: string; // cardiometabolic | liver | kidney | thyroid | blood | inflammation | vitamins | sleep | fitness
	name: string;
	status: Status;
	markers: MarkerRow[];
	newest: IsoDate | null;
	rule: string; // the id of the rule that set the status; the pack file when the card is withheld
	rule_file?: string; // the pack file of the system, e.g. 'cardiometabolic.yaml'
	withheld?: boolean; // true when the access does not cover this card (status 'nodata' is a placeholder, no markers)
	needs?: string; // the scope a withheld card needs, e.g. 'read:labs' (requested from lane E)
}

export interface MedChip {
	name: string;
	strength: string | null;
	since: IsoDate | null;
	src: string;
	pgx: { gene: string; label: string; phenotype: string; level: string | null; text: string } | null;
}

export interface Dashboard {
	profile: string;
	as_of: IsoDate;
	subtitle: string;
	systems: SystemCard[];
	medications: MedChip[];
	changes: { name: string; from: string; to: string; unit: string; direction: 'up' | 'down'; status: Status }[];
	changes_vs: IsoDate | null;
	not_measured_this_time: string[];
	due: { title: string; why: string; status: Status; kind: 'lab' | 'vaccine' | 'screening'; phase: string | null; rule?: string }[];
	/** Screenings, vaccines and lab gaps of ownhealth.prevention/v1 (0.4.0); the Due card merges it with `due`. */
	prevention_due?: import('../logic/due').DueItem[];
	/** The scopes the Due card lacks to show every item; empty when nothing is withheld. */
	prevention_withheld?: string[];
	genome: { summary: string; chips: string[]; hidden: number; source: string | null } | null;
	review_open: number;
	state_hash: string;
	rules_version: string;
	generated_at: IsoDateTime;
}

// ------------------------------------------------ lane A: observations, trend ----

export interface ObservationOut {
	id: Uuid;
	src: string;
	src_label: string | null;
	name: string;
	printed: { name: string; value: string; unit: string | null; range: string | null; flag: string | null };
	value: number | null;
	comparator?: '<' | '<=' | '>' | '>=' | null;
	unit: string | null;
	loinc: string | null;
	alias_group: string;
	interpretation: 'L' | 'N' | 'H' | 'LL' | 'HH' | 'A' | null;
	method: string | null;
	date: IsoDate;
	lab: string | null;
	accepted_by: 'auto' | 'person' | 'import';
	status: Lifecycle;
	/** What the stored judgement assumed about the person; absent when nothing. */
	assumptions?: ObservationAssumption[];
}

/** `not_pregnant`: a range for pregnancy was printed and no pregnancy was recorded, so the general range judged it. */
export type ObservationAssumption = 'not_pregnant';

export interface TrendPoint {
	/** The observation the point draws, for its Correct and Withdraw. */
	id: Uuid;
	date: IsoDate;
	value: number | null;
	comparator?: '<' | '<=' | '>' | '>=' | null;
	assumptions?: ObservationAssumption[];
	unit: string | null;
	printed: string; // raw printed string, shown on hover
	range: string | null;
	ref_low: number | null;
	ref_high: number | null;
	flag: string | null;
	method: string | null;
	loinc: string | null;
	lab: string | null;
	src: string;
	src_label: string | null;
	status?: Status; // lane E's status word as of the point's date
	method_change?: boolean; // another method or lab than the point before it
}

export interface Trend {
	name: string;
	alias_group: string;
	codes: string[];
	unit: string;
	unit_options: string[];
	points: TrendPoint[];
	annotations: { date: IsoDate; end: IsoDate | null; end_unknown?: true; label: string; src: string }[];
	stats: {
		n: number;
		last_vs_previous_pct: number | null;
		rcv_pct: number | null;
		exceeds_rcv: boolean | null;
		// rule pack 0.2.0: the last two points differ in method or lab, so the change is not judged
		method_change?: boolean;
		cv_i?: string | null;
		cv_a?: string | null;
		rcv_cite?: string | null;
		// the person's usual level: mean of 3 to 5 earlier points with the same method and lab
		baseline?: { set_point: number; low: number; high: number; n: number; outside: boolean; rule: string; cite: string } | null;
	};
	limitations: string[];
}

// ------------------------------------------------------- lane D: genome ----

export type CallState = 'ref' | 'alt' | 'no_call' | 'not_on_array' | 'not_covered';

export interface GenomeFinding {
	id: string; // f_ + 16 hex
	category: string;
	gene: string | null;
	title: string;
	diplotype: string | null;
	phenotype: string | null;
	rsid: string | null;
	zygosity: string | null;
	evidence: 'E1' | 'E2' | 'E3' | 'E4';
	confidence: 'high' | 'medium' | 'low' | 'unconfirmed';
	call_state: CallState | null;
	verification: 'provisional' | 'confirmed' | 'refuted';
	summary: UntrustedText | null;
	drugs: string[];
	src: string;
}

// GET /profiles/{p}/genome/variant?rsid=|hgvs=|region= (read:genome_raw)
export interface VariantCall {
	source: string;
	assay: string;
	call_state: CallState;
	genotype?: string | null;
	gt?: string | null;
	zygosity?: string | null;
	dp?: number | null;
	gq?: number | null;
	basis: string;
	reason?: string;
	src: string;
}

export interface VariantLookup {
	query: string;
	variant?: { gene: string | null; chrom: string; pos: number; ref: string | null; alt: string | null; rsid: string | null };
	calls?: VariantCall[];
	withheld?: 'withheld_sensitive' | 'withheld_minor' | null;
	cited_by_findings?: string[];
	region?: { chrom: string; start: number; end: number };
	records?: (VariantCall & { chrom: string; pos: number; ref: string; alts: string[] })[];
	clipped?: { gene: string; start: number; end: number; reason: string }[];
	next_cursor?: string | null;
	limitations: string[];
	notice: string;
}

// ---------------------------------------------------- lane C: wearables, records ----

/** Only on a day of a continuous metric whose source has data in at least 3 hours fewer than another source. */
export interface PartialDay {
	hours_with_data: number;
	other_source_id: number;
	other_device: string;
	other_hours_with_data: number;
	/** the hours in which only the other source has data, local HH:MM (24:00 is the end of the day) */
	gaps: { from: string; to: string }[];
}

export interface WearableMetric {
	metric: string;
	label: string;
	unit: string;
	/** 'sum': value is the day total (steps, sleep minutes); 'mean': the day average */
	agg: 'sum' | 'mean';
	latest: number | null;
	latest_date: IsoDate | null;
	/** the mean of the 30 days to as_of, whatever window was read; `avg_30d_days` days had a value */
	avg_30d: number | null;
	avg_30d_days: number;
	/** each day comes from the highest-priority source that has data, named on the day */
	series: { date: IsoDate; value: number | null; min: number | null; max: number | null; source_id: number | null; device: string | null; partial_day?: PartialDay }[];
	coverage_pct: number;
	/** the one source of the days read, or null when several (or none) gave them */
	source: string | null;
	/** each source of the days read and how many days it gave */
	sources: { source_id: number; device: string | null; days: number }[];
	/** only when an HRV source was left out of this entry */
	limitations?: string[];
}

/** GET /profiles/{p}/wearables/{metric}?window=&resolution= */
export interface WearableSeries {
	metric: string;
	label: string;
	unit: string;
	agg: 'sum' | 'mean';
	resolution: 'day' | 'hour';
	window: string;
	priority: number[];
	points: {
		t: IsoDateTime;
		value: number | null;
		min: number | null;
		max: number | null;
		mean: number | null;
		median: number | null;
		p10: number | null;
		p90: number | null;
		n: number;
		coverage: number;
		source_id: number;
		device: string | null;
		partial_day?: PartialDay;
	}[];
	/** only when an HRV source was left out of this series */
	limitations?: string[];
}

export interface WearablesSummary {
	metrics: WearableMetric[];
	devices: { source_id: number; provider: string; device: string | null; device_id: string | null; last_sample: IsoDateTime | null; coverage_pct: number }[];
	/** Only when a push feed went silent: when its last new readings came in. */
	no_new_readings?: { kind: string; name: string; since: IsoDateTime }[];
}

export interface RecordOut {
	id: Uuid;
	kind: 'condition' | 'medication' | 'allergy' | 'immunization' | 'procedure' | 'visit';
	title: string;
	detail: Record<string, unknown>;
	status: Lifecycle;
	status_reason: string | null;
	/** id of the version this one corrected */
	supersedes: Uuid | null;
	src: string;
	recorded_at: IsoDateTime;
	/** A medicine or supplement: its label photos (document ids), newest first. */
	labels?: Uuid[];
}

// ---------------------------------------------------------- lane H: timeline ----

export interface TimelineEvent {
	date: IsoDate;
	type: 'lab' | 'visit' | 'imaging' | 'diagnosis' | 'medication' | 'vaccine' | 'genome' | 'procedure' | 'document';
	title: string;
	detail: string | null;
	country: string | null;
	flags: string[];
	src: string | null;
	src_label: string | null; // 'LabNorte · 2026-09-14 · p1'
	provider: string | null; // lab or clinic name when the source records one
	/** document events only: the document is its own source */
	document_id?: Uuid;
	doc_type?: string; // present for a genome file
	filename?: UntrustedText | null;
	/** imaging events only (slice 42): one event per study, its linked report folded in */
	study_id?: Uuid;
	study_instance_uid?: string;
	/** the day the disc names; null when it names none, and `date` is then the report's day or the day it was recorded */
	study_date?: IsoDate | null;
	/** the report the import linked to the study, while it is an active document the reader may see */
	report_document_id?: Uuid | null;
	/** POST it for a one-hour viewer link; null when Orthanc holds no study for it, or only emergency access reads */
	viewer_open?: string | null;
	series?: number | null;
	instances?: number | null;
}

/** POST /imaging/import: the stored upload and the job that reads it (follow it with GET /jobs?ids=). */
export interface ImagingImport {
	import_id: Uuid;
	duplicate: boolean;
	job_id: number | null;
	files: number;
}

/** One course of a medicine or the run of a condition: the biomarker chart's annotation shape plus its src. */
export interface TimelineSegment {
	date: IsoDate;
	end: IsoDate | null; // null while it runs, or when it ended on a day nobody knows (end_unknown)
	end_unknown?: true; // with a null end, the stop date is unknown
	label: string;
	src: string | null;
	src_label: string | null; // 'Rx · 2022-06-20'
}

/** A row of the timeline's bars lane (slice 6). */
export interface TimelineSpan {
	type: 'diagnosis' | 'medication';
	label: string;
	segments: TimelineSegment[];
}

export interface Timeline {
	events: TimelineEvent[];
	spans: TimelineSpan[];
	withheld: { by_scope: string[] };
}

// ------------------------------------------------ lane B: documents ----

export interface DocumentSummary {
	id: Uuid;
	profile_id: Uuid | null;
	filename: UntrustedText | null;
	doc_type: string | null;
	provider_name: string | null;
	collected_at: IsoDateTime | null;
	pages: number | null;
	status: 'active' | 'retracted';
	flags: Record<string, unknown>;
	open_review: number;
	/** Only on a device export whose readings a later import still has to bring back. */
	reading?: 'queued' | 'failed';
	snippet: UntrustedText | null; // full-text search hit, UI only
	evidence_day?: IsoDate | null; // the list only: the collection day, else the report day
}

/** The order of a lab PDF's printed numeric dates (`11/03/2026`): 11 March or 3 November (#438). */
export type DateOrder = 'day_first' | 'month_first';

/** A document's printed birth, collection and report dates read in one order, as ISO days. */
export interface DateReadings {
	birth: IsoDate | null;
	collected: IsoDate | null;
	reported: IsoDate | null;
}

/**
 * `flags.date_order` of a lab PDF whose printed dates read as two different days: the values as
 * printed, the order the import read them in, whether the page left it unclear, the order a person
 * chose, and both readings.
 */
export interface DateOrderFlag {
	printed: { birth: string | null; collected: string | null; reported: string | null };
	short_year: boolean;
	read_as: DateOrder;
	unclear: boolean;
	chosen: DateOrder | null;
	readings: Record<DateOrder, DateReadings>;
}

/** `POST /review/date-order`: the rows released (accepted) and still held after the choice. */
export interface DateOrderChange {
	document_id: Uuid;
	order: DateOrder;
	changed: boolean;
	collected_at: IsoDateTime | null;
	dates: { name: string; ok: boolean; reason: string | null; detail: string | null };
	released: Uuid[];
	held: Uuid[];
}

export interface DocumentDetail extends DocumentSummary {
	mime: string;
	/** Only with a file that the reader may open. */
	size_bytes?: number;
	pages_info: { page_no: number; width_pt: number; height_pt: number; text_layer_ok: boolean; flags: Record<string, unknown> }[];
}

// ---------------------------------------- lane G: tokens, audit, family ----

export interface TokenOut {
	id: Uuid;
	label: string;
	prefix: string;
	scopes: Scope[];
	profiles: string[]; // slugs
	default_profile: string | null;
	identity_mode: 'full' | 'pseudonymous' | 'minimal';
	lang: McpLang;
	units: 'si' | 'conventional' | 'as_reported';
	limits: Record<string, number>;
	created_at: IsoDateTime;
	expires_at: IsoDateTime;
	last_used_at: IsoDateTime | null;
	revoked_at: IsoDateTime | null;
}

export interface AuditOut {
	id: number;
	ts: IsoDateTime;
	actor: string; // 'Alex Rivera' or 'Claude Code · laptop (token)'
	via: string;
	action: string;
	tool: string | null;
	profile: string | null;
	rows_out: number | null;
	bytes_out: number | null;
	result_kind: string | null;
	actor_kind?: 'user' | 'token' | 'share' | 'system';
	resource_type?: string | null;
	resource_ids?: string[];
	src_ids?: string[];
	args_summary?: string | null; // codes and ids only; free text is hashed
	withheld?: Record<string, unknown> | null;
}

/** GET /api/audit/chain: how far the hash chain holds, and the head the last backup kept outside the database. */
export interface AuditChainOut {
	ok: boolean;
	verified: number; // entries checked from the first one
	broken: { seq: number | null; kind: 'hash' | 'prev_hash' | 'missing_link' | 'missing_event' | 'unlinked' | 'uncheckable' } | null;
	anchor: { state: 'none' | 'ok' | 'mismatch' | 'unreadable' | 'unchecked'; seq: number | null; at: IsoDateTime | null }; // unchecked: the log itself cannot be checked
}

/** GET /api/audit/who?profile=: one row per actor and channel on that profile. */
export interface AuditWhoOut {
	profile: string;
	scope: 'everyone' | 'own'; // own: the person only views this profile, so the rows are their own actions
	items: { actor: string; actor_kind: string; via: string; events: number; first_ts: IsoDateTime; last_ts: IsoDateTime }[];
}

/** GET /api/mcp/session-report, visible only to the household owner. */
export interface SessionReportOut {
	enabled: boolean;
	sessions: {
		started_at: string;
		ended_at: string;
		tools: {
			tool: string;
			calls: number;
			not_assessed_calls: number;
			not_assessed_n: number;
			budget_cuts: number;
			denied: number;
			errors: number;
			/** null for the tool that sends the parts of a file: they add up to its size. */
			arg_bytes: number | null;
		}[];
	}[];
}


export interface TokenUsageDay {
	calls: number;
	facts: number;
	bytes: number;
	lookups: number;
	proposals: number;
}

export interface TokenUsage {
	token_id: Uuid;
	day: IsoDate;
	today: TokenUsageDay;
	limits: Record<string, number>;
	history: (TokenUsageDay & { day: IsoDate })[];
}

export interface Household {
	members: {
		user_id: Uuid;
		display_name: string;
		locale?: Lang;
		logins?: { passkeys: number; oidc: boolean; password: boolean };
		enrolled?: boolean; // false: invited, has not logged in yet
		invite_pending?: boolean;
		own_profile?: string | null; // slug of the profile this login claimed
		is_me?: boolean;
		can_manage?: boolean;
		can_remove?: boolean;
	}[];
	// profiles carry, beyond ProfileSummary: claimed, locks, genome_sensitive_agents, and the birth date of
	// the profiles the caller manages (null on the others)
	profiles: (ProfileSummary & { claimed?: boolean; locks?: Scope[]; genome_sensitive_agents?: boolean; birth_date?: IsoDate | null })[];
	grants: { user_id: Uuid; profile: string; role: Role; categories: Scope[]; expires_at: IsoDateTime | null; granted_at?: IsoDateTime }[];
	// the household's age of majority in force (its own setting, else the server's)
	age_of_majority?: number;
	// profiles past the age of majority that wait for their person to take them over (caller is guardian);
	// invited: a claim invite for it is still open
	transfer_pending?: { profile: string; invited: boolean }[];
	// who had access to the caller's own profile until she took it over at majority, and has none now
	former_access?: { profile: string; user_id: Uuid; role: Role; categories: Scope[]; expires_at: IsoDateTime | null; ended_at: IsoDateTime }[];
}

/** GET /auth/state: what the login, setup and enrol pages need. */
export interface AuthState {
	setup_needed: boolean;
	passkeys_possible: boolean; // false on plain HTTP at a LAN address: WebAuthn cannot run there
	password_allowed: boolean;
	oidc: { enabled: boolean; label: string | null };
	user: {
		id: Uuid;
		display_name: string;
		locale: Lang;
		passkeys: number;
		recovery_codes_left: number;
		oidc_linked: boolean;
	} | null;
	method: 'passkey' | 'recovery' | 'oidc' | 'password' | null;
	auth_kind: 'session' | 'token' | 'dev' | null;
	step_up_fresh: boolean;
	step_up_seconds: number;
}

/** POST /auth/step-up/begin. Then POST /auth/step-up/finish {credential} or {password}, or go to `url`. */
export type StepUpBegin =
	| { method: 'passkey'; options: Record<string, unknown> }
	| { method: 'password' }
	| { method: 'oidc'; url: string };

/** Setup, enrol: shown once. */
export interface EnrolResult {
	user_id: Uuid;
	profile?: string;
	recovery_codes: string[];
}

export interface InviteOut {
	user_id: Uuid;
	code: string;
	url: string; // `${base}/enroll?code=...`
	expires_in_days: number;
}

// ------------------------------------------- lane I-ui-2: shapes as the backend sends them ----
// The genome and drug-check responses as the backend sends them: GenomeView, DrugCheckView.

export interface GenomeFindingFull extends Omit<GenomeFinding, 'call_state'> {
	call_state: CallState | null;
	hgvs: string | null;
	activity_score: number | null;
	value: Record<string, unknown>;
	clinvar: { variation_id: number; stars: number; native: string } | null;
	condition: { name: string; inheritance: string | null } | null;
	evidence_native: string | null;
	confidence_basis: string | null;
	status: Lifecycle;
	sensitive: boolean;
	confirm_clinically: boolean;
	limitations: UntrustedText[];
	/** The source of the drug guidance, which can be another file than `src`; null without guidance. */
	guidance_src?: string | null;
	variants: { rsid: string | null; call_state: CallState; gt: string | null; zygosity: string | null }[];
	source: { assay: string; tool: string; sample_id: string | null } | null;
	/** A PGx call made against an older CPIC or PharmCAT release (null when current). */
	stale?: PgxStale | null;
	/** A PRS outside its validated coverage or ancestry has no percentile: status says so, reason_code why. */
	prs?: { status: 'interpretable' | 'not_interpretable'; reason_code: 'low_variant_match' | 'ancestry_outside_evaluation' | null } | null;
	/** A rare P/LP typed on a chip: unconfirmed, with the PPV figure and its source. */
	chip_note?: { code: 'chip_rare_unconfirmed'; ppv_pct: number; cite: string } | null;
	/** It rests on two variants of one gene, and nobody knows whether both sit on the same copy. */
	phase_note?: { code: 'phase_unknown'; text: string };
}

/** Since when a PGx call is stale, the releases that superseded it, and the OwnGenome steps that make it again. */
export interface PgxStale {
	since: IsoDate;
	by: string[];
	/** The OwnGenome steps that make the call again, each with its doc. */
	rerun_steps: { step: number; name: string; cite: string }[];
}

/** One CPIC gene on the Genome screen: its call, or why there is none, and the current medicines it touches. */
export interface PgxGridRow {
	gene: string;
	status: 'found' | 'not_assessed' | 'withheld';
	diplotype: string | null;
	phenotype: string | null;
	activity_score: number | null;
	call_state: CallState | null;
	markers: { marker: string; present: boolean | null }[];
	evidence: string | null;
	confidence: string | null;
	actionable: boolean;
	stale: PgxStale | null;
	coverage: { state: string; reason: string | null } | null;
	/** The coverage of the gene's structural variants (a `<GENE>-SV` target), when the source has one. */
	sv_coverage: { state: string; reason: string | null } | null;
	/** null: the reader may not see records. */
	meds: { name: string; kind: string | null; src: string | null }[] | null;
	fact_ids: string[];
	src: string | null;
}

/** One ClinVar classification in a genome event: our class vocabulary, ClinVar's own wording and stars. */
export interface ClinvarClass {
	class?: 'plp' | 'vus' | 'conflicting' | 'blb' | 'other';
	significance?: string;
	stars?: number | null;
	fact_id?: string;
}

/** GET /profiles/{p}/genome/events: a withheld event carries no kind, gene, classes or alert flag. */
export interface GenomeEvent {
	id: Uuid;
	release_from: string | null;
	release_to: string;
	unconfirmed: boolean;
	created_at: IsoDateTime;
	text: Localized;
	withheld?: 'minor' | 'sensitive';
	alerted?: boolean;
	kind?:
		| 'upgraded_to_plp'
		| 'downgraded_from_plp'
		| 'vus_resolved'
		| 'became_conflicting'
		| 'significance_changed'
		| 'stars_changed'
		| 'new_assertion_on_carried_variant';
	gene?: string | null;
	variation_id?: number;
	old?: ClinvarClass;
	new?: ClinvarClass;
}

export interface GenomeEvents {
	events: GenomeEvent[];
	withheld: { sensitive: number; minor_rule: number };
	/** The newest ClinVar release compared for this profile's genomes; null before the first. */
	release?: string | null;
	/** The household's weekly ClinVar check is on. */
	weekly?: boolean;
	/** Where a reclassified call is made again: OwnGenome's command, in every registry language. */
	rerun?: Localized;
}

/** One genome finding the person withdrew (GET /profiles/{p}/genome/withdrawn). */
export interface GenomeWithdrawnItem {
	fact_id: string;
	/** The withdrawal shown; a restore names it. */
	withdrawal_id: string;
	category: string;
	gene: string | null;
	rsid: string | null;
	hgvs: string | null;
	diplotype: string | null;
	phenotype: string | null;
	zygosity: string | null;
	call_state?: CallState | null;
	condition: { name?: string | null } | null;
	value: Record<string, unknown> | null;
	evidence: string;
	confidence: string;
	src: string;
	/** A PRS outside its validated coverage is refused here as on the page. */
	prs?: { status: string; reason_code: string | null } | null;
	reason: string;
	withdrawn_at: IsoDateTime;
}

export interface GenomeWithdrawn {
	items: GenomeWithdrawnItem[];
	/** Withdrawn findings the gate withholds (sensitive, or the minor rule): counted, not listed. */
	withheld: number;
}

/** Where a genome dataset keeps its files: the facts file's own list and the run's inputs. Paths only. */
export interface GenomeFiles {
	datasets: {
		src: string;
		sample_id: string;
		assay: string;
		imported_at: IsoDateTime;
		/** Paths relative to the sample folder; `attached` when OwnHealth holds the bytes. */
		files: { role: string; path: string; bytes: number | null; index_path: string | null; attached: boolean }[];
		/** The reads or VCF the run started from, when the facts file names them. */
		inputs: { kind: string; path: string; bytes: number | null }[];
	}[];
}

export interface GenomeView {
	dataset: {
		assay: string;
		platform: string | null;
		mean_depth: number | null;
		build: string;
		source_tool: string;
		generated_utc: IsoDateTime | null;
		imported_at: IsoDateTime;
		db_versions: Record<string, string>;
		raw_files: Record<string, boolean>;
		src: string;
	} | null;
	tiles: { key: string; value: string; detail: string; actionable?: number; genes?: string; hidden?: number }[];
	pgx_grid?: PgxGridRow[];
	findings: GenomeFindingFull[];
	coverage: { target: string; panel: string | null; state: 'assessed' | 'partial' | 'not_assessed'; reason: string | null }[];
	not_assessed: { gene?: string; panel: string; reason: string }[];
	withheld: { sensitive: number; minor_rule: number };
	locked: { category: string; gene: string | null }[];
	consent: { ui: boolean; agents: boolean; can_change: boolean };
	is_minor: boolean;
	limitations: string[];
	/** The same limitations as codes, in the same order, so the page can say them in its language. */
	limitation_codes?: { code: string; assay: string | null }[];
	notice: string;
	notice_code?: string;
}

export interface DrugCheckView {
	drug: { name: string; query: string; cpic_drug_id: string | null; currently_taking: boolean; genes: string[] };
	pgx: {
		gene: string;
		diplotype: string | null;
		phenotype: string | null;
		activity_score: string | null;
		evidence: string;
		confidence: string;
		call_state: CallState | null;
		cpic_level: string | null;
		src: string;
		// Set while another genome file gives a result that does not lead to the usual-dose text of this one.
		usual_dose_not_quoted?: boolean;
	}[];
	phenoconversion: { gene: string; by: string; inhibitor_strength: string; computed: boolean; functional_phenotype: string | null; rule: string | null; src: string; text: string }[];
	current_medications_relevant: { name: string; kind: 'medication' | 'supplement'; since: IsoDate | null; relation: string; relation_text: string; src: string }[];
	relevant_labs: {
		name: string;
		alias_group: string;
		value: string | null;
		unit: string | null;
		date: IsoDate | null;
		status: Status;
		stale: boolean;
		reason: string;
		src: string | null;
	}[];
	// CPIC rows quote the bundled snapshot; DPWG rows quote the genome file, as untrusted text.
	guidance: { source: string; level: string | null; strength: string | null; applies_to: string; population: string | null; quote: string | UntrustedText | null; url: string | null; origin: 'cpic_snapshot' | 'genome_facts'; based_on?: string[]; confidence?: string | null; results?: Record<string, string | null> }[];
	not_assessed: string[];
	limitations: string[];
	withheld: { by_scope: string[] };
	db_versions: Record<string, string>;
	notice: string;
}

export interface PasskeyOut {
	id: string;
	label: string | null;
	created_at: IsoDateTime;
	last_used_at: IsoDateTime | null;
}

// ---- calculators (GET /profiles/{p}/calculators, ownhealth.calculators/v1 rendered) ----
export interface CalcInput {
	group: string;
	name: string;
	/** as recorded */
	value: string;
	unit: string | null;
	date: IsoDate;
	src: string;
	/** the value in the formula's unit, when the formula needed another one */
	converted?: { value: string; unit: string };
	/** a line that is no lab value, as words: 'no diabetes recorded', 'never smoked', a wearable mean with its window */
	text?: string;
}

export interface CalcItem {
	id: string;
	version: string;
	name: string;
	/** the name a narrow row has room for */
	short: string;
	status: 'ok' | 'refused' | 'not_assessed';
	/** only when status is ok */
	value?: string;
	unit?: string | null;
	date?: IsoDate;
	person?: { age?: number; sex?: string };
	inputs: CalcInput[];
	cite: string;
	src: string[];
	reason_code?: string;
	/** the reason's parameters: `groups` names the missing inputs */
	reason?: { groups?: string[] };
	/** SCORE2's risk region, from the profile's country */
	region?: string;
	/** why it was not computed */
	text?: string;
	limitations?: string[];
	category?: { code: string; low: string; high: string; cite: string };
	/** the published band, then the limitations, in the reader's language */
	notes: string[];
	/** the dashboard card it belongs to */
	system: string;
	/** alias groups whose biomarker page lists it */
	shows_on: string[];
}

export interface Calculators {
	schema: string;
	profile: string;
	as_of: IsoDate;
	rules: string;
	units: string;
	lang: string;
	items: CalcItem[];
	calculators_hash: string;
}

// v0.3 document gaps (GET /profiles/{p}/gaps): ownhealth.gaps/v1 in one language, trimmed to the caller's scopes.
export interface GapItem {
	key: string;
	rule: 'visit_without_report' | 'records_hole' | 'claim_without_report';
	source: string;
	cite: string;
	src: string[];
	documents?: Uuid[];
	labs?: boolean;
	/** visit_without_report: the visit day, its provider and the letter of the profile's country, if any;
	 * claim_without_report: the first day of the claim and its provider, when the claim names one */
	date?: IsoDate;
	provider?: string;
	letter?: string;
	/** records_hole: the dated facts on each side and the days between */
	from?: IsoDate;
	to?: IsoDate;
	days?: number;
	title: string;
	why: string;
	/** In `hidden`: what the person decided about it on the Due list (item `gap:<key>`). */
	decision?: { kind: 'snooze' | 'dismiss' | 'done'; until?: IsoDate };
}

export interface Gaps {
	schema: string;
	profile: string;
	as_of: IsoDate;
	rules: string;
	country?: string;
	lang: string;
	items: GapItem[];
	/** Gaps snoozed, dismissed or marked done on the Due list; absent when there are none. */
	hidden?: GapItem[];
	withheld: number;
	withheld_scopes: string[];
	/** A claims file this caller may open could not be read, so visits can be missing; absent otherwise. */
	claims_unread?: true;
	/** Absent for a caller without read:records. */
	gaps_hash?: string;
}

// v0.4.0 next-draw planner: GET /profiles/{p}/next-draw (read:labs), in one language.
export interface NextDrawReason {
	kind: 'recency' | 'never_measured' | 'lab_range';
	rule: string;
	cite?: string;
	src: string[];
	/** why the test is listed, in the reader's language */
	text: string;
	last?: IsoDate;
	value?: string;
	unit?: string;
	ref?: string;
	flag?: string;
	date?: IsoDate;
}
export interface NextDrawItem {
	group: string;
	name: string;
	loinc?: string;
	prep: string[];
	reasons: NextDrawReason[];
}
export interface NextDrawSection {
	/** the preparation rows this group of tests shares; empty for the tests with none */
	prep: string[];
	title: string;
	notes: { id: string; name: string; text: string; source: string; cite: string }[];
	items: NextDrawItem[];
}
export interface NextDraw {
	schema: string;
	profile: string;
	as_of: IsoDate;
	lang: string;
	rules: string[];
	state_hash: string;
	prevention_hash?: string;
	count: number;
	sections: NextDrawSection[];
	/** the words of the sheet (title, notice, empty, ...) */
	labels: Record<string, string>;
}

// ------------------------------------------------- SMART Health Links (shl.rs) ----

/** The categories a link can carry (ownhealth_ops::shl::SHAREABLE). */
export type ShlCategory = 'read:summary' | 'read:labs' | 'read:records';
/** What a recipient would meet: `paused` while sharing is off on the instance, `revoked` for good. */
export type ShlState = 'active' | 'paused' | 'revoked' | 'expired' | 'locked_out';
/** Why: `sharing_off` (paused); `person`, `locked`, `access_changed` or `replaced` (a new
 *  emergency card ended this one) (revoked). */
export type ShlReason = 'sharing_off' | 'person' | 'locked' | 'access_changed' | 'replaced';

/** One link in GET /profiles/{p}/shl. */
export interface ShlLink {
	id: Uuid;
	ice?: true;
	online?: boolean;
	label: string | null;
	passcode: boolean;
	attempts_left: number | null;
	categories: ShlCategory[];
	lang: Lang;
	created_at: IsoDateTime;
	expires_at: IsoDateTime;
	revoked_at: IsoDateTime | null;
	state: ShlState;
	reason: ShlReason | null;
	/** Manifests served, or direct file reads for an emergency card. */
	opened: number;
	last_access_at: IsoDateTime | null;
}
export interface ShlList {
	items: ShlLink[];
	/** what a new link of this person may carry on the profile; without read:summary, nothing */
	open: ShlCategory[];
}
/** POST /profiles/{p}/shl body. */
export interface ShlCreateIn {
	categories?: ShlCategory[];
	days?: number;
	passcode?: string;
	label?: string;
	lang?: Lang;
}
/** POST /profiles/{p}/shl answer, once: the key exists only in `shlink`. */
export interface ShlCreated {
	link: ShlLink;
	/** shlink:/<base64url payload> */
	shlink: string;
	/** present only when the creator may read sensitive records */
	left_out?: { sensitive: number };
}
/** One answer to a recipient in GET /profiles/{p}/shl/{id}/access, newest first. */
export interface ShlAccess {
	at: IsoDateTime;
	kind: 'manifest' | 'file' | 'passcode_wrong' | 'passcode_missing';
	recipient: string;
	/** the client address (behind a trusted proxy, the one it forwarded) */
	ip: string | null;
	user_agent: string | null;
}
export interface ShlAccessList {
	items: ShlAccess[];
}
/** DELETE /profiles/{p}/shl/{id} answer, the same on a second revoke. */
export interface ShlRevoked {
	id: Uuid;
	revoked: true;
}

// ------------------------------------------------- break-glass (break_glass.rs) ----

/** What a contact may be given (ownhealth_core::break_glass::CATEGORIES): reads only. */
export type BreakGlassCategory =
	| 'read:summary'
	| 'read:labs'
	| 'read:vitals'
	| 'read:wearables'
	| 'read:records'
	| 'read:genome'
	| 'read:documents_text';
export type BreakGlassStatus = 'requested' | 'cancelled' | 'active' | 'expired' | 'revoked';

/** A contact the owner named, in GET /profiles/{p}/break-glass. */
export interface BreakGlassContact {
	user_id: Uuid;
	display_name: string;
	categories: BreakGlassCategory[];
	delay_hours: number;
	created_at: IsoDateTime;
}
/** One emergency request. */
export interface BreakGlassRequest {
	id: Uuid;
	profile_id: Uuid;
	contact: { user_id: Uuid; display_name: string };
	reason: string;
	categories: BreakGlassCategory[];
	status: BreakGlassStatus;
	requested_at: IsoDateTime;
	activates_at: IsoDateTime;
	owner_feed_at: IsoDateTime | null;
	activated_at: IsoDateTime | null;
	expires_at: IsoDateTime | null;
	ended_at: IsoDateTime | null;
	/** the delay has passed, but no owner calendar feed has served the request yet */
	waiting_for_calendar: boolean;
}
/** GET /profiles/{p}/break-glass: the owner's view. */
export interface BreakGlassOwnerView {
	contacts: BreakGlassContact[];
	/** every requested and active request, newest first */
	open_requests: BreakGlassRequest[];
	/** closed requests (cancelled, expired, revoked), newest first, at most 100 */
	requests: BreakGlassRequest[];
	/** whether the caller has a live calendar feed of the profile: naming a contact needs one */
	calendar_feed: boolean;
	defaults: {
		categories: BreakGlassCategory[];
		delay_hours: number;
		min_delay_hours: number;
		max_delay_hours: number;
		allowed: BreakGlassCategory[];
	};
}
/** One profile that named the caller, in GET /break-glass: what they would read, and their last request. */
export interface BreakGlassNamed {
	profile: { id: Uuid; slug: string; display_name: string };
	categories: BreakGlassCategory[];
	delay_hours: number;
	request: BreakGlassRequest | null;
}
/** The PUT /profiles/{p}/break-glass/contacts/{user} body: what a named contact would read, and after how long. */
export interface BreakGlassContactIn {
	categories?: BreakGlassCategory[];
	delay_hours?: number;
}

/** notification_outbox.kind (ownhealth_core::break_glass::OUTBOX_KINDS). */
export type NoticeKind =
	| 'break_glass.request'
	| 'break_glass.cancel'
	| 'break_glass.activate'
	| 'break_glass.use'
	| 'break_glass.expire'
	| 'break_glass.revoke'
	| 'ice.access';
/** One in-app notice, in GET /notifications. */
export interface Notice {
	id: Uuid;
	kind: NoticeKind;
	profile: { id: Uuid; slug: string; display_name: string };
	request_id: Uuid | null;
	/** who did it: the contact who asked or read, the owner who cancelled; null for the app's own steps */
	actor: { user_id: Uuid; display_name: string } | null;
	/** who asked for the request this notice is about */
	contact: { user_id: Uuid; display_name: string } | null;
	created_at: IsoDateTime;
	read_at: IsoDateTime | null;
}
/** The reads through one request, counted over all of them: the list holds only the newest 200 notices. */
export interface NoticeUses {
	request_id: Uuid;
	profile: { id: Uuid; slug: string; display_name: string };
	contact: { user_id: Uuid; display_name: string };
	count: number;
	unread: number;
	last_at: IsoDateTime;
}
/** The opens of one profile's emergency card, counted over all of them (an `ice.access` has no request). */
export interface NoticeIce {
	profile: { id: Uuid; slug: string; display_name: string };
	count: number;
	unread: number;
	last_at: IsoDateTime;
}
/**
 * GET /notifications: the 200 newest notices plus every older unread one other than a read, and the
 * read count of each request that is in the list or has unread reads.
 */
export interface Notices {
	items: Notice[];
	uses: NoticeUses[];
	/** the opens of each profile's emergency card that is in the list or has unread opens */
	ice?: NoticeIce[];
	unread: number;
}
/** GET /break-glass/requests/{id}: one request for the cancel screen, with the profile that holds it. */
export interface BreakGlassOne {
	request: BreakGlassRequest;
	profile: { id: Uuid; slug: string; display_name: string };
}

// v1.0 the US endpoint directory (routes/brands.rs)
/** One vendor's copy of the US endpoint directory (routes/brands.rs). */
export interface BrandFeed {
	vendor: string;
	fetched_at: string | null;
	entries: number;
	stale: boolean;
}
/** The household's US endpoint directory; null before the wizard was first opened. */
export interface BrandDirectory {
	source_id: Uuid;
	enabled: boolean;
	last_run_at: string | null;
	feeds: BrandFeed[];
	stale: boolean;
	ready: boolean;
}
/** A facility whose name holds every word of the query. */
export interface BrandHit {
	name: string;
	endpoint: string;
	state: string | null;
	vendor: string;
}
export interface BrandsOpened {
	created: boolean;
	directory: BrandDirectory | null;
}
/** GET /api/connectors/profiles (slice 19): the vendor profiles of data/connectors/connectors.yaml. */
export type ClientType = 'confidential' | 'public';
export type Rotation = 'none' | 'rotating' | 'single_use' | 'unknown';

export interface VendorProfile {
	key: string;
	name: string;
	kind: string;
	client_type: ClientType;
	servers: string[];
	directory: boolean;
	registration: string;
	scopes: string[];
	refresh: { rotation: Rotation; unused_expiry_days: number | null };
	access_token_seconds: number | null;
	verified_live: boolean;
	sources: string[];
}

export interface ConnectorProfiles {
	redirect_uri: string;
	vendors: VendorProfile[];
}

/** A household's own vendor client (GET/POST /api/connectors/clients); never its secret. */
export interface SavedClient {
	id: string;
	vendor: string;
	issuer: string | null;
	client_id: string;
	confidential: boolean;
	redirect_uri: string;
	created_at: string;
}

export interface BrandsFound {
	directory: BrandDirectory | null;
	results: BrandHit[];
}

/** Current checks are a preview. The original review item stays open. */
export interface ReviewRecheck {
	checks: Check[];
	reasons: string[];
	effective_at: IsoDateTime | null;
	effective_precision: 'exact' | 'date' | 'unspecified';
}
