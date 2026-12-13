// Vendor scores (migration 1220, GET /profiles/{p}/vendor-scores): readiness, Body Battery and the like
// are the vendor's own numbers. The Wearables page shows them in their own card, one row per provider
// and category, and never next to the measurements.

import { intlLocale, type Lang } from '../../lib/i18n/langs.ts';
import type { LoadState } from '../../lib/logic/loader.ts';

export interface VendorScore {
	provider: string;
	category: string;
	t: string;
	value: number;
	qualifier: string | null;
	components: Record<string, unknown> | null;
	computed_by: 'provider';
	/** The connection that brought the score; null once that connection is removed or moved to another person. */
	source: { id: string; label: string } | null;
}

export interface VendorScores {
	days: number;
	scores: VendorScore[];
}

/** The longest window the route serves (`days` 1 to 365). The card reads it all once and shows the
 * page's window of it, so the page can offer a window as long as the scores reach. */
export const MAX_DAYS = 365;

const DAY_MS = 86_400_000;

/** How many days back the oldest score reaches from `now`, rounded up; 0 with no score. */
export function scoreSpanDays(scores: VendorScore[], now: number): number {
	let oldest = Infinity;
	for (const s of scores) oldest = Math.min(oldest, Date.parse(s.t));
	return Number.isFinite(oldest) ? Math.max(0, Math.ceil((now - oldest) / DAY_MS)) : 0;
}

/** The scores of the last `days` before `now`, as the route sends them for that window. */
export function inWindow(scores: VendorScore[], days: number, now: number): VendorScore[] {
	const since = now - days * DAY_MS;
	return scores.filter((s) => Date.parse(s.t) >= since);
}

/** The windows the Wearables page offers: 7 days always, 30 days and a year once the longest span, of a
 * measurement series or of the vendor scores, fills them. A vendor score older than 30 days (`scoreSpan`)
 * also opens the year, so no score the card read is out of every window the page offers. */
export function windowChoices(span: number, scoreSpan = 0): number[] {
	return [7, 30, 365].filter((d) => d === 7 || span >= d || scoreSpan > 30);
}

/** The page's window before any choice. */
export const DEFAULT_DAYS = 30;

/** The window the page shows once both reads of a profile are in (`ready`): the chosen one while the page
 * offers it, else the longest it offers, pressed. With no choice to offer (7 days only) it is
 * DEFAULT_DAYS, which the charts cut to the data. While a read runs the list is short and not final, so
 * the choice stays: a switch between two profiles with a year of scores keeps the year. */
export function keepWindow(days: number, windows: number[], ready: boolean): number {
	if (!ready) return days;
	if (windows.length < 2) return DEFAULT_DAYS;
	return windows.includes(days) ? days : windows[windows.length - 1];
}

/** The dictionary key that names a window of `d` days, and the number for its `{n}`: '7 d', '30 d' and
 * '1 y' for the windows the page offers, 'n d' for any other, such as the 90 days of measurements shown
 * under a year picked for the scores. */
export function windowWordKey(d: number): ['h1_w7' | 'h1_w30' | 'h1_w1y' | 'h1_wn', number] {
	return [d === 7 ? 'h1_w7' : d === 30 ? 'h1_w30' : d === 365 ? 'h1_w1y' : 'h1_wn', d];
}

/** The days the measurement charts show and label for the chosen window: the window, cut to the longest
 * measurement series. The route takes 7 to 366 days, and the page asks it for its default of 90. The
 * scores card keeps the whole window, so a year of scores never labels 90 days of measurements as a year. */
export function measurementDays(days: number, span: number): number {
	return span > 0 ? Math.min(days, span) : days;
}

/**
 * The newest measurement day of the charts when it is before the first day they show, else null: then
 * every chart is empty although the devices have data, and the page names that day. The server rolls
 * samples up into the device's local calendar days, so the charts' own newest day buckets (each entry's
 * `latest_date`) are compared with the first shown day, never a sample's UTC instant.
 */
export function newestDayBeforeWindow(
	metrics: readonly { latest_date: string | null; series: readonly { date: string }[] }[],
	days: number
): string | null {
	const series = metrics[0]?.series ?? [];
	if (!series.length || days < 1) return null;
	const first = series[Math.max(0, series.length - days)].date;
	const newest = metrics.map((m) => m.latest_date ?? '').sort().at(-1) ?? '';
	return newest && newest < first ? newest : null;
}

/** The part of a summary entry that the HRV window rule reads. */
interface Entry {
	metric: string;
	series: unknown[];
	limitations?: string[];
}

/** An HRV chart shows one source: the best one with data in the days the summary read (its series,
 * 90 days). The best one of the fewer days on screen may be another source, and the note would then
 * name the wrong one, so the page reads the summary again for those days. Only an HRV entry that left a
 * source out can change. */
export function needsWindowRead(m: Entry, mDays: number): boolean {
	return m.metric.startsWith('hrv_') && (m.limitations?.length ?? 0) > 0 && mDays < m.series.length;
}

/** An HRV card that needs a shorter read takes its data and status from that read.
 * A successful read can omit the metric when the window has no samples. */
export function windowEntry<M extends Entry>(m: M, mDays: number, win: LoadState<M[]> | null): LoadState<M> {
	if (!needsWindowRead(m, mDays)) return { data: m, error: null, loading: false };
	return {
		data: win?.loading ? null : win?.data?.find((x) => x.metric === m.metric) ?? null,
		error: win?.error ?? null,
		loading: win?.loading ?? true
	};
}

/** The summary entry of an HRV card whose successful window read left the metric out: the window has no
 * samples, so the chart stays empty, but the card can still say when the latest value was and offer the
 * days up to it. Null while the read runs, after it fails, or when the read holds the metric. */
export function historyEntry<M extends Entry>(m: M, mDays: number, win: LoadState<M[]> | null): M | null {
	if (!needsWindowRead(m, mDays) || !win || win.loading || win.error || !win.data) return null;
	return win.data.some((x) => x.metric === m.metric) ? null : m;
}

/**
 * The empty-window day of what the charts really draw: each card's resolved entry (an HRV card can take
 * another source from its shorter window read, with its own newest day), else null. While a window read
 * runs or after it fails the page cannot know the charts are empty, so it gives no day then. A window
 * read that leaves the metric out has no samples in the window, so that card keeps its summary day.
 */
export function shownDayBeforeWindow<M extends Entry & { latest_date: string | null; series: readonly { date: string }[] }>(
	metrics: readonly M[],
	days: number,
	win: LoadState<M[]> | null
): string | null {
	const cards = metrics.map((m) => ({ m, c: windowEntry(m, days, win) }));
	if (cards.some(({ c }) => c.loading || c.error)) return null;
	return newestDayBeforeWindow(
		cards.map(({ m, c }) => ({ latest_date: c.data ? c.data.latest_date : m.latest_date, series: m.series })),
		days
	);
}

/** The server's categories (ownhealth-devices scores::CATEGORIES), in the order the card lists them. */
export const CATEGORIES = ['readiness', 'recovery', 'sleep', 'activity', 'stress', 'strain', 'body_battery'] as const;

export interface ScoreRow {
	provider: string;
	category: string;
	source: VendorScore['source'];
	latest: VendorScore;
	/** The window's values, oldest first, for the sparkline. */
	values: number[];
}

/** One row per provider, category and connection: categories in CATEGORIES order (unknown ones last),
 * then provider, then connection. Two connections that bring the same vendor's score keep a row each. */
export function scoreRows(scores: VendorScore[]): ScoreRow[] {
	// Linear in the number of scores: each one is pushed onto its group once, with its time parsed once.
	const groups = new Map<string, { ms: number; s: VendorScore }[]>();
	for (const s of scores) {
		const key = `${s.category}\u0000${s.provider}\u0000${s.source?.id ?? ''}`;
		let g = groups.get(key);
		if (!g) groups.set(key, (g = []));
		g.push({ ms: Date.parse(s.t), s });
	}
	const rank = (c: string) => {
		const i = (CATEGORIES as readonly string[]).indexOf(c);
		return i < 0 ? CATEGORIES.length : i;
	};
	return [...groups.values()]
		.map((g) => {
			const first = g[0].s;
			g.sort((a, b) => a.ms - b.ms);
			return { provider: first.provider, category: first.category, source: first.source, latest: g[g.length - 1].s, values: g.map((x) => x.s.value) };
		})
		.sort(
			(a, b) =>
				rank(a.category) - rank(b.category) ||
				a.category.localeCompare(b.category) ||
				a.provider.localeCompare(b.provider) ||
				(a.source?.label ?? '\uffff').localeCompare(b.source?.label ?? '\uffff')
		);
}

// Brand names are never translated.
const BRANDS: Record<string, string> = {
	oura: 'Oura',
	garmin: 'Garmin',
	whoop: 'WHOOP',
	polar: 'Polar',
	withings: 'Withings',
	fitbit: 'Fitbit',
	samsung: 'Samsung',
	coros: 'COROS',
	suunto: 'Suunto'
};

/** The vendor's name as it writes it; an unknown key ('ultrahuman') gets a capital letter. */
export function providerLabel(p: string): string {
	return BRANDS[p] ?? p.split('_').map((w) => w.charAt(0).toUpperCase() + w.slice(1)).join(' ');
}

/** Scores are shown as the vendor sends them: whole numbers as whole, others with one decimal. */
export function scoreDecimals(v: number): number {
	return Number.isInteger(v) ? 0 : 1;
}

/** A score's day, as the card prints it next to the vendor: in UTC, like the measurement charts of the
 * same page, so a score keyed at midnight UTC keeps its day in a browser west of UTC. */
export function fmtScoreDay(iso: string, lang: Lang): string {
	return new Intl.DateTimeFormat(intlLocale(lang), { day: 'numeric', month: 'short', timeZone: 'UTC' }).format(new Date(iso));
}

type Day = { date: string; value: number | null };

/** The index of the last day with a value, or -1 when no day has one. */
function lastValue(series: readonly Day[]): number {
	for (let i = series.length - 1; i >= 0; i--) if (series[i].value != null) return i;
	return -1;
}

/**
 * The day of the latest value when the last `n` days hold none but older days do (the device stopped
 * syncing): the chart then says so and offers those days instead of a bare "no values". Null when the
 * window has a value, or no day has one.
 */
export function staleLatest(series: readonly Day[], n: number): string | null {
	if (series.slice(-n).some((p) => p.value != null)) return null;
	const i = lastValue(series);
	return i < 0 ? null : series[i].date;
}

/** The days a chart draws: the last `n`, or with `upToLatest` the `n` days that end on the latest value. */
export function chartDays<T extends Day>(series: readonly T[], n: number, upToLatest: boolean): T[] {
	const i = upToLatest ? lastValue(series) : -1;
	return i < 0 ? series.slice(-n) : series.slice(Math.max(0, i + 1 - n), i + 1);
}

/**
 * The instant the reader's own calendar day `day` (YYYY-MM-DD) ends: the next local midnight, as UTC.
 * A date alone would end at midnight UTC and drop that day's late readings west of Greenwich.
 */
export function localDayEnd(day: string): string {
	const [y, m, d] = day.split('-').map(Number);
	return new Date(y, m - 1, d + 1).toISOString();
}

/**
 * What the CGM card shows. With readings in the last 14 days, that read (`cur`). With none there and an
 * older report (`oldEnd`, its newest day), the read of the 14 days to that day (`old`): its loading, its
 * error (`old: true`, so a retry reruns it), or its readings; when it finds none either, the empty card.
 */
export function cgmCardState<T extends { readings: number }>(
	cur: LoadState<T>,
	old: LoadState<T>,
	oldEnd: string | null
): LoadState<T> & { old: boolean } {
	const now = { data: cur.data, error: cur.error, loading: cur.loading, old: false };
	if (!oldEnd || !cur.data || cur.data.readings > 0) return now;
	if (old.error) return { data: null, error: old.error, loading: false, old: true };
	if (old.loading && !old.data) return { data: null, error: null, loading: true, old: true };
	if (old.data && old.data.readings > 0) return { data: old.data, error: null, loading: false, old: true };
	return now;
}
