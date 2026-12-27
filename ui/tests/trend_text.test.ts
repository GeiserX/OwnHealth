// The biomarker chart in words (logic/trend_text.ts): the chart's name, its points' names, the sentences
// under it and the table state the same latest date, value, unit and status, a missing unit or date is
// said, a gap is named, and no sentence judges a trend. Synthetic series only.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { intlLocale, type Lang } from '../src/lib/i18n/langs.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';
import { tipPlace } from '../src/lib/logic/axis.ts';
import { pluralKey } from '../src/lib/logic/plural.ts';
import { markerOf, pointName, pointStatus, pointTone, pointValue, trendText, valueWithUnit, yearGaps, type TextPoint, type Words } from '../src/lib/logic/trend_text.ts';

function words(lang: Lang): Words {
	const table = LANGS.find((l) => l.code === lang)!.table as Record<string, string>;
	const tf: Words['tf'] = (key, vars) => {
		assert.ok(key in table, `${lang}: ${key}`);
		return table[key].replace(/\{(\w+)\}/g, (_, k) => (k in vars ? String(vars[k]) : `{${k}}`));
	};
	return {
		tf,
		tp: (key, n, vars = {}) => tf(pluralKey(lang, n, key, (k) => k in table), { n, ...vars }),
		fmt: (v) => new Intl.NumberFormat(intlLocale(lang), { maximumFractionDigits: 2 }).format(v)
	};
}
const en = words('en');
const pt = (date: string | null, value: number | null, more: Partial<TextPoint> = {}): TextPoint => ({
	date, value, unit: 'mg/dL', printed: value == null ? 'Negative' : `${value} mg/dL`, flag: null, lab: 'LabNorte', status: 'ok', ...more
});

test('the chart name and the sentences state the latest value, unit, status and date, the count and the period', () => {
	const r = trendText('LDL-C', [pt('2025-03-02', 118), pt('2025-09-14', 131.456, { status: 'out', flag: 'H' })], null, en);
	assert.deepEqual(r.lines, [
		'Latest result: 131.46 mg/dL, 2025-09-14.',
		'Status: Out of range.',
		'2 results, from 2025-03-02 to 2025-09-14.',
		'No gap of more than a year between results.'
	]);
	assert.equal(r.label, 'LDL-C. Latest result: 131.46 mg/dL, 2025-09-14. Status: Out of range. 2 results, from 2025-03-02 to 2025-09-14.');
});

test('the summary, the table row and the names of the chart and of its last point agree in every language', () => {
	for (const l of LANGS) {
		const w = words(l.code);
		const last = pt('2025-09-14', 5.125, { unit: 'mmol/L', status: 'watch', comparator: '<' });
		const r = trendText('LDL-C', [pt('2025-03-02', 4, { unit: 'mmol/L' }), last], 'watch', w);
		// what the table row shows: date, value, unit, status
		const row = [last.date!, pointValue(last, w), 'mmol/L', pointStatus(last, w)];
		assert.equal(row[3], (l.table as Record<string, string>).watch);
		for (const [where, text] of [['summary', r.lines.join(' ')], ['chart', r.label], ['point', pointName(last, w)]])
			for (const fact of row) assert.ok(text.includes(fact), `${l.code} ${where}: ${fact} in ${text}`);
	}
});

test('a status that has changed since the day of the result is said with both words', () => {
	const r = trendText('TSH', [pt('2019-03-02', 2.1)], 'stale', en);
	assert.deepEqual(r.lines.slice(0, 3), ['Latest result: 2.1 mg/dL, 2019-03-02.', 'Status: Stale.', 'Status on the day of that result: In range.']);
	assert.ok(r.label.includes('Status: Stale. Status on the day of that result: In range.'));
	assert.ok(!trendText('TSH', [pt('2019-03-02', 2.1)], 'ok', en).label.includes('on the day'));
});

test("without a status the lab's own flag is said as the lab's, and without either the result is unassessed", () => {
	const none = { status: null };
	assert.equal(pointStatus(pt('2025-01-01', 1, { ...none, flag: 'H' }), en), "High (lab's flag)");
	assert.equal(pointStatus(pt('2025-01-01', 1, { ...none, flag: 'POS' }), en), "POS (lab's flag)");
	assert.equal(pointStatus(pt('2025-01-01', 1, none), en), 'Unassessed');
	assert.equal(pointStatus(pt('2025-01-01', 1, { status: 'nodata' }), en), 'Unassessed');
});

test('the colour never says something else than the words', () => {
	// in range by the server, flagged high by the lab: the word is In range, so the value is not red
	assert.equal(pointTone(pt('2025-01-01', 1, { status: 'ok', flag: 'H' })), 'ok');
	// flags that have words have their colour too
	for (const flag of ['H', 'AA', 'HU', 'LU', ' h ']) assert.equal(pointTone(pt('2025-01-01', 1, { status: null, flag })), 'out', flag);
	assert.equal(pointTone(pt('2025-01-01', 1, { status: null, flag: 'N' })), 'ok');
	assert.equal(pointTone(pt('2025-01-01', 1, { status: null })), null);
});

test('a missing unit is said as missing, and a text result needs none', () => {
	assert.equal(valueWithUnit(pt('2025-01-01', 5.1, { unit: null }), en), '5.1 (no unit)');
	assert.equal(valueWithUnit(pt('2025-01-01', 5.1, { unit: '' }), en), '5.1 (no unit)');
	assert.equal(valueWithUnit(pt('2025-01-01', null, { unit: null }), en), 'Negative');
	assert.ok(trendText('X', [pt('2025-01-01', 5.1, { unit: null })], null, en).label.includes('5.1 (no unit)'));
	assert.ok(pointName(pt('2025-01-01', 5.1, { unit: null }), en).includes('5.1 (no unit)'));
});

test('results in different units are said to be so, and no sentence holds values of two units', () => {
	const r = trendText('Glucose', [pt('2025-01-01', 95), pt('2025-02-01', 5.3, { unit: 'mmol/L' })], null, en);
	assert.ok(r.lines.includes('The results are in different units. Each row of the table names its own.'));
	assert.ok(r.lines.every((l) => !l.includes('95')), r.lines.join(' '));
	const oneMissing = trendText('Glucose', [pt('2025-01-01', 95), pt('2025-02-01', 96, { unit: null })], null, en);
	assert.ok(oneMissing.lines.some((l) => l.includes('different units')));
	const same = trendText('Glucose', [pt('2025-01-01', 95), pt('2025-02-01', null, { unit: null })], null, en);
	assert.ok(same.lines.every((l) => !l.includes('different units')));
});

test('a gap is named with its two dates, from one day over a year', () => {
	assert.deepEqual(yearGaps([{ date: '2022-03-01' }, { date: '2023-03-01' }, { date: '2024-03-02' }]), [{ from: '2023-03-01', to: '2024-03-02' }]);
	const r = trendText('LDL-C', [pt('2021-01-01', 1), pt('2023-01-01', 2), pt('2025-06-01', 3)], null, en);
	assert.deepEqual(r.lines.slice(3), [
		'No results for more than a year: from 2021-01-01 to 2023-01-01.',
		'No results for more than a year: from 2023-01-01 to 2025-06-01.'
	]);
});

test('one value has a singular count, and no period or gap', () => {
	assert.deepEqual(trendText('LDL-C', [pt('2025-09-14', 97)], null, en).lines, ['Latest result: 97 mg/dL, 2025-09-14.', 'Status: In range.', '1 result.']);
});

test('a comparator stays with its value', () => {
	const p = pt('2025-09-14', 5, { comparator: '<', printed: '<5 mg/dL' });
	assert.ok(trendText('CRP', [p], null, en).label.includes('Latest result: <5 mg/dL,'));
	assert.equal(pointName(p, en), '2025-09-14 · <5 mg/dL · In range · LabNorte');
	assert.equal(pointValue(pt('2025-09-14', 60, { comparator: '>=' }), en), '≥60');
});

test('a result without a date says so and stays out of the period and the gaps', () => {
	const r = trendText('LDL-C', [pt('2021-01-01', 1), pt(null, 2), pt('2021-06-01', 3), pt(null, 4)], null, en);
	assert.deepEqual(r.lines, ['Latest result: 4 mg/dL, no date.', 'Status: In range.', '4 results, from 2021-01-01 to 2021-06-01.', '2 results have no date.']);
	assert.ok(pointName(pt(null, 4), en).startsWith('no date · 4 mg/dL'));
	assert.deepEqual(trendText('LDL-C', [pt(null, 4)], null, en).lines.slice(2), ['1 result has no date.']);
});

test('a text result that the chart leaves out is the latest result all the same, and is named as left out', () => {
	const r = trendText('HBsAg', [pt('2025-01-01', 0.1, { unit: null }), pt('2025-05-01', null, { unit: null })], null, en);
	assert.equal(r.lines[0], 'Latest result: Negative, 2025-05-01.');
	assert.ok(r.label.includes('Negative, 2025-05-01'));
	assert.ok(r.lines.includes('1 result is text, not a number. The chart leaves it out; the table has it.'));
	assert.ok(trendText('HBsAg', [pt('2025-05-01', null)], null, en).lines.includes('No result is a number, so there is no chart.'));
});

test('a point in a converted unit is named in the unit of the chart, with the printed text after it', () => {
	const p = pt('2025-09-14', 2.508, { unit: 'mmol/L', printed: '97 mg/dL', status: 'out', method_change: true });
	assert.equal(pointName(p, en), '2025-09-14 · 2.51 mmol/L · Out of range · Printed as: 97 mg/dL · LabNorte · other method or lab than the result before');
});

test("the dashboard's status is used only when it is about the chart's latest result", () => {
	const row = { src: 'src_b', date: '2025-09-14', status: 'out' };
	assert.equal(markerOf(row, { src: 'src_b', date: '2025-09-14' }), row);
	assert.equal(markerOf(row, { src: 'src_a', date: '2025-03-02' }), null);
	assert.equal(markerOf(undefined, { src: 'src_b', date: '2025-09-14' }), null);
	assert.equal(markerOf(row, null), null);
});

test('no sentence in English or Spanish judges a trend, whatever way the values go', () => {
	const judged = /improv|wors|better|rising|falling|increas|decreas|should|mejor|peor|sub(?:e|ida)|baj(?:a|ada)|aument|disminu|deber/i;
	assert.match('getting worse', judged);
	for (const lang of ['en', 'es'] as Lang[])
		for (const vals of [[90, 180], [180, 90]]) {
			const r = trendText('LDL-C', vals.map((v, i) => pt(`202${i * 3}-01-01`, v)), 'out', words(lang));
			assert.doesNotMatch(r.lines.join(' '), judged);
		}
});

test('the page takes its names, colours and sentences from trend_text, and each value row has its date as header', () => {
	const page = readFileSync(new URL('../src/routes/biomarkers/+page.svelte', import.meta.url), 'utf8');
	assert.match(page, /role="group" aria-label=\{inWords\.label\}>/);
	assert.match(page, /aria-label=\{pointName\(p, words\)\}/);
	assert.match(page, /\{#each inWords\.lines as l, i \(i\)\}<li>\{l\}<\/li>\{\/each\}/);
	assert.match(page, /trendText\(tr\?\.name \?\? '', pts, marker\?\.status \?\? null, words\)/);
	assert.match(page, /<th scope="row" class="num">\{p\.date \|\| t\('tt_no_date'\)\}<\/th>\s*<td class="num" style="font-weight:600;color:\{valColor\(p\)\}">/);
});

test('the tooltip stays on screen in a 320 by 256 window, and beside its point in a wide one', () => {
	assert.deepEqual(tipPlace(100, 100, 200, 90, 1280, 800), { left: 114, top: 112 });
	const { left, top } = tipPlace(300, 240, 280, 100, 320, 256);
	assert.ok(left >= 8 && left + 280 <= 320 - 8, String(left));
	assert.ok(top >= 8 && top + 100 <= 240, String(top));
});
