// #453: a lab PDF held for its dates says what is wrong with them in plain words, in every language,
// and lets the person pick the collection day the held rows are accepted on.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { DATE_PROBLEMS, bulkAcceptBody, datePick, pickableDay } from '../src/lib/logic/date_problems.ts';
import { LANGS } from '../src/lib/i18n/langs.ts';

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

test('no picker without a date problem, or without a row that waits for its dates alone', () => {
	assert.equal(datePick({ dates: { problems: [] } }, [held], 0.9, false), null);
	assert.equal(datePick({ dates: { problems: ['a_code_from_a_newer_server'] } }, [held], 0.9, false), null);
	assert.equal(datePick({}, [held], 0.9, false), null);
	assert.equal(datePick(null, [held], 0.9, false), null);
	assert.equal(datePick({ dates: { problems: ['date_missing'] } }, [clean, otherPerson], 0.9, false), null);
});

test('only a real day up to today can be sent', () => {
	assert.ok(pickableDay('2026-09-03', '2026-12-21'));
	assert.ok(pickableDay('2026-12-21', '2026-12-21'));
	assert.ok(!pickableDay('2026-12-22', '2026-12-21'));
	assert.ok(!pickableDay('2026-02-30', '2026-12-21'));
	assert.ok(!pickableDay('', '2026-12-21'));
	assert.ok(!pickableDay('03/09/2026', '2026-12-21'));
});

test('bulk accept sends the picked day only when there is one', () => {
	assert.deepEqual(bulkAcceptBody('d1', 0.9, '2026-09-03'), { document_id: 'd1', min_row_conf: 0.9, collected_on: '2026-09-03' });
	assert.deepEqual(bulkAcceptBody('d1', 0.9), { document_id: 'd1', min_row_conf: 0.9 });
});

test('every date problem and the picker have their words in every language', () => {
	const keys = ['i2_dp_title', 'i2_dp_d', 'i2_dp_day', 'i2_dp_accept', ...DATE_PROBLEMS.map((p) => `i2_dp_${p}`)];
	for (const l of LANGS) {
		const table = l.table as Record<string, string>;
		for (const k of keys) assert.ok(table[k]?.trim(), `${l.code} ${k}`);
		assert.ok(table.i2_dp_accept.includes('{n}'), `${l.code} i2_dp_accept counts the rows`);
	}
});
