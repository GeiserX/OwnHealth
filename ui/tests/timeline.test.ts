// The timeline's bars lane (slice 6): each row of `spans` goes through buildBars, the biomarker chart's helper.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { buildBars } from '../src/lib/logic/axis.ts';

const x = (d: string) => (Date.parse(d) - Date.parse('2021-01-01')) / 864e5 / 10; // one unit per 10 days

test('a condition with no abatement is a bar from its onset to today', () => {
	const [b] = buildBars([{ date: '2021-11-09', end: null, label: 'Hypercholesterolaemia' }], x, '2026-11-10');
	assert.deepEqual([b.span, b.ongoing, b.row], [true, true, 0]);
	assert.equal(b.x, x('2021-11-09'));
	assert.equal(b.x2, x('2026-11-10'));
});

test('a resolved condition with no abatement date is a one-day dot, never an open bar', () => {
	const [b] = buildBars([{ date: '2024-03-01', end: '2024-03-01', label: 'Bronchitis' }], x, '2026-11-10');
	assert.deepEqual([b.span, b.ongoing], [false, false]);
});

test('a course that ended on a day nobody knows is a dot marked end-unknown, never an open bar', () => {
	const [b] = buildBars([{ date: '2024-03-01', end: null, end_unknown: true, label: 'Omeprazole' }], x, '2026-11-10');
	assert.deepEqual([b.span, b.ongoing, b.endUnknown], [false, false, true]);
	assert.equal(b.x2, b.x, 'it is not drawn to today');
	const [open] = buildBars([{ date: '2024-03-01', end: null, label: 'Omeprazole' }], x, '2026-11-10');
	assert.deepEqual([open.ongoing, open.endUnknown], [true, false]);
	// on the biomarker chart, one that started before the axis is outside it: only its start is known
	assert.deepEqual(buildBars([{ date: '2020-03-01', end: null, end_unknown: true, label: 'Omeprazole' }], x, '2026-11-10', '2021-01-01'), []);
});

test('the courses of one medicine share its row: the pause is a gap, the current course is open', () => {
	const bars = buildBars(
		[
			{ date: '2022-06-20', end: '2025-12-01', label: 'Atorvastatin 20 mg' },
			{ date: '2026-03-10', end: null, label: 'Atorvastatin 20 mg' }
		],
		x,
		'2026-11-10'
	);
	assert.deepEqual(
		bars.map((b) => [b.row, b.ongoing]),
		[
			[0, false],
			[0, true]
		]
	);
	assert.ok(bars[0].x2 < bars[1].x, 'the pause shows as a gap');
});

// A visit's correction (ManualEntry): the form has only a day, the stored visit may carry times.
import { visitPeriod } from '../src/lib/logic/visit.ts';

test('correcting a visit without moving its day keeps the stored start, so an imported end stays valid', () => {
	const stored = { period_start: '2026-05-12T06:30:00Z', period_end: '2026-05-12T07:00:00Z' };
	assert.deepEqual(visitPeriod('2026-05-12', stored), { period_start: '2026-05-12T06:30:00Z' });
});

test('a new visit uses noon UTC and a moved timed visit keeps its interval', () => {
	assert.deepEqual(visitPeriod('2025-11-10'), { period_start: '2025-11-10T12:00:00Z' });
	const stored = { period_start: '2026-05-12T06:30:00Z', period_end: '2026-05-12T07:00:00Z' };
	assert.deepEqual(visitPeriod('2026-05-13', stored), { period_start: '2026-05-13T06:30:00.000Z', period_end: '2026-05-13T07:00:00.000Z' });
	assert.deepEqual(visitPeriod('2026-05-11', stored), { period_start: '2026-05-11T06:30:00.000Z', period_end: '2026-05-11T07:00:00.000Z' });
	assert.deepEqual(visitPeriod(undefined, stored), {});
});

// The lane's axis ends today: a course that has not started yet is not drawn at today's edge.
import { laneBars } from '../src/lib/logic/lane.ts';

test('a course that starts after today has no bar, and each bar keeps its own segment', () => {
	const segs = [
		{ date: '2026-03-10', end: null, label: 'Atorvastatin 20 mg' },
		{ date: '2027-01-15', end: null, label: 'Atorvastatin 40 mg' }
	];
	const rows = laneBars(segs, x, '2026-11-10');
	assert.deepEqual(
		rows.map((r) => r.g.label),
		['Atorvastatin 20 mg']
	);
	assert.equal(rows[0].b.x2, x('2026-11-10'));
	assert.deepEqual(laneBars([segs[1]], x, '2026-11-10'), []);
});

// The lane's axis starts at the first course drawn: a profile whose courses all start after today has no lane.
import { buildLane } from '../src/lib/logic/lane.ts';

test('a lane with only courses after today is no lane, and a later course never moves the axis', () => {
	const future = { type: 'medication' as const, label: 'Ibuprofen', segments: [{ date: '2099-03-01', end: null, label: 'Ibuprofen 200 mg' }] };
	assert.equal(buildLane([future], '2026-11-10'), null);
	const now = { type: 'diagnosis' as const, label: 'Asthma', segments: [{ date: '2024-05-02', end: null, label: 'Asthma' }] };
	const lane = buildLane([future, now], '2026-11-10');
	assert.ok(lane);
	assert.deepEqual(
		lane.rows.map((r) => r.span.label),
		['Asthma']
	);
	assert.deepEqual(
		lane.ticks.map((k) => k.year),
		[2024, 2025, 2026]
	);
});

// The phone list prints each course's dates: a course that has not started yet never reads as running now.
import { segRange } from '../src/lib/logic/lane.ts';

test('a course that starts after today reads "from <day>", never "<day> – now"', () => {
	const w = { now: 'now', from: 'from', unknown: 'unknown' };
	assert.equal(segRange({ date: '2099-03-01', end: null }, '2026-11-12', w), 'from 2099-03-01');
	assert.equal(segRange({ date: '2026-03-10', end: null }, '2026-11-12', w), '2026-03-10 – now');
	assert.equal(segRange({ date: '2026-11-12', end: null }, '2026-11-12', w), '2026-11-12 – now');
	assert.equal(segRange({ date: '2099-03-01', end: '2099-04-01' }, '2026-11-12', w), '2099-03-01 – 2099-04-01');
	assert.equal(segRange({ date: '2024-03-01', end: '2024-03-01' }, '2026-11-12', w), '2024-03-01');
});

test('the timeline range names an unknown end and the chart marks only the known start', () => {
	const paused = { date: '2026-10-10', end: null, end_unknown: true, label: 'Synthetic course' };
	const today = '2026-11-10';
	assert.equal(segRange(paused, today, { now: 'now', from: 'from', unknown: 'unknown' }), '2026-10-10 – unknown');
	assert.equal(segRange(paused, today, { now: 'ahora', from: 'desde', unknown: 'desconocido' }), '2026-10-10 – desconocido');
	const [row] = laneBars([paused], x, today);
	assert.equal(row.g, paused);
	assert.deepEqual([row.b.x, row.b.x2, row.b.span, row.b.ongoing, row.b.endUnknown], [x(paused.date), x(paused.date), false, false, true]);
});

test('a course that ended on a day nobody knows reads "<start> – end date unknown", never one day', () => {
	const w = { now: 'now', from: 'from', unknown: 'end date unknown' };
	assert.equal(segRange({ date: '2024-03-01', end: null, end_unknown: true }, '2026-11-12', w), '2024-03-01 – end date unknown');
});
