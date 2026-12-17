// The Cycle page's logic, kept pure for tests/cycle.test.ts.
import type { CycleEntry, CyclePeriod, ImportPlan, PeriodCycle, Precision } from '../../lib/api/cycle.ts';

/** `YYYY-MM-DD` of a calendar date in UTC (the dates here carry no time). */
export function iso(date: Date): string {
	return date.toISOString().slice(0, 10);
}

export function parseIso(value: string): Date {
	return new Date(value + 'T00:00:00Z');
}

export function addDays(value: string, days: number): string {
	const d = parseIso(value);
	d.setUTCDate(d.getUTCDate() + days);
	return iso(d);
}

/** The month that holds `value`, as `YYYY-MM`, and its first and last day. */
export function monthOf(value: string): { month: string; first: string; last: string } {
	const month = value.slice(0, 7);
	const first = month + '-01';
	const next = parseIso(first);
	next.setUTCMonth(next.getUTCMonth() + 1);
	return { month, first, last: addDays(iso(next), -1) };
}

export function shiftMonth(month: string, by: number): string {
	const d = parseIso(month + '-01');
	d.setUTCMonth(d.getUTCMonth() + by);
	return iso(d).slice(0, 7);
}

/**
 * The month shown and the day selected after a month button: the month before or after with its
 * first day selected, or (by 0, "This month") today's month with today selected. The selected day
 * is the calendar's one tab stop, so it must be a day of the month shown.
 */
export function stepMonth(month: string, by: number, today: string): { month: string; selected: string } {
	if (by === 0) return { month: today.slice(0, 7), selected: today };
	const next = shiftMonth(month, by);
	return { month: next, selected: next + '-01' };
}

/** The weeks of a month, Monday first; days outside the month are null. */
export function monthGrid(month: string): (string | null)[][] {
	const { first, last } = monthOf(month);
	const lead = (parseIso(first).getUTCDay() + 6) % 7;
	const days: (string | null)[] = Array.from({ length: lead }, () => null);
	// as many days as the month has, counted from its first: no day after the last is ever computed,
	// so December 9999 ends on its 31st like any other month
	const count = Number(last.slice(8));
	for (let i = 0; i < count; i++) days.push(addDays(first, i));
	while (days.length % 7) days.push(null);
	const weeks: (string | null)[][] = [];
	for (let i = 0; i < days.length; i += 7) weeks.push(days.slice(i, i + 7));
	return weeks;
}

/** A period's days known for certain: both ends known to the day. */
export function exactDays(period: CyclePeriod): [string, string] | null {
	if (period.start_precision !== 'day' || period.end_precision !== 'day' || !period.end_on) return null;
	return [period.start_on, period.end_on];
}

export type DayState = 'logged' | 'period' | 'unknown' | 'future';

/**
 * How one day is known. A day with an entry is logged. A day with no entry inside a period known to
 * the day is "in a period, not logged": the period never stands in for a daily value. Every other
 * past day is unknown: nothing recorded says nothing about bleeding.
 */
export function dayState(day: string, today: string, entries: Map<string, CycleEntry>, periods: CyclePeriod[]): DayState {
	if (entries.has(day)) return 'logged';
	if (day > today) return 'future';
	for (const p of periods) {
		const span = exactDays(p);
		if (span && day >= span[0] && day <= span[1]) return 'period';
	}
	return 'unknown';
}

export function entriesByDay(entries: CycleEntry[]): Map<string, CycleEntry> {
	return new Map(entries.filter((e) => e.lifecycle === 'current').map((e) => [e.date, e]));
}

/** One end of a period, as precise as it is known. */
export function bound(date: string, precision: Precision, locale: string): string {
	const d = parseIso(date);
	if (precision === 'year') return String(d.getUTCFullYear());
	const options: Intl.DateTimeFormatOptions =
		precision === 'month' ? { year: 'numeric', month: 'long', timeZone: 'UTC' } : { dateStyle: 'medium', timeZone: 'UTC' };
	return new Intl.DateTimeFormat(locale, options).format(d);
}

/** The bounds a precision stores: the first day of a month or year for a start, the last day for an end. */
export function storedBound(value: string, precision: Precision, end: boolean): string {
	if (precision === 'day') return value;
	// the year as written, four digits: `0099` stays `0099`, so the bound compares and sends as a date
	const year = value.slice(0, 4);
	if (precision === 'year') return end ? `${year}-12-31` : `${year}-01-01`;
	const { first, last } = monthOf(value.slice(0, 7) + '-01');
	return end ? last : first;
}

/** What the entry form sends: empty fields as null, symptoms in catalogue order. */
export function entryBody(
	date: string,
	form: { flow: string; pain: string; symptoms: Set<string>; note: string },
	catalogue: readonly string[]
) {
	const pain = form.pain.trim() === '' ? null : Number(form.pain);
	return {
		date,
		flow: (form.flow || null) as CycleEntry['flow'],
		pain: pain === null || Number.isNaN(pain) ? null : pain,
		symptoms: catalogue.filter((s) => form.symptoms.has(s)),
		note: form.note.trim() ? form.note.trim() : null
	};
}

export function entryIsEmpty(body: ReturnType<typeof entryBody>): boolean {
	return body.flow === null && body.pain === null && body.symptoms.length === 0 && body.note === null;
}

export function painIsValid(value: string): boolean {
	if (value.trim() === '') return true;
	const n = Number(value);
	return Number.isInteger(n) && n >= 0 && n <= 10;
}

/** The rows a person must decide on, and whether every choice is made. */
export function conflictLines(plan: ImportPlan): number[] {
	return plan.rows.filter((r) => r.action === 'conflict').map((r) => r.line);
}

/** How many rows would write with these choices; 0 means the import changes nothing. */
export function writes(plan: ImportPlan, choices: Record<number, 'keep' | 'replace'>): number {
	return plan.rows.filter(
		(r) => r.action === 'new' || r.action === 'corroborate' || (r.action === 'conflict' && choices[r.line] === 'replace')
	).length;
}

/** The page's words: `t` and `tf` of the i18n module, and the Intl locale. */
export interface Words {
	t: (key: string) => string;
	tf: (key: string, vars: Record<string, string | number>) => string;
	locale: string;
}

const str = (v: unknown): string | null => (typeof v === 'string' && v !== '' ? v : null);

/**
 * Every value of a preview row (what the file says, or the stored record it would replace), in the
 * page's own words: the day, flow, pain, symptoms and note of a day; the bounds of a period as
 * precisely as they are known, and how they are known.
 */
export function rowValues(values: Record<string, unknown> | null, w: Words): string[] {
	if (!values) return [];
	const start = str(values.start_on);
	if (start) {
		const precision = (str(values.start_precision) ?? 'day') as Precision;
		const from = bound(start, precision, w.locale);
		const end = str(values.end_on);
		const endPrecision = str(values.end_precision) as Precision | null;
		const range =
			end && endPrecision ? w.tf('cy_period_range', { start: from, end: bound(end, endPrecision, w.locale) }) : w.tf('cy_period_open', { start: from });
		const basis = str(values.classification);
		return basis ? [range, w.t('cy_basis_' + basis)] : [range];
	}
	const parts: string[] = [];
	const date = str(values.date);
	if (date) parts.push(bound(date, 'day', w.locale));
	const flow = str(values.flow);
	if (flow) parts.push(w.t('cy_flow_' + flow));
	if (typeof values.pain === 'number') parts.push(w.tf('cy_pain_value', { n: values.pain }));
	if (Array.isArray(values.symptoms)) parts.push(...values.symptoms.map((s) => w.t('cy_sym_' + String(s))));
	const note = str(values.note);
	if (note) parts.push(w.tf('cy_note_value', { text: note }));
	return parts;
}

/** A coded refusal of the cycle routes in the page's words, or null when the code has no words. */
export function codedText(code: string, details: Record<string, unknown>, w: Words): string | null {
	if (code === 'period_overlap') {
		const start = str(details.start_on);
		if (!start) return null;
		const from = bound(start, (str(details.start_precision) ?? 'day') as Precision, w.locale);
		const end = str(details.end_on);
		const endPrecision = str(details.end_precision) as Precision | null;
		const range =
			end && endPrecision ? w.tf('cy_period_range', { start: from, end: bound(end, endPrecision, w.locale) }) : w.tf('cy_period_open', { start: from });
		return w.tf('cy_period_overlap_at', { range });
	}
	if (code === 'cycle_document_conflict') {
		if (details.retracted === true) {
			const retractedKey = 'cy_err_cycle_document_conflict_retracted';
			if (w.t(retractedKey) !== retractedKey) return w.t(retractedKey);
		}
		const key = 'cy_err_cycle_document_conflict';
		if (w.t(key) === key) return null;
		const raw = str(details.doc_type) ?? 'other';
		const dtKey = 'i2_dt_' + raw;
		const docType = w.t(dtKey) !== dtKey ? w.t(dtKey) : w.t('i2_dt_other');
		return w.tf(key, { doc_type: docType });
	}
	const key = 'cy_err_' + code;
	if (w.t(key) === key) return null;
	const lines = Array.isArray(details.lines) ? details.lines.join(', ') : '';
	return w.tf(key, {
		kb: Number(details.max_kb ?? 0),
		rows: Number(details.max_rows ?? 0),
		line: Number(details.line ?? 0),
		column: String(details.column ?? ''),
		lines
	});
}

/**
 * Lines whose choices would change one stored record twice: a row set to replace it, together with
 * another row that replaces it or links to it. The server refuses such a confirmation
 * (`one_replacement`); the page says so before.
 */
export function replaceClashes(plan: ImportPlan, choices: Record<number, 'keep' | 'replace'>): number[][] {
	const writers = new Map<string, number[]>();
	const replaced = new Set<number>();
	for (const r of plan.rows) {
		const writes = r.action === 'corroborate' || (r.action === 'conflict' && choices[r.line] === 'replace');
		const id = r.existing?.id;
		if (!writes || typeof id !== 'string') continue;
		if (r.action === 'conflict') replaced.add(r.line);
		writers.set(id, [...(writers.get(id) ?? []), r.line]);
	}
	return [...writers.values()].filter((lines) => lines.length > 1 && lines.some((l) => replaced.has(l)));
}

/** Days between consecutive period starts up to `asOf`, newest first; over 90 days is a gap, not a cycle. */
export function periodCycles(periods: CyclePeriod[], asOf?: string): PeriodCycle[] {
	const current = periods
		.filter((p) => p.lifecycle === 'current' && (!asOf || p.start_on <= asOf))
		.sort((a, b) => a.start_on.localeCompare(b.start_on));
	const out: PeriodCycle[] = [];
	for (let i = 1; i < current.length; i++) {
		const [a, b] = [current[i - 1], current[i]];
		const length_days = Math.round((parseIso(b.start_on).getTime() - parseIso(a.start_on).getTime()) / 86_400_000);
		out.push({
			start_on: a.start_on,
			start_precision: a.start_precision,
			next_start_on: b.start_on,
			length_days,
			uncertain: a.start_precision !== 'day' || b.start_precision !== 'day',
			gap: length_days > 90
		});
	}
	return out.reverse();
}

/** An editor, by the id it was opened with. */
export type Opened = { id: number };

/** The open editor after the one opened as `id` finished: closed if it is still that one, else kept. */
export function closeIfCurrent<T extends Opened>(editor: T | null, id: number): T | null {
	return editor?.id === id ? null : editor;
}

/** What the page shows: a profile, and on it a month or a selected day. */
export type View = Record<string, string | undefined>;

/** Two views show the same thing: every part one of them names has the same value in the other. */
export function sameView(a: View, b: View): boolean {
	const keys = new Set([...Object.keys(a), ...Object.keys(b)]);
	return [...keys].every((k) => a[k] === b[k]);
}

/** An async action's place: the view it started on, and its number on its line of actions. */
export type ViewKey<V extends View = View> = { view: V; seq: number };

/**
 * One line of async actions on the page: the month loads, the saves of the day editor, the imports.
 * An action begins with the view the page shows then, and its result may change the page only while
 * the guard still holds its key: no newer action began on the line, and the page shows that view.
 * A result that arrives after the person moved on (another day, month or profile) or after a newer
 * action began is dropped, so it never lands on a view it was not asked for.
 */
export class ViewGuard<V extends View> {
	#seq = 0;
	#last: { key: ViewKey<V>; done: Promise<unknown> } | null = null;
	#waiters = new Set<() => void>();
	readonly #view: () => V;

	constructor(view: () => V) {
		this.#view = view;
	}

	/** A new action on the line, on the view shown now; every earlier one on the line stops holding. */
	begin(): ViewKey<V> {
		return { view: this.#view(), seq: ++this.#seq };
	}

	/** No newer action began on the line. */
	latest(key: ViewKey<V>): boolean {
		return key.seq === this.#seq;
	}

	/** The result of the action with this key may still change the page. */
	holds(key: ViewKey<V>): boolean {
		return this.latest(key) && sameView(key.view, this.#view());
	}

	/** Begins an action and remembers it as the line's latest, for `settled`. */
	run<T>(action: (key: ViewKey<V>) => Promise<T>): Promise<T> {
		const key = this.begin();
		const done = action(key);
		this.#last = { key, done };
		for (const wake of this.#waiters) wake();
		this.#waiters.clear();
		return done;
	}

	/**
	 * The key of the line's latest `run` once it has settled, immediately following any newer `run`
	 * without waiting for an obsolete request to settle, and continuing to wait while the latest
	 * replacement is still pending; null when nothing ran. Its outcome is the one the page shows now.
	 */
	async settled(): Promise<ViewKey<V> | null> {
		for (;;) {
			const last = this.#last;
			if (!last) return null;
			let wake: (() => void) | undefined;
			const replaced = new Promise<void>((resolve) => {
				wake = resolve;
				this.#waiters.add(resolve);
			});
			try {
				await Promise.race([last.done.catch(() => undefined), replaced]);
			} finally {
				if (wake) this.#waiters.delete(wake);
			}
			if (last === this.#last) return last.key;
		}
	}
}
