// Shared relatives from files (#305): the review page words each field the server offers, every unit
// the resolver knows has a label in every language, and an approval sends the choices with the digest
// the reviewer saw and the target they picked.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dict } from '../src/lib/i18n/dict.ts';
import { LANGS } from '../src/lib/i18n/langs.ts';
import {
	FAMILY_KINDS,
	acceptEdits,
	defaultChoices,
	defaultConflictChoices,
	familyTitle,
	fieldKey,
	fieldValue,
	isFamilyKind,
	keepLocalEdits
} from '../src/lib/logic/sharedFamily.ts';
import type { FamilyPreview } from '../src/lib/api/types.ts';

const en = dict.en as unknown as Record<string, string>;
const word = (key: string, vars: Record<string, string | number> = {}) => (en[key] ?? key).replace(/\{(\w+)\}/g, (_, k) => String(vars[k] ?? `{${k}}`));
const resolver = readFileSync(new URL('../../server/crates/ownhealth-core/src/family/resolve.rs', import.meta.url), 'utf8');

test('every unit the resolver names has a label in every language', () => {
	const units = [...resolver.matchAll(/Unit::\w+ => "(\w+)"/g)].map((m) => m[1]);
	assert.ok(units.includes('death') && units.length >= 8, `units read from resolve.rs: ${units}`);
	for (const field of [...units, 'condition:mi#2']) {
		for (const l of LANGS) {
			const table = l.table as unknown as Record<string, string>;
			assert.ok(table[fieldKey(field)], `${l.code} ${fieldKey(field)}`);
		}
	}
	for (const kind of FAMILY_KINDS) assert.ok(en['i2_kind_' + kind] && en['i2_fs_' + kind.slice(7) + '_d'], kind);
});

test('values read as a person reads them', () => {
	assert.equal(fieldValue('death', { date: '1951', precision: 'year' }, word), '1951');
	assert.equal(fieldValue('death', { date: '1951', age: 72 }, word), '1951 · age 72');
	assert.equal(fieldValue('born', null, word), word('i2_mc_empty'));
	assert.equal(fieldValue('condition:mi', { kind: 'mi', text: 'Heart attack', onset_age: 60 }, word), 'Heart attack · age 60');
	assert.equal(fieldValue('display_name', 'Tomás Ortega', word), 'Tomás Ortega');
	assert.equal(fieldKey('condition:mi#2'), 'i2_fs_f_condition');
});

test('an approval sends the choices, the digest seen and the chosen target', () => {
	const preview: FamilyPreview = {
		ancestor_id: 'a1',
		digest: 'd1',
		fields: [
			{ field: 'death', current: { date: '1951' }, incoming: { date: '1952' }, after: { date: '1952' } },
			{ field: 'notes', current: null, incoming: 'x', after: 'x' }
		]
	};
	const choices = defaultChoices(preview);
	assert.deepEqual(choices, { death: 'take', notes: 'take' });
	choices.death = 'keep';
	assert.deepEqual(acceptEdits(preview, choices), { choices: { death: 'keep', notes: 'take' }, digest_seen: 'd1', ancestor_id: 'a1' });
	// control: a preview with no target sends no ancestor_id, so the server refuses instead of guessing
	assert.deepEqual(acceptEdits({ fields: [] }, {}), { choices: {} });
	assert.deepEqual(keepLocalEdits(), { keep_local: true });
	assert.deepEqual(defaultConflictChoices({ conflicts: [{ field: 'death', current: null, values: [1, 2] }] }), { death: 'keep' });
});

test('a family item names the relative the file names, and other kinds are not family kinds', () => {
	assert.equal(familyTitle('family_link', { member: { display_name: 'Tomás Ortega' } }, null, word), `${en.i2_kind_family_link} · Tomás Ortega`);
	assert.equal(familyTitle('family_adopt', {}, null, word), en.i2_kind_family_adopt);
	assert.ok(isFamilyKind('family_conflict'));
	assert.ok(!isFamilyKind('family_proposal'));
});
