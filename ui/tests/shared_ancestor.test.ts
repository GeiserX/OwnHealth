// Shared ancestors for a person with a mouse: dates stay as exact as a person knows them, each fact
// says where it comes from and how it stands, and a save that lost a race is merged field by field
// instead of being thrown away. Names are invented.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dict } from '../src/lib/i18n/dict.ts';
import { LANGS } from '../src/lib/i18n/langs.ts';
import {
	assertionChoices,
	claimText,
	compareEdits,
	composeDate,
	dateIsReal,
	dateText,
	editFieldKey,
	editValueText,
	factsOf,
	mergeEdits,
	precisionOf,
	sourceText,
	splitDate,
	standing,
	valueText,
	EDIT_FIELDS
} from '../src/lib/logic/sharedAncestor.ts';

const en = dict.en as Record<string, string>;
const word = (k: string, v?: Record<string, string | number>) => {
	let s = en[k] ?? k;
	for (const [n, x] of Object.entries(v ?? {})) s = s.replaceAll(`{${n}}`, String(x));
	return s;
};

test('a date keeps the precision it was given, never an invented month or day', () => {
	assert.equal(composeDate(1879, '', null), '1879');
	assert.equal(composeDate(1879, '03', null), '1879-03');
	assert.equal(composeDate(1879, '03', 2), '1879-03-02');
	assert.equal(composeDate(null, '03', 2), null);
	assert.deepEqual(splitDate('1879-03'), { year: 1879, month: '03', day: null });
	assert.deepEqual(splitDate(null, 1901), { year: 1901, month: '', day: null });
	assert.equal(precisionOf('1879'), 'year');
	assert.equal(precisionOf('1879-03'), 'month');
	assert.equal(precisionOf('1879-03-02'), 'day');
	assert.equal(precisionOf(null), null);
	assert.ok(dateIsReal('1880-02-29'));
	assert.ok(!dateIsReal('1879-04-31'));
	assert.equal(dateText('1879', 'en-GB'), '1879');
	assert.equal(dateText('1879-03', 'en-GB'), 'March 1879');
	assert.equal(dateText('1879-03-02', 'en-GB'), '2 March 1879');
	assert.equal(dateText('1879-03', 'es-ES'), 'marzo de 1879');
});

test('an uncertain date says how exact it is, plainly', () => {
	assert.equal(valueText('born', { date: '1879-03', precision: 'month', year: 1879 }, word, 'en-GB'), 'March 1879 · month and year only');
	assert.equal(valueText('death', { date: '1948', precision: 'year', age: 69 }, word, 'en-GB'), '1948 · year only · age 69');
	assert.equal(valueText('death', { date: '1948-05-02', precision: 'day' }, word, 'en-GB'), '2 May 1948');
	assert.equal(valueText('sex_at_birth', 'female', word, 'en-GB'), en.i2_sex_f);
	assert.equal(valueText('notes', 'From the parish register.', word, 'en-GB'), 'From the parish register.');
});

test('each fact says where its value comes from and how it stands, worst first', () => {
	assert.equal(sourceText({ from: 'person', files: 0 }, word), 'entered by a person');
	assert.equal(sourceText({ from: 'files', files: 1 }, word), 'from 1 file');
	assert.equal(sourceText({ from: 'files', files: 3 }, word), 'from 3 files');
	const claim = (assertion: 'reported' | 'documented' | 'disputed') => ({ id: 'c', unit: 'born', assertion, document_id: null, filename: null, note: null, added_by_name: null, added_at: '' });
	assert.equal(standing({ claims: [], conflict: null }), null);
	assert.equal(standing({ claims: [claim('reported')], conflict: null }), 'reported');
	assert.equal(standing({ claims: [claim('reported'), claim('documented')], conflict: null }), 'documented');
	const twoValues = { values: [{ value: '1879', files: 1, shown: true }, { value: '1880', files: 1, shown: false }], withheld_by: null };
	assert.equal(standing({ claims: [claim('documented')], conflict: twoValues }), 'conflict');
	assert.equal(standing({ claims: [claim('documented'), claim('disputed')], conflict: twoValues }), 'disputed');
	assert.equal(claimText({ assertion: 'documented', filename: 'register-1879.pdf', note: null }, word), 'Documented by register-1879.pdf');
	assert.equal(claimText({ assertion: 'disputed', filename: null, note: 'A letter gives 1880.' }, word), 'Disputed: A letter gives 1880.');
	assert.deepEqual(assertionChoices(false), ['reported', 'disputed']);
	assert.deepEqual(assertionChoices(true), ['documented', 'reported', 'disputed']);
});

const base = {
	display_name: 'Ansel Valegrove',
	sex_at_birth: 'male' as const,
	born_year: 1879,
	born_date: '1879-03',
	death_age: null,
	death_date: '1948',
	notes: 'From the parish register.',
	conditions: [{ kind: 'mi', text: null, onset_age: 60, onset_approx: true }]
};

test('a save that lost a race keeps both people’s changes and asks only where they clash', () => {
	const before = factsOf(base);
	// I corrected the birth month and the notes; they corrected the birth month too and the death year
	const mine = factsOf({ ...base, born_date: '1879-04', notes: 'Register and census.' });
	const theirs = factsOf({ ...base, born_date: '1879-05', death_date: '1949' });
	const cmp = compareEdits(before, mine, theirs);
	assert.deepEqual(
		cmp.clashes.map((c) => [c.field, c.mine, c.theirs]),
		[['born_date', '1879-04', '1879-05']]
	);
	assert.deepEqual(cmp.theirsOnly, ['death_date']);
	assert.deepEqual(cmp.mineOnly, ['notes']);
	const keepMine = mergeEdits(before, mine, theirs, { born_date: true });
	assert.equal(keepMine.born_date, '1879-04');
	assert.equal(keepMine.death_date, '1949', 'their other change stays');
	assert.equal(keepMine.notes, 'Register and census.', 'my other change stays');
	const keepTheirs = mergeEdits(before, mine, theirs, { born_date: false });
	assert.equal(keepTheirs.born_date, '1879-05');
	assert.equal(keepTheirs.notes, 'Register and census.');
	// the same new value on both sides is no clash
	const same = compareEdits(before, factsOf({ ...base, notes: 'X' }), factsOf({ ...base, notes: 'X' }));
	assert.deepEqual(same.clashes, []);
	// a condition list compares by its content, not by object identity
	assert.equal(factsOf(base).conditions, factsOf({ ...base, conditions: [{ ...base.conditions[0] }] }).conditions);
	assert.equal(editValueText('born_date', '1879-04', word, 'en-GB'), 'April 1879 · month and year only');
	assert.equal(editValueText('notes', '', word, 'en-GB'), en.i2_mc_empty);
	assert.equal(editValueText('conditions', factsOf(base).conditions, word, 'en-GB'), 'mi');
});

test('every word the shared view and the clash list use exists in every language', () => {
	const keys = new Set<string>();
	for (const f of EDIT_FIELDS) keys.add(editFieldKey(f));
	for (const a of ['reported', 'documented', 'disputed']) {
		keys.add(`sa_as_${a}`);
		keys.add(`sa_claim_${a}`);
		keys.add(`sa_claim_${a}_file`);
		keys.add(`sa_stand_${a}`);
	}
	for (const k of ['sa_stand_conflict', 'sa_prec_year', 'sa_prec_month', 'sa_op_set', 'sa_op_clear', 'sa_op_choose', 'sa_op_release']) keys.add(k);
	const src = ['../src/lib/components/SharedAncestor.svelte', '../src/lib/components/Pedigree.svelte', '../src/lib/logic/sharedAncestor.ts']
		.map((f) => readFileSync(new URL(f, import.meta.url), 'utf8'))
		.join('\n');
	for (const m of src.matchAll(/['"](sa_[a-z_]+[a-z])['"]/g)) keys.add(m[1]);
	assert.ok(keys.size > 60, `found ${keys.size}`);
	for (const l of LANGS) {
		const table = l.table as Record<string, string>;
		for (const k of keys) assert.ok(table[k]?.trim(), `${l.code} lacks ${k}`);
	}
});

test('the drawer sends dates with their precision, shares a new relative only when deceased, and guards a shared edit', () => {
	const src = readFileSync(new URL('../src/lib/components/Pedigree.svelte', import.meta.url), 'utf8');
	assert.match(src, /born_precision: precisionOf\(born\)/);
	assert.match(src, /death_precision: precisionOf\(death\)/);
	assert.match(src, /d\.shared && d\.deceased \? \{ shared: true/);
	assert.match(src, /shared_revision: m\?\.shared_revision/);
	assert.match(src, /compareEdits\(before, mine, factsOf\(fresh\)\)/);
});
