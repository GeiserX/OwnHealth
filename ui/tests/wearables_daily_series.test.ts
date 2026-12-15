// The Wearables page reads one daily series per metric: the window ends on the reader's own day, each
// card names the sources of the days it shows, an old CGM report stays reachable, and every chart has
// its days as text.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import * as health from '../src/lib/logic/health.ts';
import { todayIso } from '../src/lib/logic/people.ts';
import { dict } from '../src/lib/i18n/dict.ts';

const page = readFileSync(new URL('../src/routes/wearables/+page.svelte', import.meta.url), 'utf8');
const manage = readFileSync(new URL('../src/lib/api/manage.ts', import.meta.url), 'utf8');

test('the summary window ends on the reader\'s own calendar day, not the server\'s UTC date (devices-17)', () => {
	// 00:30 on 8 November where the reader lives is still 7 November in UTC
	assert.equal(todayIso(new Date(2026, 10, 8, 0, 30)), '2026-11-08');
	assert.match(manage, /as_of: asOf/);
	assert.match(page, /getWearables\(slug, lang, undefined, todayIso\(\)\)/);
	assert.match(page, /getWearables\(slug, lang, n, todayIso\(\)\)/);
});

test('a card names the sources of the days on screen, each once, never the newest day\'s alone (devices-25)', () => {
	const week = [
		{ device: 'Phone' },
		{ device: 'Phone' },
		{ device: null },
		{ device: 'Phone' },
		{ device: 'Watch' },
		{ device: null },
		{ device: 'Watch' }
	];
	assert.deepEqual(health.sliceSources(week), ['Phone', 'Watch']);
	assert.deepEqual(health.sliceSources(week.slice(-3)), ['Watch']);
	assert.deepEqual(health.sliceSources([{ device: null }]), []);
	assert.match(page, /sources: sliceSources\(ser\)/);
	assert.doesNotMatch(page, /\{m\.source\}/, 'the whole read\'s single source is not the card\'s attribution');
});

test('coverage says what it counts and over which window (devices-24)', () => {
	assert.equal(dict.en.h1_cov_pct, '{n}% of days with data');
	assert.equal(dict.en.h1_coverage_w, 'coverage · {w}');
	assert.match(page, /tf\('h1_coverage_w', \{ w: windowWord\(readSpan\) \}\)/);
});

test('an old CGM report is shown with the 14 days to its newest reading (devices-26)', () => {
	assert.match(page, /getCgmSummary\(slug, 14, localDayEnd\(end\)\)/);
	assert.match(page, /const cgmOldEnd = \$derived\(cgm\.data && cgm\.data\.readings === 0 \? cgmLast : null\)/);
	assert.match(page, /tf\('h1_cgm_window_to', \{ d: dayText\(cgmOldEnd\) \}\)/);
	assert.equal(dict.en.h1_cgm_window_to, '14 days to {d} · 70–180 mg/dL');
});

test('every chart has its days as a table: day, value or "no data", source (devices-44)', () => {
	assert.match(page, /<details class="days">/);
	assert.match(page, /<th scope="row">\{dayText\(r\.date\)\}<\/th>/);
	assert.match(page, /r\.value == null \? t\('h1_w_t_none'\) : fmtVal\(m, r\.value, c\.k, c\.unit\)/);
	for (const k of ['h1_w_table', 'h1_w_t_day', 'h1_w_t_src', 'h1_w_t_none'] as const) {
		assert.ok(dict.en[k] && dict.es[k], k);
	}
});

test('an old CGM report read that fails says so and offers a retry; one with no reading keeps the empty card', async () => {
	const { cgmCardState } = await import('../src/routes/wearables/scores.ts');
	const empty = { data: { readings: 0 }, error: null, loading: false };
	const failed = { data: null, error: new Error('HTTP 500'), loading: false };
	const shown = cgmCardState(empty, failed, '2024-01-04');
	assert.equal(shown.error?.message, 'HTTP 500');
	assert.equal(shown.old, true);
	const reading = cgmCardState(empty, { data: null, error: null, loading: true }, '2024-01-04');
	assert.equal(reading.loading, true);
	// the older read came back empty too: the card says there are no readings
	assert.deepEqual(cgmCardState(empty, { data: { readings: 0 }, error: null, loading: false }, '2024-01-04'), { ...empty, old: false });
	assert.deepEqual(cgmCardState(empty, { data: { readings: 9 }, error: null, loading: false }, '2024-01-04').data, { readings: 9 });
	// with readings in the last 14 days, the older read plays no part
	const now = { data: { readings: 5 }, error: null, loading: false };
	assert.deepEqual(cgmCardState(now, failed, null), { ...now, old: false });
	assert.match(page, /<NotReady error=\{cgmCard\.error\} onretry=\{cgmCard\.old \? loadCgmOld : load\} \/>/);
});

test('the older CGM read ends where the newest reading day ends for the reader, not at midnight UTC', async () => {
	const { localDayEnd } = await import('../src/routes/wearables/scores.ts');
	const tz = process.env.TZ;
	try {
		process.env.TZ = 'America/New_York';
		// 23:30 on 4 January in New York is 04:30Z on the 5th: it falls before the end
		assert.equal(localDayEnd('2024-01-04'), '2024-01-05T05:00:00.000Z');
		process.env.TZ = 'Europe/Madrid';
		assert.equal(localDayEnd('2024-07-04'), '2024-07-04T22:00:00.000Z');
	} finally {
		if (tz === undefined) delete process.env.TZ;
		else process.env.TZ = tz;
	}
	assert.match(page, /getCgmSummary\(slug, 14, localDayEnd\(end\)\)/);
});

test('device coverage names the window read even when the only metric is CGM glucose', () => {
	assert.match(page, /const readSpan = \$derived\(Math\.max\(0, \.\.\.\(w\.data\?\.metrics \?\? \[\]\)\.map\(\(m\) => m\.series\.length\)\)\)/);
	assert.match(page, /tf\('h1_coverage_w', \{ w: windowWord\(readSpan\) \}\)/);
});
