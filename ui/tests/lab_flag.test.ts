// A lab's flag letter reads as words in the status colours; a code with no words stays as printed.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { labFlag } from '../src/lib/logic/labflag.ts';
import { dict } from '../src/lib/i18n/dict.ts';

test('high, low and abnormal flags are out of range, N is in range', () => {
	assert.deepEqual(labFlag('H'), { status: 'out', key: 'flag_lab_high' });
	assert.deepEqual(labFlag('LL'), { status: 'out', key: 'flag_lab_low' });
	assert.deepEqual(labFlag(' a '), { status: 'out', key: 'flag_lab_abn' });
	assert.deepEqual(labFlag('N'), { status: 'ok', key: 'flag_lab_normal' });
});

test('an unknown or empty code has no words', () => {
	assert.equal(labFlag('POS'), null);
	assert.equal(labFlag(''), null);
	assert.equal(labFlag(null), null);
});

test('every flag word exists in English and Spanish', () => {
	for (const code of ['H', 'L', 'A', 'N']) {
		const k = labFlag(code)!.key as keyof typeof dict.en;
		assert.ok(dict.en[k] && dict.es[k], k);
	}
});
