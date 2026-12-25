// #438: a lab PDF whose printed dates read as two different days offers its two readings in Import &
// review, and its words exist in every language.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { asksDateOrder, dateOrderChoice } from '../src/lib/logic/date_order.ts';
import { errKey } from '../src/lib/logic/errors.ts';
import { LANGS } from '../src/lib/i18n/langs.ts';

const flag = {
	printed: { birth: '05/05/1979', collected: '11/03/2025 08:15', reported: null },
	short_year: false,
	read_as: 'day_first',
	unclear: true,
	chosen: null,
	readings: {
		day_first: { birth: '1979-05-05', collected: '2025-03-11', reported: null },
		month_first: { birth: '1979-05-05', collected: '2025-11-03', reported: null }
	}
};

test('an unclear order shows each date that reads two ways, in both readings, long', () => {
	assert.deepEqual(dateOrderChoice({ date_order: flag }, 'en'), {
		lines: [{ field: 'collected', printed: '11/03/2025 08:15', day_first: '11 March 2025', month_first: '3 November 2025' }],
		current: 'day_first',
		chosen: null
	});
	assert.equal(dateOrderChoice({ date_order: flag }, 'es')?.lines[0].month_first, '3 de noviembre de 2025');
});

test('a chosen order stays changeable, and reads as the current one', () => {
	const chosen = { ...flag, unclear: false, chosen: 'month_first', read_as: 'month_first' };
	const c = dateOrderChoice({ date_order: chosen }, 'en');
	assert.equal(c?.current, 'month_first');
	assert.equal(c?.chosen, 'month_first');
});

test('a settled order, no flag or a flag that reads one way only offers nothing', () => {
	assert.equal(dateOrderChoice({ date_order: { ...flag, unclear: false } }, 'en'), null);
	assert.equal(dateOrderChoice({}, 'en'), null);
	assert.equal(dateOrderChoice(null, 'en'), null);
	const same = { ...flag, readings: { day_first: flag.readings.day_first, month_first: flag.readings.day_first } };
	assert.equal(dateOrderChoice({ date_order: same }, 'en'), null);
	// a value that is not an order never becomes one
	assert.equal(dateOrderChoice({ date_order: { ...flag, unclear: false, chosen: 'year_first' } }, 'en'), null);
});

test('the choice has its words in every language', () => {
	for (const l of LANGS) {
		for (const k of ['i2_date_order_title', 'i2_date_order_d', 'i2_date_order_printed', 'i2_date_order_day_first', 'i2_date_order_month_first', 'i2_date_order_birth', 'i2_date_order_collected', 'i2_date_order_reported', 'i2_date_order_now']) {
			assert.ok((l.table as Record<string, string>)[k]?.trim(), `${l.code} ${k}`);
		}
	}
});

test('an accept refused for the date order leads to the question, in words of every language', () => {
	const refused = Object.assign(new Error('refused'), { code: 'date_order_unanswered' });
	assert.equal(asksDateOrder(refused), true);
	assert.equal(asksDateOrder(Object.assign(new Error('refused'), { code: 'conflict' })), false);
	assert.equal(asksDateOrder(new Error('date_order_unanswered')), false);
	assert.equal(asksDateOrder(null), false);
	for (const l of LANGS) {
		const table = l.table as Record<string, string>;
		assert.equal(errKey('date_order_unanswered', 'refused', (k) => k in table), 'err_date_order_unanswered', l.code);
		assert.ok(table.err_date_order_unanswered?.trim(), l.code);
	}
});
