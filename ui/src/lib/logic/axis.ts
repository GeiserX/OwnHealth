// Pure chart helpers (no Svelte, no imports), so node --test can run them: ui/tests/*.test.ts.

/**
 * 1, 2, 2.5, 5 or 10 times a power of ten, the smallest not below `raw`. A range too small to divide
 * (it rounds to 0) or too large to hold gets a step of 1, never 0 or a step that is not finite.
 */
export function niceStep(raw: number): number {
	if (!(raw > 0) || !Number.isFinite(raw)) return 1;
	const p = 10 ** Math.floor(Math.log10(raw));
	const m = raw / p;
	return (m <= 1 ? 1 : m <= 2 ? 2 : m <= 2.5 ? 2.5 : m <= 5 ? 5 : 10) * p;
}

/** An axis never needs more: the step keeps about 4-5 ticks on any finite range. */
const MAX_TICKS = 24;

/**
 * Y axis for a wearables chart. `floor` fixes the bottom first (0 for bars, a whole number for sleep),
 * then the step comes from the range the axis really spans, so it keeps about 4-5 ticks.
 */
export function axisTicks(
	nums: number[],
	floor?: number,
	limits: { max?: number; minSpan?: number } = {}
): { lo: number; hi: number; step: number; ticks: number[] } {
	// `minSpan` widens a flat series around its middle, so a 1-unit change is not drawn as a cliff;
	// `max` is a ceiling the measure cannot pass (SpO2 100 %): the widening goes down instead.
	let min = Math.min(...nums);
	let max = Math.max(...nums);
	if (limits.minSpan && max - min < limits.minSpan) {
		const mid = (min + max) / 2;
		min = mid - limits.minSpan / 2;
		max = mid + limits.minSpan / 2;
		if (limits.max != null && max > limits.max) {
			min -= max - limits.max;
			max = limits.max;
		}
	}
	let lo: number;
	let hi: number;
	let step: number;
	if (floor !== undefined) {
		lo = Math.min(floor, min);
		step = niceStep((max - lo || Math.abs(max) || 1) / 4);
		hi = lo + Math.max(1, Math.ceil((max - lo) / step - 1e-9)) * step;
	} else {
		step = niceStep((max - min || Math.abs(max) || 1) / 4);
		lo = Math.floor((min - step * 0.4) / step) * step;
		hi = Math.ceil((max + step * 0.2) / step) * step;
	}
	if (limits.max != null && hi > limits.max) hi = Math.max(limits.max, lo + step);
	// A bounded count, each tick from `lo` rather than the last tick: where `step` is below the
	// precision of the values (two imported values near 1e20), the next tick would not move.
	const ticks: number[] = [];
	for (let i = 0; i < MAX_TICKS; i++) {
		const v = lo + i * step;
		if (!Number.isFinite(v) || v > hi + 1e-9 || (i > 0 && v <= lo + (i - 1) * step)) break;
		ticks.push(+v.toFixed(4));
	}
	return { lo, hi, step, ticks };
}

export type Annotation = { date: string; end: string | null; end_unknown?: boolean; label: string };
export type Bar = { x: number; x2: number; span: boolean; ongoing: boolean; endUnknown: boolean; label: string; row: number };

/**
 * Where an event dot on the biomarker chart prints its name: left of the dot when that clears the row
 * label at `pl`, else right of it when that ends before `right` (the chart's right edge), else nowhere,
 * and the name goes in the list under the chart. Width is the rendered text length in SVG units.
 */
export function eventLabelSide(x: number, width: number, pl: number, right: number): 'left' | 'right' | null {
	if (x - pl > width + 14) return 'left';
	if (x + 7 + width < right) return 'right';
	return null;
}

type MeasuredEvent = Mark & { width: number };
type EventLabel = MeasuredEvent & { side: 'left' | 'right' | null; tx: number };

/** Use the list below the chart for every name whose text would overlap another name on the Events row. */
export function layoutEventLabels(events: MeasuredEvent[], pl: number, right: number): EventLabel[] {
	const labels = events.map((event) => {
		const side = eventLabelSide(event.x, event.width, pl, right);
		return { ...event, side, tx: event.x + (side === 'left' ? -7 : 7) };
	});
	const bounds = labels.flatMap((event) => {
		if (!event.side) return [];
		const { tx, width } = event;
		const [left, right] = event.side === 'left' ? [tx - width, tx] : [tx, tx + width];
		return [{ left, right, event }];
	}).sort((a, b) => a.left - b.left);
	// Compare with the label that reaches furthest right so a long label can cover several shorter ones.
	let furthest: (typeof bounds)[number] | undefined;
	for (const item of bounds) {
		if (furthest && item.left < furthest.right + 6) {
			item.event.side = null;
			furthest.event.side = null;
		}
		if (!furthest || item.right > furthest.right) furthest = item;
	}
	return labels;
}

/**
 * Medication courses for the biomarker chart. A course with no end is still running: it draws as a
 * bar to `asOf` on the Meds row. A one-day annotation (end equal to its date) is an event dot, and so is
 * a course that ended on a day nobody knows (`end_unknown`), marked `endUnknown` so it is drawn and
 * named as such, never as running. `start` is the first date of the axis.
 */
export function buildBars(annotations: Annotation[], clampX: (d: string) => number, asOf: string, start?: string): Bar[] {
	// Anything that ended before the axis starts is outside the chart: drop it, never a sliver at the edge.
	const last = (a: Annotation) => a.end ?? (a.end_unknown ? a.date : asOf);
	const shown = start ? annotations.filter((a) => last(a) >= start) : annotations;
	const bars = shown.map((a) => {
		const endUnknown = a.end == null && !!a.end_unknown;
		const ongoing = a.end == null && !endUnknown;
		return { x: clampX(a.date), x2: clampX(last(a)), span: ongoing || (a.end != null && a.end !== a.date), ongoing, endUnknown, label: a.label, row: 0 };
	});
	// Courses that overlap in time go on separate rows, so two current medications never print over each other.
	const rowEnd: number[] = [];
	for (const b of bars.filter((b) => b.span).sort((a, b) => a.x - b.x)) {
		let r = rowEnd.findIndex((end) => b.x > end + 2);
		if (r < 0) r = rowEnd.length;
		rowEnd[r] = Math.max(b.x2, b.x + 4);
		b.row = r;
	}
	return bars;
}

type Measurement = { lab?: string | null; loinc?: string | null; method?: string | null; method_change?: boolean };

export function changeMarkLabel(
	a: Measurement,
	b: Measurement,
	t: (key: string) => string,
	methodLabel: (method: string) => string
): string {
	// The server compares method and lab without case or spacing.
	if (b.method_change === false) return '';
	const parts = [];
	if ((a.lab ?? '') !== (b.lab ?? '')) parts.push(t('h1_lab_change'));
	if ((a.loinc ?? '') !== (b.loinc ?? '') || (a.method ?? '') !== (b.method ?? '')) {
		parts.push(b.method ? methodLabel(b.method) : t('h1_code_change'));
	}
	return parts.join(' · ') || (b.method_change ? t('h1_change') : '');
}

export type Mark = { x: number; label: string };
export type PlacedMark = Mark & { row: number; anchor: 'start' | 'end'; tx: number };

/**
 * The dashed lab and method change markers of the biomarker chart. A label starts 4 units right of its
 * line, unless it would pass `right` (the plot's right edge): then it ends 4 units left of the line, so
 * a change at the latest point stays readable. Each label takes the first row where it does not print
 * over an earlier one (about 5.6 units per character at font size 10).
 */
export function layoutMarks(marks: Mark[], right: number): PlacedMark[] {
	const rowEnd: number[] = [];
	return marks.map((m) => {
		const w = m.label.length * 5.6;
		const end = m.x + 4 + w > right;
		const tx = end ? m.x - 4 : m.x + 4;
		const [a, b] = end ? [tx - w, tx] : [tx, tx + w];
		let row = rowEnd.findIndex((e) => a > e + 6);
		if (row < 0) row = rowEnd.length;
		rowEnd[row] = b;
		return { ...m, row, anchor: end ? 'end' : 'start', tx };
	});
}

/** The labs of a series in the order first seen (null: entered by hand), and how many are real labs. */
export function labsOf(points: { lab?: string | null }[]): { keys: (string | null)[]; count: number } {
	const keys = [...new Set(points.map((p) => p.lab ?? null))];
	return { keys, count: keys.filter((k) => k != null).length };
}

/** The detail page subtitle: a series with no lab (every value entered by hand) leaves the lab count out. */
export function measKey(labCount: number): 'h1_meas' | 'h1_meas_nolab' {
	return labCount > 0 ? 'h1_meas' : 'h1_meas_nolab';
}

/** Where a chart tooltip of `w` by `h` goes so that all of it is on screen: right of the pointer and under
 *  it, moved left at the right edge, and above it where there is no room below. */
export function tipPlace(x: number, y: number, w: number, h: number, vw: number, vh: number): { left: number; top: number } {
	return {
		left: Math.max(8, Math.min(x + 14, vw - w - 8)),
		top: y + 12 + h <= vh - 8 ? y + 12 : Math.max(8, y - 12 - h)
	};
}
