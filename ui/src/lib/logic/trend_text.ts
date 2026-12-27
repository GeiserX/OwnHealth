// The biomarker chart in words: its accessible name, the name of each point, the sentences under it and
// the words of its table all come from here, so they cannot say different things. It states what is
// recorded. The status is the server's word (or the lab's own flag), never computed here, and no
// sentence says whether a change is good or bad.
import type { MarkerRow, Status, TrendPoint } from '../api/types.ts';
import { unitLabel } from './format.ts';
import { statusLabelKey } from './health.ts';
import { labFlag } from './labflag.ts';
import { displayComparator } from './manual_entry.ts';

export type TextPoint = Pick<TrendPoint, 'value' | 'comparator' | 'printed' | 'unit' | 'flag' | 'lab' | 'method_change'> & {
	date: string | null;
	status?: Status | null;
};

/** The dictionary and the number format of the reader's language (tf, tp and fmtNum on the page). */
export interface Words {
	tf: (key: string, vars: Record<string, string | number>) => string;
	tp: (key: string, n: number, vars?: Record<string, string | number>) => string;
	fmt: (v: number) => string;
}

const said = (p: TextPoint) => (p.status && p.status !== 'nodata' ? p.status : null);

/** The colour of a point and of its value: its status, else the lab's own flag, as its words say. */
export function pointTone(p: TextPoint): Status | null {
	return said(p) ?? labFlag(p.flag)?.status ?? null;
}

/** The status of a point in words: the server's word, else the lab's own flag, else Unassessed. */
export function pointStatus(p: TextPoint, w: Words): string {
	const status = said(p);
	if (!status && p.flag) {
		const f = labFlag(p.flag);
		return f ? w.tf(f.key, {}) : w.tf('tt_flag', { code: p.flag });
	}
	return w.tf(statusLabelKey(status ?? 'nodata', true), {});
}

/** The value as the chart prints it, rounded the same way; a text result as printed. */
export function pointValue(p: TextPoint, w: Words): string {
	return p.value != null ? displayComparator(p.comparator) + w.fmt(p.value) : p.printed;
}

/** The value with its unit. A number without a unit says so; a text result ('Negative') needs none. */
export function valueWithUnit(p: TextPoint, w: Words): string {
	const v = pointValue(p, w);
	if (p.unit) return `${v} ${unitLabel(p.unit)}`;
	return p.value != null ? `${v} (${w.tf('tt_no_unit', {})})` : v;
}

const dateText = (p: TextPoint, w: Words) => p.date || w.tf('tt_no_date', {});

/** The accessible name of a point: what its tooltip shows, in one line. */
export function pointName(p: TextPoint, w: Words): string {
	const value = valueWithUnit(p, w);
	// the printed text only where it says something else (another unit, more decimals)
	const same = p.printed.replace(',', '.') === value.replace(',', '.');
	return [
		dateText(p, w),
		value,
		pointStatus(p, w),
		!same && `${w.tf('h1_th_printed', {})}: ${p.printed}`,
		p.lab,
		p.method_change && w.tf('calc_pt_change', {})
	]
		.filter(Boolean)
		.join(' · ');
}

/** The dashboard's row for this marker, only when it is about the chart's latest result. The chart can
 *  leave out a newer one (a unit that does not convert), and a status never stands beside another value. */
export function markerOf<M extends Pick<MarkerRow, 'src' | 'date'>>(row: M | null | undefined, last: { src: string; date: string } | null): M | null {
	return row && last && row.src === last.src && row.date === last.date ? row : null;
}

/** Neighbouring results more than a year apart, oldest first. Results without a date are not placed. */
export function yearGaps(points: { date: string | null }[]): { from: string; to: string }[] {
	const days = points.flatMap((p) => (p.date ? [p.date] : []));
	return days.slice(1).flatMap((to, i) => {
		const from = days[i];
		const yearLater = Number(from.slice(0, 4)) + 1 + from.slice(4);
		return to > yearLater ? [{ from, to }] : [];
	});
}

/**
 * The chart in words. `points` are the chart's, oldest first; `now` is the dashboard's status of the
 * latest one today (null without one), which can differ from the status on its own day (Stale).
 */
export function trendText(name: string, points: TextPoint[], now: Status | null, w: Words): { label: string; lines: string[] } {
	const last = points.at(-1);
	if (!last) return { label: name, lines: [] };
	const onDay = pointStatus(last, w);
	const status = now ? w.tf(statusLabelKey(now, true), {}) : onDay;
	const dated = points.flatMap((p) => (p.date ? [p.date] : []));
	const undated = points.length - dated.length;
	const text = points.filter((p) => p.value == null).length;

	const head = [w.tf('tt_latest', { v: valueWithUnit(last, w), d: dateText(last, w) }), w.tf('tt_status', { s: status })];
	if (status !== onDay) head.push(w.tf('tt_then', { s: onDay }));
	if (dated.length) head.push(w.tp('tt_count', points.length, { a: dated[0], b: dated[dated.length - 1] }));
	if (undated) head.push(w.tp('tt_undated', undated));

	const rest: string[] = [];
	const gaps = yearGaps(points);
	for (const g of gaps) rest.push(w.tf('tt_gap', { a: g.from, b: g.to }));
	if (!gaps.length && !undated && points.length > 1) rest.push(w.tf('tt_no_gap', {}));
	if (text === points.length) rest.push(w.tf('tt_no_chart', {}));
	else if (text) rest.push(w.tp('tt_undrawn', text));
	// a text result without a unit is in none; a number without one is not comparable with the others
	const units = new Set(points.flatMap((p) => (p.unit || p.value != null ? [unitLabel(p.unit)] : [])));
	if (units.size > 1) rest.push(w.tf('tt_units', {}));

	return { label: `${name}. ${head.join(' ')}`, lines: [...head, ...rest] };
}
