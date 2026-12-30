// #453: a lab PDF held for its dates says what is wrong with them in plain words, in every language,
// and lets the person pick the collection day the held rows are accepted on.
import { test } from 'node:test';
import { readFileSync } from 'node:fs';
import assert from 'node:assert/strict';
import { DATE_PROBLEMS, bulkAcceptBody, dayAccept, datePick, dayRows, pickableDay, undated, utcDay } from '../src/lib/logic/date_problems.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';

const held = { reasons: ['date_invalid'], row_conf: 0.95 };
const clean = { reasons: [], row_conf: 0.95 };
const unsure = { reasons: ['date_invalid'], row_conf: 0.4 };
const otherPerson = { reasons: ['date_invalid', 'identity_mismatch'], row_conf: 0.95 };

test('a document held for its dates lists each problem and counts the rows a picked day accepts', () => {
	const flags = { dates: { problems: ['before_birth', 'short_year_date'] } };
	assert.deepEqual(datePick(flags, [held, held, clean, unsure, otherPerson], 0.9, false), {
		problems: ['before_birth', 'short_year_date'],
		chosen: '',
		rows: 3
	});
});

test('a day picked before fills the picker again', () => {
	const flags = { dates: { problems: ['date_missing'], chosen: '2026-09-03' } };
	assert.equal(datePick(flags, [held], 0.9, false)?.chosen, '2026-09-03');
	assert.equal(datePick({ dates: { problems: ['date_missing'], chosen: 'soon' } }, [held], 0.9, false)?.chosen, '');
});

test('the order choice comes first while it is on the page for an unclear order', () => {
	const flags = { dates: { problems: ['date_order_unclear', 'before_birth'] } };
	assert.equal(datePick(flags, [held], 0.9, true), null);
	// no order choice on the page: the picker is the only way to settle the day
	assert.deepEqual(datePick(flags, [held], 0.9, false)?.problems, ['before_birth', 'date_order_unclear']);
	// a page that mixes both orders gets the picker beside the order choice
	assert.deepEqual(datePick({ dates: { problems: ['mixed_date_formats'] } }, [held], 0.9, true)?.problems, ['mixed_date_formats']);
});

test('no date problems without a date problem, or without a row held for its dates', () => {
	assert.equal(datePick({ dates: { problems: [] } }, [held], 0.9, false), null);
	assert.equal(datePick({ dates: { problems: ['a_code_from_a_newer_server'] } }, [held], 0.9, false), null);
	assert.equal(datePick({}, [held], 0.9, false), null);
	assert.equal(datePick(null, [held], 0.9, false), null);
	assert.equal(datePick({ dates: { problems: ['date_missing'] } }, [clean], 0.9, false), null);
});

test('the problems still show when every held row also waits for something else; the accept is not offered', () => {
	const pick = datePick({ dates: { problems: ['date_future'] } }, [otherPerson, otherPerson], 0.9, false);
	assert.deepEqual(pick, { problems: ['date_future'], chosen: '', rows: 0 });
	assert.deepEqual(dayAccept(pick!, 0), { offered: false, n: 0 });
});

test('the accept counts the rows only when the whole document is loaded', () => {
	assert.deepEqual(dayAccept({ rows: 3 }, 0), { offered: true, n: 3 });
	// rows past the first page of the queue: the server takes them too, so no count is promised
	assert.deepEqual(dayAccept({ rows: 3 }, 40), { offered: true, n: null });
	assert.deepEqual(dayAccept({ rows: 0 }, 40), { offered: true, n: null });
});

test('today is read when asked, so a page left open past UTC midnight allows the new day', () => {
	const before = utcDay(new Date('2026-12-21T23:59:59Z'));
	const after = utcDay(new Date('2026-12-22T00:00:01Z'));
	assert.equal(before, '2026-12-21');
	assert.equal(after, '2026-12-22');
	assert.ok(!pickableDay('2026-12-22', before));
	assert.ok(pickableDay('2026-12-22', after));
	assert.equal(utcDay(), new Date().toISOString().slice(0, 10));
});

test('Import & review reads today again, reloads the document after a dated accept, and counts only a whole document', () => {
	const page = readFileSync(new URL('../src/routes/import-review/+page.svelte', import.meta.url), 'utf8');
	assert.ok(!/const todayUtc\s*=/.test(page), 'todayUtc is not fixed at page load');
	assert.match(page, /let todayUtc = \$state\(utcDay\(\)\)/);
	assert.match(page, /todayUtc = utcDay\(\);\s*if \(id && pickableDay\(day, todayUtc\)\) acceptOnDay\(id, day\);/);
	assert.match(page, /await bulkAccept\(id, THRESHOLD, day\);\s*reloadDoc\(\);\s*return taken;/);
	assert.match(page, /dayAccept\(dayPick, notLoaded\)/);
	assert.match(page, /dayOffer\.n == null \? t\('i2_dp_accept_doc'\) : tf\('i2_dp_accept', \{ n: dayOffer\.n \}\)/);
});

test('only a real day up to today can be sent', () => {
	assert.ok(pickableDay('2026-09-03', '2026-12-21'));
	assert.ok(pickableDay('2026-12-21', '2026-12-21'));
	assert.ok(!pickableDay('2026-12-22', '2026-12-21'));
	assert.ok(!pickableDay('2026-02-30', '2026-12-21'));
	assert.ok(!pickableDay('', '2026-12-21'));
	assert.ok(!pickableDay('03/09/2026', '2026-12-21'));
});

test('an accept on the picked day takes the rows held only for their dates, and the clean ones', () => {
	const row = (reasons: string[], row_conf: number | null) => ({ reasons, row_conf });
	const taken = [row(['date_invalid'], 0.95), row([], 1)];
	assert.deepEqual(dayRows([...taken, row(['date_invalid', 'loinc_unmapped'], 1), row(['date_invalid'], 0.94), row([], null)], 0.95), taken);
});

test('a row without a date is known by its own check, and says so in every language', () => {
	const row = (dates: object) => ({ checks: [{ name: 'loinc', ok: true }, { name: 'dates', ...dates }] });
	for (const detail of ['no collection date found', 'a date prints a two-digit year, so no collection date was read', 'the page mixes day-first and month-first dates; no collection date found'])
		assert.ok(undated(row({ ok: false, detail })), detail);
	for (const dates of [{ ok: true }, { ok: false }, { ok: false, detail: null }, { ok: false, detail: 'only a report date was found' }]) assert.ok(!undated(row(dates)));
	assert.ok(!undated({}));
	// a row that an earlier version held on such a page: the key of its report says it, in the place of the day
	const kept = (report_key: string | null, ok = false) =>
		undated({ observation: { report_key }, ...row({ ok, detail: 'the page mixes day-first and month-first dates' }) });
	assert.ok(kept('generic:nodate:ab12cd34'));
	for (const key of ['generic:2025-03-11:ab12cd34', 'nodate:2025-03-11:ab12cd34', 'nodate', null]) assert.ok(!kept(key), String(key));
	assert.ok(!kept('generic:nodate:ab12cd34', true));
	for (const l of LANGS) assert.ok((l.table as Record<string, string>).err_collection_date_missing?.trim(), l.code);
});

test('bulk accept sends the picked day only when there is one', () => {
	assert.deepEqual(bulkAcceptBody('d1', 0.9, '2026-09-03'), { document_id: 'd1', min_row_conf: 0.9, collected_on: '2026-09-03' });
	assert.deepEqual(bulkAcceptBody('d1', 0.9), { document_id: 'd1', min_row_conf: 0.9 });
});

test('every date problem and the picker have their words in every language', () => {
	const keys = ['i2_dp_title', 'i2_dp_d', 'i2_dp_day', 'i2_dp_accept', 'i2_dp_accept_doc', ...DATE_PROBLEMS.map((p) => `i2_dp_${p}`)];
	for (const l of LANGS) {
		const table = l.table as Record<string, string>;
		for (const k of keys) assert.ok(table[k]?.trim(), `${l.code} ${k}`);
		assert.ok(table.i2_dp_accept.includes('{n}'), `${l.code} i2_dp_accept counts the rows`);
		assert.ok(!table.i2_dp_accept_doc.includes('{n}'), `${l.code} i2_dp_accept_doc promises no count`);
	}
});
