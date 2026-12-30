import type { Status } from '../api/types.ts';

// Pure helpers for the health-data screens (drug check, wearables), so node --test can run them.

/** Whether a withheld list names this scope. The API sends 'genome' or 'read:genome'; both count. */
export function withheldBy(byScope: readonly string[] | null | undefined, scope: string): boolean {
	return (byScope ?? []).some((x) => x === scope || x === 'read:' + scope);
}

/** A phenotype that changes what CPIC says to do (not normal function or normal metabolism). */
export function isActionable(phenotype: string | null | undefined): boolean {
	if (!phenotype) return false;
	return !/^\s*(?:normal\b|HLA-[A-Z0-9]+\*[0-9]+:[0-9]+\s+negative\s*$)/i.test(phenotype);
}

/** The sources named on the days on screen, each once, in the order they first appear. */
export function sliceSources(series: { device?: string | null }[]): string[] {
	const out: string[] = [];
	for (const p of series) if (p.device && !out.includes(p.device)) out.push(p.device);
	return out;
}

/** How many days on screen show a source with data in clearly fewer hours than another one (`partial_day`). */
export function partialDays(series: { partial_day?: unknown }[]): number {
	return series.filter((p) => p.partial_day != null).length;
}

/** The hours a day's source lacks as text: '12:00–21:00, 22:00–24:00'. */
export function gapText(gaps: { from: string; to: string }[]): string {
	return gaps.map((g) => `${g.from}–${g.to}`).join(', ');
}

/** Average and coverage of the days on screen: days with a value, their mean, and the share of days covered. */
export function sliceStats(vals: (number | null)[]): { avg: number | null; days: number; coverage: number } {
	const nums = vals.filter((v): v is number => v != null);
	const avg = nums.length ? nums.reduce((a, b) => a + b, 0) / nums.length : null;
	return { avg, days: nums.length, coverage: vals.length ? Math.round((nums.length / vals.length) * 100) : 0 };
}

const STATUS_KEY: Record<string, string> = {
	ok: 'ok',
	watch: 'watch',
	out: 'out',
	stale: 'stale',
	nodata: 'nodata',
	info: 'info',
};

/** i18n key for a health status chip or screen-reader label: `nodata` with measured data reads `unassessed`, never "No data". */
export function statusLabelKey(status: Status | 'info', hasData = false): string {
	if (status === 'nodata' && hasData) return 'unassessed';
	return STATUS_KEY[status] ?? status;
}
