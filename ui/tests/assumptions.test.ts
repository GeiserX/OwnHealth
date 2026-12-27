// #452: a lab value judged on the general range because no pregnancy was recorded says so next to its
// status, in every language, with a link to where a pregnancy is recorded.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { ASSUMPTIONS, ASSUMPTION_FIX, assumed } from '../src/lib/logic/assumptions.ts';
import { KINDS } from '../src/routes/health-log/kinds.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';

const src = (p: string) => readFileSync(new URL(`../src/${p}`, import.meta.url), 'utf8');

test('a reading names only the assumptions the page has words for', () => {
	assert.deepEqual(assumed(['not_pregnant']), ['not_pregnant']);
	assert.deepEqual(assumed(['a_code_from_a_newer_server', 'not_pregnant', 'not_pregnant']), ['not_pregnant']);
	assert.deepEqual(assumed(['a_code_from_a_newer_server']), []);
	assert.deepEqual(assumed([]), []);
	assert.deepEqual(assumed(undefined), []);
	assert.deepEqual(assumed(null), []);
});

test('every assumption has its sentence, its link text and its badge in every language', () => {
	for (const l of LANGS) {
		const table = l.table as Record<string, string>;
		for (const a of ASSUMPTIONS) for (const k of [`as_${a}`, `as_${a}_fix`, `as_${a}_b`]) assert.ok(table[k]?.trim(), `${l.code} ${k}`);
	}
});

test('the not-pregnant link opens the Pregnancies card of the Health log', () => {
	assert.ok(KINDS.some((k) => k.kind === 'pregnancy_episode'), 'the Health log has a pregnancy kind');
	assert.equal(ASSUMPTION_FIX.not_pregnant, '/health-log#hl-pregnancy_episode');
	// the card heading carries the id the link points at
	assert.match(src('routes/health-log/LogCard.svelte'), /<h2 id=\{'hl-' \+ spec\.kind\}>/);
});

test('the note shows beside the status on the Biomarkers list and detail and on the dashboard rows', () => {
	const bio = src('routes/biomarkers/+page.svelte');
	// list: the dashboard's status, with what that status assumed
	assert.match(bio, /s\.markers\.map\(\(m\) => \[m\.alias_group, m\.assumptions\] as const\)/);
	assert.match(bio, /hasData=\{true\} \/><AssumedNote compact list=\{assumedOf\.get\(g\.latest\.alias_group\)\} \/>/);
	// detail: the full sentence and link under the status of the last value
	assert.match(bio, /<AssumedNote list=\{marker \? marker\.assumptions : \(last\.status && last\.status !== 'nodata'\) \|\| last\.flag \? last\.assumptions : null\} \/>/);
	// each value in the table, beside its own status
	assert.match(bio, /<StatusChip status=\{p\.status\} \/><AssumedNote compact list=\{p\.assumptions\} \/>/);
	assert.match(src('routes/+page.svelte'), /<AssumedNote compact list=\{m\.assumptions\} \/>/);
	const note = src('lib/components/AssumedNote.svelte');
	assert.match(note, /href=\{ASSUMPTION_FIX\[a\]\}/);
	assert.match(note, /assumed\(list\)/);
});

test('a Biomarkers flag shown in place of a status says what it assumed', () => {
	const bio = src('routes/biomarkers/+page.svelte');
	// list: no dashboard status, so the result's own flag and that result's assumption
	assert.match(bio, /\{:else if g\.latest\.interpretation\}<LabFlagChip code=\{g\.latest\.interpretation\} \/><AssumedNote compact list=\{g\.latest\.assumptions\} \/>/);
	// detail: the last value's flag, under the same condition that shows its chip
	assert.match(bio, /<AssumedNote list=\{marker \? [^}]*\|\| last\.flag \? last\.assumptions : null\} \/>/);
	// table: each value's flag
	assert.match(bio, /\{:else if p\.flag\}<LabFlagChip code=\{p\.flag\} \/><AssumedNote compact list=\{p\.assumptions\} \/>/);
});
