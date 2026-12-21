// A held review row says why it waits, even when every check passed and the reason is only in `reasons`
// (a patient identity that does not match); a reason every row shares is said once for the document; the
// header box selects every row that is not quarantined.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { documentReasons, heldReasons, selectableRows } from '../src/lib/logic/inbox.ts';

const ok = [
	{ ok: true, reason: null },
	{ ok: true, reason: null }
];

test('a reason no failed check names is shown', () => {
	assert.deepEqual(heldReasons(['identity_mismatch'], ok), ['identity_mismatch']);
});

test('a reason a failed check already names is not shown twice', () => {
	assert.deepEqual(heldReasons(['implausible', 'identity_mismatch'], [{ ok: false, reason: 'implausible' }]), ['identity_mismatch']);
});

test('reasons with a line of their own are skipped, and repeats collapse', () => {
	assert.deepEqual(heldReasons(['not_grounded', 'loinc_unknown', 'loinc_unknown'], ok, ['not_grounded']), ['loinc_unknown']);
});

test('a document reason is one every row shares', () => {
	const rows = [{ reasons: ['identity_mismatch'] }, { reasons: ['identity_mismatch', 'implausible'] }];
	assert.deepEqual(documentReasons(rows), ['identity_mismatch']);
	assert.deepEqual(documentReasons([...rows, { reasons: [] }]), []);
	assert.deepEqual(documentReasons([]), []);
});

test('select all skips quarantined rows', () => {
	const rows = [
		{ id: 'a', reasons: [] },
		{ id: 'b', reasons: ['possible_injection'] },
		{ id: 'c', reasons: ['identity_mismatch'] }
	];
	assert.deepEqual(selectableRows(rows), ['a', 'c']);
});
