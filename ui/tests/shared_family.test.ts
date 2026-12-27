// Shared relatives from files (#305): the review page words each field the server offers, every unit
// the resolver knows has a label in every language, and an approval sends the choices with the digest
// the reviewer saw and the target they picked.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dict } from '../src/lib/i18n/dict.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';
import {
	FAMILY_KINDS,
	acceptEdits,
	adoptEdits,
	approvable,
	choicesAfterReload,
	conflictEdits,
	conflictSourceLabel,
	defaultChoices,
	defaultConflictChoices,
	droppedEdgeLabel,
	familyTitle,
	fieldKey,
	fieldValue,
	isFamilyKind,
	keepLocalEdits,
	latestOnly,
	previewNotices,
	reloadOnStale,
	showsTargetPicker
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
	assert.equal(fieldValue('condition:mi', { kind: 'mi', text: 'Heart attack', onset_age: 60 }, word), 'Heart attack (mi) · age 60');
	assert.notEqual(
		fieldValue('condition:22298006', { kind: 'mi', text: 'Heart attack', code: '22298006' }, word),
		fieldValue('condition:22298006', { kind: 'other', text: 'Heart attack', code: '22298006' }, word),
		'conditions with the same text and code but different kinds must read apart'
	);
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
	assert.deepEqual(defaultConflictChoices({ conflicts: [{ field: 'death', current: null, values: [1, 2] }] }), { death: 'keep' });
});

test('keep local and a conflict send the digest the reviewer saw, and nothing without one', () => {
	assert.deepEqual(keepLocalEdits({ keep_digest: 'k1', unavailable: true }), { keep_local: true, digest_seen: 'k1' });
	assert.equal(keepLocalEdits({ fields: [] }), null);
	assert.equal(keepLocalEdits(null), null);
	const conflict: FamilyPreview = { digest: 'c1', conflicts: [{ field: 'death', current: null, values: [1, 2] }] };
	assert.deepEqual(conflictEdits(conflict, { death: { value: 2 } }), { choices: { death: { value: 2 } }, digest_seen: 'c1' });
	assert.equal(conflictEdits({ conflicts: [] }, {}), null);
});

// #305 review, finding 15: preview A, select B, accept while B's preview loads; or A's reply lands
// after B's. The approval must never send A's target and digest under B.
test('an approval acts only on the newest preview of the selected target', () => {
	const a: FamilyPreview = { ancestor_id: 'a', digest: 'da', fields: [] };
	const b: FamilyPreview = { ancestor_id: 'b', digest: 'db', fields: [] };
	assert.equal(approvable(a, undefined, false), a, 'the suggestion, loaded');
	assert.equal(approvable(a, 'b', false), null, 'B selected, A shown');
	assert.equal(approvable(a, 'b', true), null, 'B on its way');
	assert.equal(approvable(b, 'b', true), null, 'a newer request is on its way');
	assert.equal(approvable(b, 'b', false), b);
	assert.equal(approvable({ ...b, unavailable: true }, 'b', false), null);
	const requests = latestOnly();
	const first = requests.start();
	const second = requests.start();
	assert.ok(!first(), 'the older reply is discarded');
	assert.ok(second());
});

test('a family item names the relative the file names, and other kinds are not family kinds', () => {
	assert.equal(familyTitle('family_link', { member: { display_name: 'Tomás Ortega' } }, null, word), `${en.i2_kind_family_link} · Tomás Ortega`);
	assert.equal(familyTitle('family_adopt', {}, null, word), en.i2_kind_family_adopt);
	assert.ok(isFamilyKind('family_conflict'));
	assert.ok(!isFamilyKind('family_proposal'));
});

// #305 review round 2, finding 4: an adoption sends the digest of the preview the reviewer saw, never
// a bare accept.
test('an adoption sends the digest and target of its preview, and nothing without one', () => {
	assert.deepEqual(adoptEdits({ ancestor_id: 'a', digest: 'd', fields: [] }), { digest_seen: 'd', ancestor_id: 'a' });
	assert.equal(adoptEdits({ unavailable: true, candidates: [] }), null);
	assert.equal(adoptEdits({ ancestor_id: 'a', fields: [] }), null);
	assert.equal(adoptEdits(null), null);
});

// #305 review round 2, finding 13: a sole visible candidate with no visible suggestion still gets a
// picker; a relink warning shows before approval even when no field changes; a stale approval asks
// for the preview again.
test('a sole candidate without a visible suggestion gets a picker', () => {
	const one = [{ id: 'b', display_name: null }];
	assert.equal(showsTargetPicker({ unavailable: true, candidates: one }), true);
	assert.equal(showsTargetPicker({ candidates: one, fields: [] }), true);
	// control: a suggestion the reviewer sees needs no picker for one candidate, two always get one
	assert.equal(showsTargetPicker({ ancestor_id: 'b', candidates: one, fields: [] }), false);
	assert.equal(showsTargetPicker({ ancestor_id: 'b', candidates: [...one, { id: 'c', display_name: null }] }), true);
	assert.equal(showsTargetPicker(null), false);
});

test('a relink warning shows before approval, with or without fields', () => {
	assert.deepEqual(previewNotices({ ancestor_id: 'a', digest: 'd', relinks: true, fields: [] }), ['i2_fs_relinks', 'i2_fs_no_fields']);
	const field = { field: 'notes', current: null, incoming: 'x', after: 'x' };
	assert.deepEqual(previewNotices({ ancestor_id: 'a', digest: 'd', relinks: true, fields: [field] }), ['i2_fs_relinks']);
	assert.deepEqual(previewNotices({ ancestor_id: 'a', digest: 'd', fields: [field] }), []);
	assert.deepEqual(previewNotices({ unavailable: true, relinks: true }), []);
	// a restoration shows no field and says so, instead of "nothing changes"
	assert.deepEqual(previewNotices({ ancestor_id: 'a', digest: 'd', restores: true, fields: [] }), ['i2_fs_restores']);
});

// #328 review round 14: an adoption that drops parent links says so before Accept, and only then
test('an adoption warns before approval only when it drops parent links', () => {
	const field = { field: 'notes', current: null, incoming: 'x', after: 'x' };
	const edge = { id: 'e', from_member_id: 'm', to_member_id: 'n', relationship: 'parent_of' };
	assert.deepEqual(previewNotices({ ancestor_id: 'a', digest: 'd', fields: [field], dropped_edges: [edge] }), ['i2_fs_drops_links']);
	assert.deepEqual(previewNotices({ ancestor_id: 'a', digest: 'd', fields: [field], dropped_edges: [] }), []);
	for (const l of LANGS) assert.ok((l.table as unknown as Record<string, string>).i2_fs_drops_links, l.code);
});

test('a stale approval asks for the preview again and still reports the error', async () => {
	let reloads = 0;
	const stale = Object.assign(new Error('changed'), { status: 409 });
	await assert.rejects(reloadOnStale(() => Promise.reject(stale), () => reloads++)(), /changed/);
	assert.equal(reloads, 1);
	// control: another failure and a success ask for nothing
	await assert.rejects(reloadOnStale(() => Promise.reject(Object.assign(new Error('no'), { status: 403 })), () => reloads++)());
	assert.equal(await reloadOnStale(() => Promise.resolve('ok'), () => reloads++)(), 'ok');
	assert.equal(reloads, 1);
});

// #305 review round 4: the attributes two files may differ in all show; a reload of the same
// decision keeps the reviewer's choices; an approval that hides the relative from some readers says
// so; every new line has its words in every language.
test('a condition shows every attribute two files may differ in', () => {
	const mi = { kind: 'mi', text: 'Heart attack', onset_age: 60 };
	assert.equal(fieldValue('condition:mi', { ...mi, onset_approx: true }, word), 'Heart attack (mi) · ~age 60');
	assert.equal(fieldValue('condition:mi', { ...mi, contributed_to_death: true }, word), `Heart attack (mi) · age 60 · ${en.i2_fs_contributed}`);
	assert.equal(fieldValue('condition:mi', { ...mi, contributed_to_death: false }, word), `Heart attack (mi) · age 60 · ${en.i2_fs_not_contributed}`);
	assert.equal(fieldValue('condition:mi', { kind: 'mi', text: 'Heart attack', source_note: 'per aunt' }, word), 'Heart attack (mi) · “per aunt”');
	// #328 review round 15: the same text with different codes reads as two values
	const a = fieldValue('condition:other', { kind: 'other', text: 'Condition', code: 'A' }, word);
	const b = fieldValue('condition:other', { kind: 'other', text: 'Condition', code: 'B' }, word);
	assert.notEqual(a, b, 'two codes, two choices');
	assert.equal(a, 'Condition (other) · A');
	assert.equal(fieldValue('condition:other', { kind: 'other', text: 'Condition', code_system: 'snomed', code: '22298006' }, word), 'Condition (other) · snomed 22298006');
	assert.equal(fieldValue('condition:other', { kind: 'other', text: 'Condition' }, word), 'Condition (other)', 'no code, text and kind');
	assert.notEqual(
		fieldValue('condition:mi', { ...mi, contributed_to_death: true }, word),
		fieldValue('condition:mi', mi, word),
		'two values that differ only in contributed_to_death read differently'
	);
});

test('a reload of the same decision keeps the choices, a new one starts over', () => {
	const field = { field: 'death', current: null, incoming: { date: '1952' }, after: { date: '1952' } };
	const a: FamilyPreview = { ancestor_id: 'a', digest: 'd1', fields: [field] };
	const kept = { death: 'keep' as const };
	assert.equal(choicesAfterReload(a, { ...a }, kept, false), kept, 'same target and digest');
	assert.deepEqual(choicesAfterReload(a, { ...a, digest: 'd2' }, kept, false), { death: 'take' }, 'the state changed');
	assert.deepEqual(choicesAfterReload(a, { ...a, ancestor_id: 'b' }, kept, false), { death: 'take' }, 'another target');
	assert.deepEqual(choicesAfterReload(null, a, kept, false), { death: 'take' }, 'the first preview');
	const c: FamilyPreview = { digest: 'c1', conflicts: [{ field: 'death', current: null, values: [1, 2] }] };
	const picked = { death: { value: 2 } };
	assert.equal(choicesAfterReload(c, { ...c }, picked, true), picked);
	assert.deepEqual(choicesAfterReload(c, { ...c, digest: 'c2' }, picked, true), { death: 'keep' });
	// control: a preview without a digest is never the same decision
	assert.deepEqual(choicesAfterReload({ fields: [field] }, { fields: [field] }, kept, false), { death: 'take' });
});

test('an approval that makes the relative sensitive says so, with or without fields', () => {
	assert.deepEqual(previewNotices({ ancestor_id: 'a', digest: 'd', restricts_access: true, fields: [] }), ['i2_fs_restricts', 'i2_fs_no_fields']);
	assert.deepEqual(previewNotices({ ancestor_id: 'a', digest: 'd', relinks: true, restricts_access: true, fields: [] }), [
		'i2_fs_relinks',
		'i2_fs_restricts',
		'i2_fs_no_fields'
	]);
	assert.deepEqual(previewNotices({ ancestor_id: 'a', digest: 'd', restricts_access: false, fields: [] }), ['i2_fs_no_fields']);
});

test('the new review lines have words in every language', () => {
	for (const key of [
		'i2_fs_failed',
		'i2_fs_restricts',
		'i2_fs_withheld_by',
		'i2_fs_contributed',
		'i2_fs_not_contributed',
		'i2_fs_unnamed_file',
		'i2_fs_edge_parent_of',
		'i2_fs_edge_self',
		'i2_fs_edge_unnamed',
		'i2_fs_edge_other',
		'retry'
	]) {
		for (const l of LANGS) {
			const table = l.table as unknown as Record<string, string>;
			assert.ok(table[key], `${l.code} ${key}`);
		}
	}
	assert.ok(en.i2_fs_withheld_by.includes('{field}') && en.i2_fs_withheld_by.includes('{value}'));
});

test('dropped adoption edges and unnamed conflict sources avoid raw ids and codes', () => {
	assert.equal(
		droppedEdgeLabel(
			{
				id: 'e1',
				from_member_id: '00000000-0000-0000-0000-000000000001',
				from_name: 'Tomás Ortega',
				to_member_id: '00000000-0000-0000-0000-000000000002',
				to_name: 'Elena Ortega',
				relationship: 'parent_of'
			},
			word
		),
		'Tomás Ortega · Parent of Elena Ortega'
	);
	assert.equal(
		droppedEdgeLabel(
			{
				id: 'e2',
				from_member_id: '00000000-0000-0000-0000-000000000001',
				from_name: null,
				to_member_id: null,
				to_name: null,
				relationship: 'parent_of'
			},
			word
		),
		'Unnamed relative · Parent of This profile'
	);
	assert.equal(conflictSourceLabel([{ filename: 'clinic.json' }, { filename: null }], word), 'clinic.json, Unnamed file');
});
