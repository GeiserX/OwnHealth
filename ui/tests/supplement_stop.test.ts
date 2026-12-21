// Stopping a supplement and deciding not to buy it again were two forms in two places. The "no longer
// taken" form of a supplement now carries the decision too, with the Supplements card's own fields.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { decisionOf, decisionReasonOf, stopDecision, stopPrefill } from '../src/lib/logic/meds.ts';

test('a ticked supplement stop records "do not buy again", dated, with the reason', () => {
	const sup = { kind: 'supplement' };
	const add = stopDecision(sup, true, '  upset stomach ', '2026-03-01');
	assert.deepEqual(add, { decision: 'do_not_repurchase', decision_reason: 'upset stomach', decision_on: '2026-03-01' });
	assert.equal(decisionOf(add), 'do_not_repurchase');
	assert.equal(decisionReasonOf(add), 'upset stomach');
	assert.equal(stopDecision(sup, true, '   ', '2026-03-01').decision_reason, null);
});

test('unticked, or on a medicine, the stored decision is left alone', () => {
	assert.deepEqual(stopDecision({ kind: 'supplement' }, false, 'x', '2026-03-01'), {});
	assert.deepEqual(stopDecision({ kind: 'supplement', decision: 'keep', decision_on: '2025-01-01' }, false, 'x', '2026-03-01'), {});
	assert.deepEqual(stopDecision({ kind: 'medication' }, true, 'x', '2026-03-01'), {});
	assert.deepEqual(stopDecision({}, true, 'x', '2026-03-01'), {});
});

test('a "not buying it again" already recorded opens ticked with its reason, and keeps its day unless changed', () => {
	const stored = { kind: 'supplement', decision: 'do_not_repurchase', decision_reason: { text: 'upset stomach' }, decision_on: '2025-11-02' };
	assert.deepEqual(stopPrefill(stored), { noRebuy: true, why: 'upset stomach' });
	assert.deepEqual(stopPrefill({ kind: 'supplement', decision: 'keep', decision_reason: 'fine' }), { noRebuy: false, why: '' });
	assert.deepEqual(stopPrefill({ kind: 'medication', decision: 'do_not_repurchase', decision_reason: 'x' }), { noRebuy: false, why: '' });
	// left as it was: nothing sent, so the stored reason and day stay
	assert.deepEqual(stopDecision(stored, true, ' upset stomach ', '2026-03-01'), {});
	// a new reason is a new decision, dated the day it is saved
	assert.deepEqual(stopDecision(stored, true, 'too dear', '2026-03-01'), { decision: 'do_not_repurchase', decision_reason: 'too dear', decision_on: '2026-03-01' });
	assert.deepEqual(stopDecision(stored, true, '', '2026-03-01'), { decision: 'do_not_repurchase', decision_reason: null, decision_on: '2026-03-01' });
	// unticked, the person no longer says "not buying it again": the supplement is stopped from today
	assert.deepEqual(stopDecision(stored, false, 'upset stomach', '2026-03-01'), { decision: 'stop', decision_reason: null, decision_on: '2026-03-01' });
});

test('the stop form offers it only for a supplement, and sends it with the stop', () => {
	const src = readFileSync(new URL('../src/lib/components/ManualEntry.svelte', import.meta.url), 'utf8');
	assert.match(src, /const supplementStop = \$derived\(stopping && correcting\?\.detail\.kind === 'supplement'\);/);
	assert.match(src, /\{#if supplementStop\}\s*<label class="mecheck"><input type="checkbox" bind:checked=\{noRebuy\}/);
	// dated when it is saved, not when the form opened
	assert.match(src, /\.\.\.body\(\),\s*\.\.\.\(supplementStop \? stopDecision\(correcting\.detail, noRebuy, noRebuyWhy, todayIso\(\)\) : \{\}\),\s*reason: reason\.trim\(\)/);
	assert.match(src, /stopping && correcting \? stopPrefill\(correcting\.detail\)/);
	assert.match(src, /let noRebuy = \$state\(prefill\.noRebuy\);\s*let noRebuyWhy = \$state\(prefill\.why\);/);
	// the reason is locked with the box while the save runs
	assert.match(src, /bind:value=\{noRebuyWhy\} maxlength="500" disabled=\{busy\}/);
});
