// The unit decision that repeats on many rows of one report: the same printed unit that OwnHealth cannot read.
// A person says once what the lab meant, looks at every row, and accepts the values in a second step. Pure helpers
// for Import & review; tests/decision_groups.test.ts runs them under node.
//
// The dates have their own question for the whole document (date_order.ts, date_problems.ts), so they are not here.

import type { ReviewItem } from '../api/types.ts';
import { shownDay } from './date_order.ts';
import { interrupted } from './draft.ts';
import { sameNumber } from './format.ts';
import { rowGrounding } from './inbox.ts';

/** The reasons that hold a row for its unit (HELD_FOR_UNIT in the server's archive route names the same two). */
export const UNIT_REASONS: readonly string[] = ['unit_dimension_mismatch', 'unit_unconvertible'];

/** Below two rows there is nothing to share: the row has its own Edit. */
const MIN_ROWS = 2;

type Row = Pick<ReviewItem, 'id' | 'kind' | 'status' | 'document_id' | 'reasons' | 'row_conf' | 'payload'>;
type Obs = Record<string, string | number | null | undefined>;
type Check = { ok?: boolean; reason?: string | null };

/** A row that shares the printed unit but needs its own decision, and why, as dictionary keys. */
export interface GroupException<T> {
	row: T;
	why: string[];
}

export interface DecisionGroup<T> {
	key: string;
	/** The unit exactly as the report prints it. */
	printed: string;
	/** The rows that wait only for this unit. */
	rows: T[];
	/** The rows with the same unit that stay out and pending. */
	exceptions: GroupException<T>[];
}

const observation = (row: Pick<Row, 'payload'>) => (row.payload.observation ?? {}) as Obs;
const text = (v: unknown) => (v == null ? '' : String(v).trim());

/** The text of a cell as the page has it, else the printed text the row holds. */
function printedText(row: Pick<Row, 'payload'>, cell: 'value' | 'unit'): string {
	const cells = row.payload.cells as Record<string, { text?: unknown } | undefined> | undefined;
	return text(cells?.[cell]?.text) || text(observation(row)[`printed_${cell}`]);
}

/** What the preview shows of a row as printed. */
export function printedRow(row: Pick<Row, 'payload'>): { name: string; value: string; range: string } {
	const o = observation(row);
	return {
		name: text(o.printed_name),
		value: [printedText(row, 'value'), printedText(row, 'unit')].filter(Boolean).join(' '),
		range: text(o.printed_ref_range)
	};
}

/** What tells a row from the others of its report: two rows can have the same name. */
export function rowLabel(row: Pick<Row, 'payload'>): string {
	const { name, value } = printedRow(row);
	return [name, value, shownDay(row.payload)].filter(Boolean).join(' · ');
}

/** The value with the unit that is asked for. The number is the one that was read, which can differ from the printed text. */
export function becomes(row: Pick<Row, 'payload'>, unit: string): string {
	const o = observation(row);
	const cmp = text(o.value_cmp);
	const value = !cmp && sameNumber(text(o.printed_value), o.value_num) ? text(o.printed_value) : `${cmp}${text(o.value_num)}`;
	return `${value} ${unit}`.trim();
}

const testOf = (row: Pick<Row, 'payload'>) => text(observation(row).alias_group) || text(observation(row).printed_name).toLowerCase();

/**
 * A time as the server writes it: RFC 3339 with `Z` or an offset with a colon, and no second 60. The server has the same
 * pattern (`TIME` in routes/review_page.rs). Each side's own parser takes more than that, and not the same.
 */
const TIME = /^[0-9]{4}-[0-9]{2}-[0-9]{2}T([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9](\.[0-9]+)?(Z|[+-]([01][0-9]|2[0-3]):[0-5][0-9])$/;

/** In milliseconds. NaN for a text that is no such time, or for a day that no month has: `Date.parse` takes 30 February as 2 March. */
function instant(at: string): number {
	const day = Date.parse(at.slice(0, 10));
	return TIME.test(at) && !Number.isNaN(day) && at.startsWith(new Date(day).toISOString().slice(0, 10)) ? Date.parse(at) : NaN;
}

/** Whether two rows are for the same time: the same instant however it is written, or the same day where one has only a day. */
function sameTime(a: Pick<Row, 'payload'>, b: Pick<Row, 'payload'>): boolean {
	const [x, y] = [a, b].map((r) => text(observation(r).effective_at));
	const onlyDay = (r: Pick<Row, 'payload'>, at: string) => r.payload.effective_precision === 'date' || /^\d{4}-\d{2}-\d{2}$/.test(at);
	if (onlyDay(a, x) || onlyDay(b, y)) return shownDay(a.payload) === shownDay(b.payload);
	return x === y || instant(x) === instant(y);
}

/**
 * Two open rows with the same test and time cannot both be right without a look. The server asks the same of a row that
 * a group sends (`same_result` in routes/review_page.rs), and fixtures/same-result.json holds both to one rule.
 */
export const sameResult = (a: Pick<Row, 'document_id' | 'payload'>, b: Pick<Row, 'document_id' | 'payload'>) => a.document_id === b.document_id && testOf(a) === testOf(b) && sameTime(a, b);

/**
 * Why a row needs its own decision, as dictionary keys; empty when only its unit waits. While a unit cannot be read, the
 * server cannot compare the value, so two rows of the report for the same test and time carry no conflict: `twice` says so.
 */
function ownDecision(row: Row, minRowConf: number, twice: boolean, dateWaits: boolean): string[] {
	const why = new Set<string>();
	for (const r of row.reasons) if (!UNIT_REASONS.includes(r)) why.add(`i2_reason_${r}`);
	for (const c of (row.payload.checks ?? []) as Check[])
		if (c.ok === false && !UNIT_REASONS.includes(c.reason ?? '')) why.add(`i2_reason_${c.reason ?? 'other'}`);
	const grounding = rowGrounding(row);
	if (grounding === 'ungrounded') why.add('i2_reason_not_grounded');
	if (grounding === 'no_word_layer') {
		why.delete('i2_reason_ungrounded_no_word_layer');
		why.add('fu_no_word_layer');
	}
	const o = observation(row);
	if (!text(o.printed_value) || !text(o.value_num)) why.add('gd_grp_why_value');
	if (!((row.row_conf ?? 0) >= minRowConf)) why.add('gd_grp_why_conf');
	if (twice) why.add('gd_grp_why_twice');
	if (dateWaits) why.add('gd_grp_why_date');
	return [...why];
}

/** Whether a row can share a decision: an open row that was read from a page and is decided in this list. */
const canShare = (r: Row): boolean =>
	r.kind === 'candidate_row' && r.status === 'open' && !!r.document_id && !r.payload.archive_pdf && (r.payload.src as { kind?: string } | undefined)?.kind !== 'fhir_import';

/**
 * The unit decisions that repeat in `rows`: at least two rows of one report that wait only for the same printed unit.
 * `minRowConf` is the confidence that the bulk accept of the page asks for. `dateWaits` says whether the date of a row
 * still waits for the date order. A row from a FHIR file has no printed text, and an archive row has its own preview.
 *
 * `rows` has to hold every open item of the report, or a second row for the same test and time goes unseen. A changed
 * value (`amended_report`) counts as such a second row, and is itself in no group: it replaces a saved result.
 */
export function decisionGroups<T extends Row>(rows: readonly T[], minRowConf: number, dateWaits: (id: string) => boolean = () => false): DecisionGroup<T>[] {
	const open = rows.filter(canShare);
	const results = rows.filter((r) => r.status === 'open' && (r.kind === 'candidate_row' || r.kind === 'amended_report'));
	const groups = new Map<string, DecisionGroup<T>>();
	for (const row of open) {
		const printed = printedText(row, 'unit');
		if (!printed || !row.reasons.some((r) => UNIT_REASONS.includes(r))) continue;
		const key = JSON.stringify([row.document_id, printed, text(observation(row).printed_unit)]);
		const group = groups.get(key) ?? { key, printed, rows: [], exceptions: [] };
		groups.set(key, group);
		const why = ownDecision(row, minRowConf, results.some((r) => r.id !== row.id && sameResult(r, row)), dateWaits(row.id));
		if (why.length) group.exceptions.push({ row, why });
		else group.rows.push(row);
	}
	return [...groups.values()].filter((g) => g.rows.length >= MIN_ROWS);
}

/** Whether a row is held for its unit, so that it could share the decision with others. */
export const heldForUnit = (rows: readonly Row[]): boolean => rows.some((r) => canShare(r) && r.reasons.some((x) => UNIT_REASONS.includes(x)));

/**
 * What a person saw of a row when they confirmed the unit: all of it, as the preview shows its cells, its date and its
 * checks. Any difference later means that they look again.
 */
export function rowSeen(row: Row): string {
	return JSON.stringify([row.kind, row.status, row.document_id, [...row.reasons].sort(), row.row_conf, row.payload]);
}

/** A confirmed reading of a printed unit. It lives in the memory of the page only: the server stores a unit with a result. */
export interface ConfirmedUnit {
	unit: string;
	/** Each confirmed row, by id, as it was then ({@link rowSeen}). */
	seen: Record<string, string>;
}

export function confirmUnit(unit: string, rows: readonly Row[]): ConfirmedUnit {
	return { unit: unit.trim(), seen: Object.fromEntries(rows.map((r) => [r.id, rowSeen(r)])) };
}

/** Whether the confirmation still covers this unit and every one of these rows as they are now. */
export function stillConfirmed(confirmed: ConfirmedUnit | undefined, unit: string, rows: readonly Row[]): boolean {
	return !!confirmed && rows.length > 0 && confirmed.unit === unit.trim() && rows.every((r) => confirmed.seen[r.id] === rowSeen(r));
}

/**
 * The ids that the other accepts of the page leave alone: every row with a unit that is confirmed now, also the ones
 * that stay out. Those accepts send no confirmed unit, so they would store the row as it was read.
 */
export function rowsOnHold<T extends Row>(groups: readonly DecisionGroup<T>[], isConfirmed: (g: DecisionGroup<T>) => boolean): string[] {
	return groups.filter(isConfirmed).flatMap((g) => [...g.rows, ...g.exceptions.map((x) => x.row)].map((r) => r.id));
}

/** How many open items of a report are read before an accept: the most that the server gives in one answer. */
export const OPEN_LIMIT = 500;

/**
 * What happened to one row. `changed`, `left`, `gone` and `partial`: not sent, as its content is another one now, it is
 * no longer in the group, it is not among the open items, or the report has more of them than one answer holds.
 * `changed` is also the server's own refusal of another card, kind or day, and `left` its refusal of a row that is not alone any more. `apart`: the server took other rows of the
 * request and not this one, and gives no reason. `refused`: the server said no. `unknown`: no clear answer came, so the
 * row may be accepted. `unsent`: the run was over before this row.
 */
export interface RowOutcome {
	id: string;
	/** {@link rowLabel}. Empty for an accepted row that the page never loaded: it counts, and no line names it. */
	name: string;
	result: 'accepted' | 'changed' | 'left' | 'gone' | 'partial' | 'apart' | 'refused' | 'unknown' | 'unsent';
	error?: unknown;
}

const status = (e: unknown) => (e as { status?: unknown } | null)?.status;
const said = (row: Row, result: RowOutcome['result'], error?: unknown): RowOutcome => ({ id: row.id, name: rowLabel(row), result, error });
/** What a failed request means for its row. A session that ended (401) took nothing. */
const failed = (row: Row, error: unknown) => (status(error) === 401 ? said(row, 'unsent') : said(row, interrupted(error) ? 'unknown' : 'refused', error));

/** The refusals of the server that say what became of the row, by their code. */
const REFUSED: Record<string, RowOutcome['result'] | undefined> = { review_item_changed: 'changed', row_not_alone: 'left' };

/** What a run says of its rows before its first request. */
export const notSent = (rows: readonly Row[]): RowOutcome[] => rows.map((r) => said(r, 'unsent'));
/** The one outcome of every row of a run that broke off: `told` has those that it came to, `start` the others ({@link notSent}). */
export const everyRow = (start: readonly RowOutcome[], told: readonly RowOutcome[]): RowOutcome[] => start.map((o) => told.find((x) => x.id === o.id) ?? o);

/**
 * Accept rows one by one and say what became of each. A failure of one row neither stops nor hides the others. The run
 * is over when `live` says no, and when the session ended (401): the rows after that are not sent. `keptBack` names a
 * row that is not sent, by its outcome. Nothing is sent a second time. `told` takes each outcome as it comes, and
 * `unknown` while the request of a row runs: when an error of the page breaks the run off, it says how far that came.
 */
export async function acceptRows<T extends Row>(
	rows: readonly T[],
	send: (row: T) => Promise<unknown>,
	live: () => boolean,
	keptBack: (row: T) => RowOutcome['result'] | null = () => null,
	told: RowOutcome[] = []
): Promise<RowOutcome[]> {
	let ended = false;
	for (const row of rows) {
		const why = ended || !live() ? 'unsent' : keptBack(row);
		if (why) {
			told.push(said(row, why));
			continue;
		}
		const at = told.push(said(row, 'unknown')) - 1;
		try {
			await send(row);
			told[at] = said(row, 'accepted');
		} catch (error) {
			ended = status(error) === 401;
			const refused = REFUSED[String((error as { code?: unknown } | null)?.code)];
			told[at] = refused ? said(row, refused) : failed(row, error);
		}
	}
	return told;
}

/**
 * Accept the rows that pass every check, in one request that the server takes or refuses as a whole. It answers with the
 * ids it accepted, and each of them counts, also one that the page never loaded. Only `rows`, the ones on the page, are
 * named: a row that the server left out has no reason.
 */
export async function acceptReadyRows(rows: readonly Row[], send: () => Promise<{ accepted: string[] }>): Promise<RowOutcome[]> {
	try {
		const taken = new Set((await send()).accepted);
		const here = new Set(rows.map((r) => r.id));
		const unseen = [...taken].filter((id) => !here.has(id));
		return [...rows.map((r) => said(r, taken.has(r.id) ? 'accepted' : 'apart')), ...unseen.map((id): RowOutcome => ({ id, name: '', result: 'accepted' }))];
	} catch (error) {
		return rows.map((r) => failed(r, error));
	}
}

/**
 * Accept the confirmed rows one by one with the confirmed unit. `open` reads the open items of the report once, up to
 * {@link OPEN_LIMIT}, and `groups` builds the groups from them again: only a confirmed row that is in one, with the same
 * content, is sent, and no other row ever is. After that the server compares the card, the kind, the day and the open
 * state of each row, and that no other open row is for its test and time. The rest is as in {@link acceptRows}: `live` says no when the group of the rows is gone.
 */
export async function acceptConfirmed<T extends Row>(
	rows: readonly T[],
	confirmed: ConfirmedUnit,
	api: {
		open: () => Promise<T[]>;
		groups: (rows: readonly T[]) => DecisionGroup<T>[];
		accept: (row: T, edits: Record<string, unknown>, saw: string, day: string | null) => Promise<unknown>;
	},
	live: () => boolean,
	told?: RowOutcome[]
): Promise<RowOutcome[]> {
	let now: T[];
	try {
		now = await api.open();
	} catch (error) {
		return rows.map((r) => (status(error) === 401 || !live() ? said(r, 'unsent') : said(r, 'refused', error)));
	}
	if (now.length >= OPEN_LIMIT) return rows.map((r) => said(r, live() ? 'partial' : 'unsent'));
	const open = new Map(now.map((r) => [r.id, r]));
	const grouped = new Set(api.groups(now).flatMap((g) => g.rows.map((r) => r.id)));
	const keptBack = (row: T) => {
		const found = open.get(row.id);
		if (!found) return 'gone';
		if (rowSeen(found) !== confirmed.seen[row.id]) return 'changed';
		return grouped.has(row.id) ? null : 'left';
	};
	return acceptRows(rows, (row) => api.accept(row, { unit_ucum: confirmed.unit }, row.kind, shownDay(row.payload)), live, keptBack, told);
}
