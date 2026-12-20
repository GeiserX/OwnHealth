// Stopping a supplement and deciding not to buy it again were two forms in two places. The "no longer
// taken" form of a supplement now carries the decision too, with the Supplements card's own fields.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { decisionOf, decisionReasonOf, stopDecision } from '../src/lib/logic/meds.ts';

test('a ticked supplement stop records "do not buy again", dated, with the reason', () => {
	const add = stopDecision('supplement', true, '  upset stomach ', '2026-03-01');
	assert.deepEqual(add, { decision: 'do_not_repurchase', decision_reason: 'upset stomach', decision_on: '2026-03-01' });
	assert.equal(decisionOf(add), 'do_not_repurchase');
	assert.equal(decisionReasonOf(add), 'upset stomach');
	assert.equal(stopDecision('supplement', true, '   ', '2026-03-01').decision_reason, null);
});

test('unticked, or on a medicine, the stored decision is left alone', () => {
	assert.deepEqual(stopDecision('supplement', false, 'x', '2026-03-01'), {});
	assert.deepEqual(stopDecision('medication', true, 'x', '2026-03-01'), {});
	assert.deepEqual(stopDecision(undefined, true, 'x', '2026-03-01'), {});
});

test('the stop form offers it only for a supplement, and sends it with the stop', () => {
	const src = readFileSync(new URL('../src/lib/components/ManualEntry.svelte', import.meta.url), 'utf8');
	assert.match(src, /const supplementStop = \$derived\(stopping && correcting\?\.detail\.kind === 'supplement'\);/);
	assert.match(src, /\{#if supplementStop\}\s*<label class="mecheck"><input type="checkbox" bind:checked=\{noRebuy\}/);
	assert.match(src, /\.\.\.body\(\),\s*\.\.\.\(supplementStop \? stopDecision\(correcting\.detail\.kind, noRebuy, noRebuyWhy, today\) : \{\}\),\s*reason: reason\.trim\(\)/);
});
