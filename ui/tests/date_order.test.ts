// #438: a lab PDF whose printed dates read as two different days offers its two readings in Import &
// review, and its words exist in every language.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { asksDateOrder, dateOrderChoice, dateWaits, otherOrderDates, rowDate, sameAnswerFrees, shownDay, type RowDate } from '../src/lib/logic/date_order.ts';
import { errKey } from '../src/lib/logic/errors.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';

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

test('a row shows the day as it is written, whatever its time and offset, or none', () => {
	const shown = (effective_at: unknown) => shownDay({ observation: { effective_at } });
	assert.equal(shown('2025-03-11T23:30:00-05:00'), '2025-03-11');
	assert.equal(shown('2025-03-11'), '2025-03-11');
	for (const none of [undefined, null, '', '11/03/2025']) assert.equal(shown(none), null);
	assert.equal(shownDay({}), null);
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

test('a row waits while its date is only one reading, by the rule of the server', () => {
	const row = (day: string, failed: boolean, readIn: RowDate['readIn'] = null) => ({ day, failed, readIn });
	const waits = (extra: object, day: string, failed: boolean, readIn: RowDate['readIn'] = null) => dateWaits({ date_order: { ...flag, ...extra } }, row(day, failed, readIn));
	assert.equal(waits({}, '2025-03-11', true), true);
	// a date that passed was printed by another page
	assert.equal(waits({}, '2025-03-11', false), false);
	assert.equal(waits({ readings: { ...flag.readings, month_first: flag.readings.day_first } }, '2025-03-11', true), false);
	assert.equal(waits({ readings: undefined }, '2025-03-11', true), true);
	// once an order is chosen or settled, only its own day counts
	for (const settled of [{ chosen: 'month_first' }, { unclear: false, read_as: 'month_first' }]) {
		assert.equal(waits(settled, '2025-03-11', true), true);
		assert.equal(waits(settled, '2025-03-11', false), true);
		assert.equal(waits(settled, '2025-11-03', true), false);
		assert.equal(waits(settled, '2025-05-05', true), true);
		assert.equal(waits(settled, '2025-05-05', false), false);
	}
	// the chosen order reads no day
	const unread = { birth: null, collected: null, reported: null };
	assert.equal(waits({ chosen: 'month_first', readings: { ...flag.readings, month_first: unread } }, '2025-03-11', true), false);
	assert.equal(dateWaits({}, row('2025-03-11', true)), false);
	assert.equal(dateWaits({ date_order: flag }, null), false);

	const observation = { effective_at: '2025-03-11T08:15:00+00:00' };
	assert.deepEqual(rowDate({ observation, checks: [{ name: 'range', ok: false }, { name: 'dates', ok: false }] }), row('2025-03-11', true));
	assert.equal(rowDate({ observation, checks: [{ name: 'range', ok: false }] }), null);
	assert.equal(rowDate({ observation }), null);

	// #655: a page read later replaced the printed dates, so neither order reads the day of the row
	const chosen = { chosen: 'month_first' };
	assert.equal(waits(chosen, '2025-05-05', false, 'day_first'), true);
	assert.equal(waits(chosen, '2025-05-05', false, 'month_first'), false);
	assert.equal(waits(chosen, '2025-11-03', false, 'day_first'), false);
	assert.equal(waits({ unclear: false, read_as: 'month_first' }, '2025-05-05', false, 'day_first'), false);
	// a clear date can be the day of the other order, and a check that failed waits all the same
	assert.equal(waits(chosen, '2025-03-11', false, 'clear'), false);
	// and so can a day that was read in the chosen order
	assert.equal(waits(chosen, '2025-03-11', false, 'month_first'), false);
	assert.equal(waits(chosen, '2025-03-11', false, 'day_first'), true);
	assert.equal(waits(chosen, '2025-05-05', true, 'clear'), true);
	const checks = [{ name: 'dates', ok: true }];
	for (const read of ['clear', 'day_first', 'month_first'] as const) {
		assert.deepEqual(rowDate({ observation, checks, date_read_in: read }), row('2025-03-11', false, read));
	}
	// a value nobody knows is no value: the question is not skipped
	for (const read of ['both', '', true, { clear: true }, null]) {
		const unknown = rowDate({ observation, checks, date_read_in: read });
		assert.deepEqual(unknown, row('2025-03-11', false));
		assert.equal(dateWaits({ date_order: { ...flag, ...chosen } }, unknown), true);
	}
});

test('the same answer frees a clear row only where the document gives that day in either order', () => {
	const reads = (birth: string, collected: string | null, reported: string | null = null) => ({ birth, collected, reported });
	const frees = (day_first: object, month_first: object, day: string, readIn: RowDate['readIn'], failed = false, chosen: string | null = 'day_first') =>
		sameAnswerFrees({ date_order: { ...flag, unclear: false, chosen, readings: { day_first, month_first } } }, { day, failed, readIn });
	const [day, other] = ['2025-03-11', '2025-11-03'];
	// the date of the document reads two ways: another page printed the clear day
	assert.equal(frees(reads('1979-05-04', day), reads('1979-05-04', other), day, 'clear'), false);
	// only the birth date does, or the other order reads no date at all
	assert.equal(frees(reads('1979-05-04', day), reads('1979-04-05', day), day, 'clear'), true);
	assert.equal(frees(reads('1979-05-04', day), reads('1979-04-05', null), day, 'clear'), true);
	assert.equal(frees(reads('1979-05-04', day), reads('1979-04-05', null, other), day, 'clear'), false);
	// a clear day of another page, or an order that reads no day
	assert.equal(frees(reads('1979-05-04', day), reads('1979-04-05', day), '2025-05-05', 'clear'), false);
	assert.equal(frees(reads('1979-05-04', null), reads('1979-04-05', day), day, 'clear'), false);
	// a row that is not clear, or whose check failed, follows every answer
	for (const readIn of ['day_first', null] as const) assert.equal(frees(reads('1979-05-04', day), reads('1979-05-04', other), day, readIn), true);
	assert.equal(frees(reads('1979-05-04', day), reads('1979-05-04', other), day, 'clear', true), true);
	// the answer changes no row when its order reads no day
	assert.equal(frees(reads('1979-05-04', null), reads('1979-04-05', day), day, null, true), false);
	// with no answer there is none to give again
	assert.equal(frees(reads('1979-05-04', day), reads('1979-04-05', day), day, 'day_first', false, null), false);
	assert.equal(sameAnswerFrees({ date_order: { ...flag, chosen: 'day_first' } }, null), false);
	assert.equal(sameAnswerFrees({}, { day, failed: false, readIn: null }), false);
});

test('the other order is worth a look only when the chosen one reads no day and that one does', () => {
	const reads = (collected: string | null, reported: string | null = null) => ({ birth: null, collected, reported });
	const other = (day_first: object, month_first: object, chosen: string | null = 'day_first') =>
		otherOrderDates({ date_order: { ...flag, unclear: false, chosen, readings: { day_first, month_first } } });
	const day = '2025-03-25';
	assert.equal(other(reads(null), reads(day)), true);
	assert.equal(other(reads(null), reads(null, day)), true);
	assert.equal(other(reads(day), reads(null), 'month_first'), true);
	assert.equal(other(reads(null), reads(null)), false);
	assert.equal(other(reads(null, day), reads(day)), false);
	assert.equal(other(reads(null), reads(day), null), false);
	assert.equal(otherOrderDates({}), false);
});

test('the choice is offered while a row waits for it, whatever a later page printed', () => {
	const settled = { date_order: { ...flag, unclear: false, read_as: 'month_first' } };
	assert.equal(dateOrderChoice(settled, 'en'), null);
	assert.equal(dateOrderChoice(settled, 'en', true)?.current, 'month_first');
	// #647: the order was chosen, and the later page leaves one clear date: both orders read the same day
	const read = { birth: null, collected: '2025-11-03', reported: null };
	const clear = { date_order: { ...flag, unclear: false, chosen: 'month_first', read_as: 'month_first', printed: read, readings: { day_first: read, month_first: read } } };
	assert.equal(dateWaits(clear, { day: '2025-03-11', failed: true, readIn: null }), true);
	assert.equal(dateOrderChoice(clear, 'en'), null);
	assert.deepEqual(dateOrderChoice(clear, 'en', true), {
		lines: [{ field: 'collected', printed: '2025-11-03', day_first: '3 November 2025', month_first: '3 November 2025' }],
		current: 'month_first',
		chosen: 'month_first'
	});
	// the report date still reads two ways: the collection date, which the answer gives the row, is shown with it
	const reads = (reported: string) => ({ ...read, reported });
	const report = { ...clear.date_order, printed: reads('11/04/2025'), readings: { day_first: reads('2025-04-11'), month_first: reads('2025-11-04') } };
	assert.deepEqual(dateOrderChoice({ date_order: report }, 'en', true)?.lines, [
		{ field: 'collected', printed: '2025-11-03', day_first: '3 November 2025', month_first: '3 November 2025' },
		{ field: 'reported', printed: '11/04/2025', day_first: '11 April 2025', month_first: '4 November 2025' }
	]);
	assert.deepEqual(dateOrderChoice({ date_order: report }, 'en')?.lines.map((line) => line.field), ['reported']);
});

test('the choice has its words in every language', () => {
	for (const l of LANGS) {
		for (const k of ['i2_date_order_title', 'i2_date_order_d', 'i2_date_order_printed', 'i2_date_order_day_first', 'i2_date_order_month_first', 'i2_date_order_birth', 'i2_date_order_collected', 'i2_date_order_reported', 'i2_date_order_now']) {
			assert.ok((l.table as Record<string, string>)[k]?.trim(), `${l.code} ${k}`);
		}
	}
});

test('an accept refused for the date order is told apart, in words of every language', () => {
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
