import type { DrugIdentity, Lifecycle } from '#lib/api/types';

/** The parts of a medication RecordOut these helpers read. */
export interface MedRecord {
	id: string;
	title: string;
	detail: Record<string, unknown>;
	status: Lifecycle;
	status_reason: string | null;
	supersedes: string | null;
	recorded_at: string;
	drug_identity?: DrugIdentity | null;
}

const str = (v: unknown): string | null => (typeof v === 'string' && v.trim() ? v : null);

/** What identifies a medicine: the server's answer, and the words on the record. */
export type Identified = Pick<MedRecord, 'title' | 'detail' | 'drug_identity'>;

/**
 * The drug to ask about for a medicine, the one rule for every screen: the drug the server says the record
 * is (its saved code first), else its ingredient, its name or its title when the drug table knows none of them.
 */
export function drugOf(r: Identified): string {
	return (str(r.drug_identity?.drug) ?? str(r.detail.ingredient) ?? str(r.detail.name) ?? r.title).trim();
}

/** The two drugs of a record whose saved code and words differ (the checks use the code), else null. */
export function conflictOf(r: Identified): DrugIdentity['conflict'] {
	return r.drug_identity?.conflict ?? null;
}

/**
 * The drug a medicine is checked as when no word of its record says it: only its code names that drug. A
 * brand says nothing to a reader who does not know it, and a code can be wrong, so the row shows it. Null
 * when the ingredient or the name has the drug, when the words were what named it, and for a conflict.
 */
export function onlyByCode(r: Identified): string | null {
	const id = r.drug_identity;
	if (!id || id.conflict || !str(r.detail.code)) return null;
	const words = [r.detail.ingredient, r.detail.name].map((w) => (str(w) ?? '').toLowerCase());
	return words.some((w) => w.includes(id.drug.toLowerCase())) ? null : id.drug;
}

/** The name a medicine is shown under: a brand or a combination keeps its own, whatever drug it is. */
const nameOf = (r: Identified): string => str(r.detail.name) ?? r.title;

/** The name of a History version when it is not its group's title, so the row can show it; else null. */
export function otherName(r: Identified, title: string): string | null {
	const name = nameOf(r);
	return name.trim().toLowerCase() === title.trim().toLowerCase() ? null : name;
}

type MedicationState = 'active' | 'stopped' | 'on_hold' | 'later' | 'superseded' | 'retracted';

/**
 * The displayed status of one medication version on a UTC day (YYYY-MM-DD). A live course is current
 * between its start and stop as in the server's active_medications. A kept supplement pauses after a stop.
 */
export function medicationState(r: MedRecord, today: string): MedicationState {
	if (r.status === 'superseded' || r.status === 'retracted') return r.status;
	const started = str(r.detail.started);
	const stopped = str(r.detail.stopped);
	const status = str(r.detail.med_status) ?? 'active';
	if (status === 'on_hold') return 'on_hold';
	if (started && started > today) return 'later';
	const beforeStop = !stopped || today < stopped;
	const hasCourseDates = started !== null && stopped !== null;
	if (beforeStop && (status === 'active' || hasCourseDates)) return 'active';
	return r.detail.kind === 'supplement' && decisionOf(r.detail) === 'keep' ? 'on_hold' : 'stopped';
}

export interface MedGroup<T extends MedRecord = MedRecord> {
	key: string;
	title: string;
	current: boolean;
	/**
	 * Why a medicine not taken today is not current, from its newest live version: stopped, on hold, starts
	 * later, or retracted when no version is live. Null when current, or when every version was replaced by
	 * one that is not in the list.
	 */
	state: Exclude<MedicationState, 'active' | 'superseded'> | null;
	/** Newest course first; corrected and retracted versions sit with their medicine. */
	entries: T[];
}

/**
 * Every version of every medicine, one group per drug (`drugOf`): current medicines first. A replaced
 * version goes where its newest correction goes, so a corrected name or code never splits a medicine. A
 * record whose code and words name different drugs joins the group of neither: it is grouped by that pair.
 */
export function historyGroups<T extends MedRecord>(records: T[], today: string): MedGroup<T>[] {
	const correction = new Map<string, T>();
	for (const r of records) if (r.supersedes) correction.set(r.supersedes, r);
	const newest = (r: T): T => {
		const seen = new Set<string>();
		for (let next: T | undefined = r; next && !seen.has(next.id); next = correction.get(next.id)) {
			seen.add(next.id);
			r = next;
		}
		return r;
	};
	const byKey = new Map<string, T[]>();
	for (const r of records) {
		const last = newest(r);
		const conflict = conflictOf(last);
		const key = conflict ? `conflict:${conflict.code_drug}|${conflict.text_drug}` : drugOf(last).toLowerCase();
		byKey.set(key, [...(byKey.get(key) ?? []), r]);
	}
	const since = (r: MedRecord) => str(r.detail.started) ?? '';
	const groups: MedGroup<T>[] = [...byKey].map(([key, rows]) => {
		const entries = [...rows].sort((a, b) => since(b).localeCompare(since(a)) || b.recorded_at.localeCompare(a.recorded_at));
		const states = entries.map((e) => medicationState(e, today));
		const state = states.includes('active')
			? 'active'
			: states.find((s) => s !== 'superseded' && s !== 'retracted') ?? (states.includes('retracted') ? 'retracted' : null);
		// never the name of a version that was corrected or retracted, while another one stands
		const named = entries.find((e) => e.status !== 'superseded' && e.status !== 'retracted') ?? entries[0];
		return { key, title: nameOf(named), current: state === 'active', state: state === 'active' ? null : state, entries };
	});
	return groups.sort((a, b) => Number(b.current) - Number(a.current) || since(b.entries[0]).localeCompare(since(a.entries[0])) || a.title.localeCompare(b.title));
}

/**
 * The dates of one version as the History card prints them: its start (null when nobody knows it) and its
 * end: the stop date, 'ongoing', or 'unknown' for a stopped or paused course with no end date. A replaced version's
 * end is the version that replaced it, so it has none (null).
 */
export function courseDates(r: MedRecord): { start: string | null; end: string | 'ongoing' | 'unknown' | null } {
	const start = str(r.detail.started);
	if (r.status === 'superseded' || r.status === 'retracted') return { start, end: null };
	const stopped = str(r.detail.stopped);
	const status = str(r.detail.med_status);
	return { start, end: stopped ?? (status === 'stopped' || status === 'on_hold' ? 'unknown' : 'ongoing') };
}

const SYSTEMS: Record<string, string> = {
	rxnorm: 'RxNorm',
	'http://www.nlm.nih.gov/research/umls/rxnorm': 'RxNorm',
	'urn:oid:2.16.840.1.113883.6.88': 'RxNorm',
	atc: 'ATC',
	'http://www.whocc.no/atc': 'ATC',
	'urn:oid:2.16.840.1.113883.6.73': 'ATC',
	snomed: 'SNOMED',
	'http://snomed.info/sct': 'SNOMED',
	'urn:oid:2.16.840.1.113883.6.96': 'SNOMED',
	ndc: 'NDC',
	'http://hl7.org/fhir/sid/ndc': 'NDC',
	'urn:oid:2.16.840.1.113883.6.69': 'NDC'
};
// One name per system, so a code sent under a short name, its URL or its OID shows once
const FULL: Record<string, string> = {
	rxnorm: 'http://www.nlm.nih.gov/research/umls/rxnorm',
	'urn:oid:2.16.840.1.113883.6.88': 'http://www.nlm.nih.gov/research/umls/rxnorm',
	atc: 'http://www.whocc.no/atc',
	'urn:oid:2.16.840.1.113883.6.73': 'http://www.whocc.no/atc',
	snomed: 'http://snomed.info/sct',
	'urn:oid:2.16.840.1.113883.6.96': 'http://snomed.info/sct',
	ndc: 'http://hl7.org/fhir/sid/ndc',
	'urn:oid:2.16.840.1.113883.6.69': 'http://hl7.org/fhir/sid/ndc'
};

/**
 * A short name for a code system: ours, else the host of its URL, else the system as sent (an
 * unknown `urn:oid:` has no host, so it shows in full rather than as an empty name).
 */
function systemLabel(system: string | null): string {
	if (!system) return '';
	const known = SYSTEMS[system.toLowerCase()];
	if (known) return known;
	try {
		return new URL(system).hostname.replace(/^www\./, '') || system;
	} catch {
		return system;
	}
}

export interface CodeChip {
	/** The system and the code: unique in a list, where two systems may send the same code. */
	key: string;
	label: string;
	code: string;
	display: string | null;
	system: string | null;
}

/** The primary code first, then every other code the source sent, each once. */
export function codeChips(detail: Record<string, unknown>): CodeChip[] {
	const out: CodeChip[] = [];
	const seen = new Set<string>();
	const add = (system: string | null, code: string | null, display: string | null) => {
		if (!code) return;
		const lower = system?.toLowerCase() ?? '';
		const full = FULL[lower] ?? (Object.hasOwn(SYSTEMS, lower) ? lower : system ?? '');
		const k = `${full}|${code}`;
		if (seen.has(k)) return;
		seen.add(k);
		out.push({ key: k, label: systemLabel(system), code, display, system });
	};
	add(str(detail.code_system), str(detail.code), null);
	if (Array.isArray(detail.codes)) {
		for (const c of detail.codes as Record<string, unknown>[]) add(str(c?.system), str(c?.code), str(c?.display));
	}
	return out;
}

/**
 * The reason a version was replaced, split for translation. The server writes an agent's accepted
 * proposal as `agent proposal <start|stop|change>` with an optional `: <reason>`; any other text is
 * the person's own correction note and is shown as written.
 */
export function replacedReason(reason: string | null): { action: 'start' | 'stop' | 'change' | null; text: string | null } {
	const m = /^agent proposal (start|stop|change)(?:: ([\s\S]*))?$/.exec(reason ?? '');
	if (m) return { action: m[1] as 'start' | 'stop' | 'change', text: str(m[2]) };
	return { action: null, text: str(reason) };
}

/**
 * The drug-check answers asked for one profile, keyed by the drug name the check resolves. A null view
 * is a check that failed; a name in `missing` is one the drug table does not know. `cpic` is the date
 * of the CPIC data the answers name, when one did.
 */
export interface PgxViews<V> {
	slug: string;
	views: Record<string, V | null>;
	missing?: string[];
	cpic?: string | null;
}

/**
 * What the gene check says about one current row, so no row is ever left blank: `checked` (an answer
 * came back with a finding for at least one of the drug's CPIC genes, or CPIC names no gene for it; the
 * genes without one are `uncalledGenes`), `nocall` (CPIC names
 * genes for the drug but the genome has no call for any of them: not assessed), `withheld` (the genome
 * was not shared with this reader: not assessed), `missing` (no CPIC entry: not assessed), `failed` (the
 * check did not run), `supplement` (supplements are not in CPIC: not assessed), or `pending` while the
 * answers load. A check that found nothing is never shown the same as a check that did not run.
 */
export type GeneCheck = 'checked' | 'nocall' | 'withheld' | 'missing' | 'failed' | 'supplement' | 'pending';
/** The parts of a drug-check answer that say what the gene check covered. */
export interface GeneCheckAnswer {
	pgx?: { gene: string }[];
	drug?: { genes?: string[] };
	withheld?: { by_scope?: string[] };
}
export function geneCheck<V extends GeneCheckAnswer>(cache: PgxViews<V> | null, slug: string | undefined, drug: string, kind: unknown): GeneCheck {
	if (kind === 'supplement') return 'supplement';
	if (!cache || cache.slug !== slug) return 'pending';
	if (cache.missing?.includes(drug)) return 'missing';
	if (!(drug in cache.views)) return 'pending';
	const v = cache.views[drug];
	if (!v) return 'failed';
	if (v.withheld?.by_scope?.includes('genome')) return 'withheld';
	if (v.drug?.genes?.length && !v.pgx?.length) return 'nocall';
	return 'checked';
}

/**
 * The genes CPIC names for a drug that the genome has no result for, when it has one for another: with TPMT
 * called and NUDT15 not, azathioprine is only partly checked, so its row names NUDT15 as not assessed.
 * Empty when no gene has a result (the whole check is `nocall`) or the genome was withheld.
 */
export function uncalledGenes(v: GeneCheckAnswer | null): string[] {
	if (!v?.pgx?.length || v.withheld?.by_scope?.includes('genome')) return [];
	const called = new Set(v.pgx.map((x) => x.gene));
	return (v.drug?.genes ?? []).filter((g) => !called.has(g));
}

/**
 * Whether a CPIC or DPWG guidance row speaks about `gene`. A recommendation over several genes names
 * each one in `applies_to`, joined by "; " ("ABCG2 No Result; SLCO1B1 Decreased Function (genotype)"),
 * so the row belongs on the card of every gene it names, not only the first.
 */
export function appliesToGene(appliesTo: string, gene: string): boolean {
	return appliesTo.split('; ').some((part) => part.startsWith(`${gene} `));
}

/**
 * Whether a guidance row belongs on the card of one result. When genome files disagree on a gene, the row
 * names in `results` the source of the result it rests on, and the card of the other result leaves it out.
 */
export function speaksOf(row: { applies_to: string; results?: Record<string, string | null> }, result: { gene: string; src: string }): boolean {
	const own = row.results?.[result.gene];
	return appliesToGene(row.applies_to, result.gene) && (!own || own === result.src);
}

/**
 * The drug-check answer behind a current row's PGx badges: only from answers asked for this profile, and
 * never for a supplement (supplements are not in CPIC). Answers left from another profile show nothing.
 */
export function pgxFor<V>(cache: PgxViews<V> | null, slug: string | undefined, drug: string, kind: unknown): V | null {
	if (!cache || cache.slug !== slug || kind === 'supplement') return null;
	return cache.views[drug] ?? null;
}

/** The decisions a person can record on a supplement: their own choice, never advice. */
export const DECISIONS = ['keep', 'stop', 'do_not_repurchase'] as const;
export type Decision = (typeof DECISIONS)[number];

/**
 * The `status_reason` of a version replaced by a new decision. It is a code, never shown as written:
 * the screen says it in the reader's language.
 */
export const DECISION_RECORDED = 'decision recorded';

/**
 * What the "no longer taken" form adds to a supplement for its "not buying it again" box, given the stored
 * version: ticked, the same decision the Supplements card records, dated the day it is saved, with its
 * optional reason. A stored "not buying it again" left as it was is not sent again, so it keeps its own
 * day; unticked, it becomes "stop" from today. On a medicine, or unticked with no such decision stored, it
 * adds nothing, so the decision already stored stays as it was.
 */
export function stopDecision(stored: Record<string, unknown>, noRebuy: boolean, why: string, today: string): Record<string, unknown> {
	if (stored.kind !== 'supplement') return {};
	const had = decisionOf(stored) === 'do_not_repurchase';
	const reason = why.trim() || null;
	if (!noRebuy) return had ? { decision: 'stop' satisfies Decision, decision_reason: null, decision_on: today } : {};
	if (had && (decisionReasonOf(stored)?.trim() || null) === reason) return {};
	return { decision: 'do_not_repurchase' satisfies Decision, decision_reason: reason, decision_on: today };
}

/** The "not buying it again" box and reason as the stop form opens them: what the stored version says. */
export function stopPrefill(stored: Record<string, unknown>): { noRebuy: boolean; why: string } {
	const had = stored.kind === 'supplement' && decisionOf(stored) === 'do_not_repurchase';
	return { noRebuy: had, why: had ? (decisionReasonOf(stored) ?? '') : '' };
}

/** The decision a version carries, or null when none was recorded (or the value is not one we know). */
export function decisionOf(detail: Record<string, unknown>): Decision | null {
	const d = detail.decision;
	return DECISIONS.includes(d as Decision) ? (d as Decision) : null;
}

/** The reason the person gave for their decision. Reads mark it as untrusted text; an older plain string still reads. */
export function decisionReasonOf(detail: Record<string, unknown>): string | null {
	const r = detail.decision_reason;
	const text = typeof r === 'string' ? r : r && typeof r === 'object' && typeof (r as { text?: unknown }).text === 'string' ? (r as { text: string }).text : null;
	return text?.trim() ? text : null;
}

/** Every supplement's live version, taken or not: the ones taken today first, then by name. */
export function supplementRows<T extends MedRecord>(records: T[], today: string): T[] {
	return records
		.filter((r) => (r.status === 'current' || r.status === 'provisional') && r.detail.kind === 'supplement')
		.sort((a, b) => Number(medicationState(b, today) === 'active') - Number(medicationState(a, today) === 'active') || a.title.localeCompare(b.title));
}
