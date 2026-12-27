// The parts an import left out, read from the reasons it counted: a health card, an uploaded file and a
// connection's last sync all say them with the same line.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { alreadyHere, leftOut } from '../src/lib/logic/left_out.ts';

const reasons = {
	duplicate: 3,
	unmapped: 1,
	'skip:component_absent': 2,
	'skip:component_no_value': 1,
	'skip:component_valueSampledData': 1,
	'skip:component_valuePeriod': 1,
	'skip:panel_grouping': 4
};

test('the parts of a panel are counted by whether a value was sent', () => {
	assert.deepEqual(leftOut(reasons), { n: 5, noValue: 3, unread: 2, other: 0 });
	assert.deepEqual(leftOut(reasons, true), { n: 9, noValue: 3, unread: 2, other: 4 });
});

test('no reasons, or a withheld result, leaves nothing out', () => {
	for (const none of [undefined, null, {}, 'withheld', { duplicate: 2, context: 1 }, { 'skip:component_absent': '2' }, { 'skip:component_absent': -2 }, { 'skip:component_absent': 0 }, { 'skip:component_absent': NaN }, { 'skip:component_absent': Infinity }]) {
		assert.deepEqual(leftOut(none), { n: 0, noValue: 0, unread: 0, other: 0 }, JSON.stringify(none));
	}
});

test('already here is what was skipped and not left out, whatever a queued row counts as duplicate', () => {
	assert.equal(alreadyHere({ skipped: 11, reasons }), 2);
	assert.equal(alreadyHere({ skipped: 4, reasons: { duplicate: 4 } }), 4);
	assert.equal(alreadyHere({ skipped: 4 }), 4);
	assert.equal(alreadyHere({ skipped: 1, reasons }), 0, 'never less than none');
});
