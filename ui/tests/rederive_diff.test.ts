// rederive_diff review items ("Values changed after a terminology update"):
// parse the diff payload into per-document groups with old/new code, unit and canonical value,
// and a link to each biomarker's trend.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { rederiveDiff } from '../src/lib/logic/rederiveDiff.ts';
import { dict } from '../src/lib/i18n/dict.ts';
import { ca } from '../src/lib/i18n/ca.ts';
import { de } from '../src/lib/i18n/de.ts';
import { fr } from '../src/lib/i18n/fr.ts';
import { it } from '../src/lib/i18n/it.ts';
import { pt } from '../src/lib/i18n/pt.ts';

const item = (payload: Record<string, unknown>, kind = 'rederive_diff') => ({ kind, payload });

test('parses rederive_diff rows, groups them per document, and builds trend links', () => {
	const payload = {
		derivation_version: 'norm@2',
		rows: [
			{
				old: 'obs-old-1',
				new: 'obs-new-1',
				src: 'src-1',
				printed_name: 'Synthetic LDL',
				alias_group: 'ldl_c',
				document_id: 'doc-1',
				document_name: 'panel_alpha.pdf',
				effective_at: '2025-02-10T09:00:00Z',
				changed: {
					loinc: [null, '13457-7'],
					alias_group: ['unmapped:synthetic_ldl', 'ldl_c'],
					value_canonical: ['112', '2.896'],
					unit_canonical: ['mg/dL', 'mmol/L']
				}
			},
			{
				old: 'obs-old-2',
				new: 'obs-new-2',
				src: 'src-2',
				printed_name: 'Synthetic Glucose',
				alias_group: 'glucose',
				document_id: 'doc-1',
				document_name: 'panel_alpha.pdf',
				effective_at: '2025-02-10T09:00:00Z',
				changed: {
					unit_ucum: ['mg/dl', 'mg/dL']
				}
			},
			{
				old: 'obs-old-3',
				new: 'obs-new-3',
				src: 'src-3',
				printed_name: 'Synthetic Ferritin',
				alias_group: 'ferritin',
				document_id: 'doc-2',
				document_name: 'panel_beta.pdf',
				effective_at: '2025-03-01T08:00:00Z',
				changed: {
					interpretation: [null, 'N']
				}
			}
		]
	};

	const diff = rederiveDiff(item(payload));
	assert.ok(diff);
	assert.equal(diff.derivation_version, 'norm@2');
	assert.equal(diff.rows.length, 3);
	assert.deepEqual(diff.names, ['Synthetic LDL', 'Synthetic Glucose', 'Synthetic Ferritin']);
	assert.equal(diff.groups.length, 2);
	assert.equal(diff.groups[0].document_id, 'doc-1');
	assert.equal(diff.groups[0].document_name, 'panel_alpha.pdf');
	assert.equal(diff.groups[0].rows.length, 2);
	assert.equal(diff.groups[0].rows[0].trendHref, '/biomarkers?code=ldl_c');
	assert.deepEqual(diff.groups[0].rows[0].changes, [
		{ field: 'loinc', before: null, after: '13457-7' },
		{ field: 'alias_group', before: 'unmapped:synthetic_ldl', after: 'ldl_c' },
		{ field: 'unit_canonical', before: 'mg/dL', after: 'mmol/L' },
		{ field: 'value_canonical', before: '112', after: '2.896' }
	]);
	assert.equal(diff.groups[1].document_id, 'doc-2');
	assert.equal(diff.groups[1].rows[0].trendHref, '/biomarkers?code=ferritin');
});

test('falls back cleanly when a stored payload has only old, new, src and changed', () => {
	const diff = rederiveDiff(
		item({
			derivation_version: 'norm@1',
			rows: [
				{
					old: 'obs-1',
					new: 'obs-2',
					src: 'src-legacy',
					changed: {
						alias_group: ['unmapped:foo', 'hba1c'],
						loinc: [null, '4548-4']
					}
				}
			]
		})
	);
	assert.ok(diff);
	assert.equal(diff.rows.length, 1);
	assert.equal(diff.rows[0].name, 'hba1c');
	assert.equal(diff.rows[0].alias_group, 'hba1c');
	assert.equal(diff.rows[0].trendHref, '/biomarkers?code=hba1c');
	assert.equal(diff.groups.length, 1);
	assert.equal(diff.groups[0].src, 'src-legacy');
});

test('an item whose every proposal was held still opens, and shows the held rows apart from the changes', () => {
	const held = {
		old: 'obs-held-1',
		src: 'src-held',
		reason: 'implausible',
		printed_name: 'Synthetic Potassium',
		alias_group: 'potassium',
		document_id: 'doc-9',
		document_name: 'panel_gamma.pdf',
		changed: { value_canonical: ['4.1', '4100'] }
	};
	const only = rederiveDiff(item({ derivation_version: 'norm@3', held: [held] }));
	assert.ok(only, 'a held-only item has values to inspect');
	assert.equal(only.rows.length, 0);
	assert.equal(only.held.length, 1);
	assert.deepEqual(only.held[0].changes, [{ field: 'value_canonical', before: '4.1', after: '4100' }]);
	assert.equal(only.heldGroups[0].document_name, 'panel_gamma.pdf');
	assert.deepEqual(only.names, ['Synthetic Potassium']);

	const mixed = rederiveDiff(
		item({
			rows: [{ old: 'obs-a', new: 'obs-b', src: 'src-a', printed_name: 'Synthetic Sodium', changed: { unit_ucum: ['mmol/l', 'mmol/L'] } }],
			held: [held]
		})
	);
	assert.ok(mixed);
	assert.deepEqual(
		mixed.rows.map((r) => r.id),
		['obs-b']
	);
	assert.deepEqual(
		mixed.held.map((r) => r.id),
		['obs-held-1']
	);
	assert.ok(!mixed.groups.some((g) => g.rows.some((r) => r.id === 'obs-held-1')), 'a held row is never listed as a change');
});

test('tests are named in the language of the reader, and a result that may be of urine is kept apart', () => {
	const names = {
		wbc: { en: 'Leukocytes', es: 'Leucocitos' },
		rbc: { en: 'Erythrocytes', es: 'Hematíes' },
		urine_wbc_hpf: { en: 'Urine leukocytes per HPF', es: 'Leucocitos por campo' }
	};
	const kept = (old: string, reason: string, group: string, loinc: string) => ({
		old,
		reason,
		printed_name: 'Synthetic cells',
		alias_group: group,
		loinc,
		...(reason === 'implausible' ? { changed: { value_canonical: ['12', null] } } : {})
	});
	const payload = {
		group_names: names,
		rows: [
			{
				old: 'obs-1',
				new: 'obs-2',
				alias_group: 'urine_wbc_hpf',
				loinc: '5821-4',
				changed: { specimen: [null, 'Urine sed'], alias_group: ['wbc', 'urine_wbc_hpf'], loinc: ['6690-2', '5821-4'] }
			}
		],
		held: [
			kept('obs-3', 'implausible', 'rbc', '789-8'),
			kept('obs-4', 'specimen', 'wbc', '6690-2'),
			kept('obs-5', 'implausible', 'wbc', '6690-2'),
			kept('obs-5', 'specimen', 'wbc', '6690-2')
		]
	};
	const diff = rederiveDiff(item(payload), 'es');
	assert.ok(diff);
	assert.deepEqual(diff.rows[0].changes, [
		{ field: 'loinc', before: '6690-2', after: '5821-4' },
		{ field: 'alias_group', before: 'Leucocitos', after: 'Leucocitos por campo' },
		{ field: 'specimen', before: null, after: 'Urine sed' }
	]);
	assert.equal(diff.rows[0].trendHref, '/biomarkers?code=urine_wbc_hpf');
	assert.deepEqual(
		diff.held.map((r) => [r.id, r.changes.length]),
		[
			['obs-3', 1],
			['obs-5', 1]
		]
	);
	assert.deepEqual(
		diff.specimen.map((r) => [r.id, r.test, r.loinc, r.changes.length]),
		[
			['obs-4', 'Leucocitos', '6690-2', 0],
			['obs-5', 'Leucocitos', '6690-2', 0]
		]
	);
	// no list shows one result twice, and the line counts it once
	for (const groups of [diff.heldGroups, diff.specimenGroups]) {
		const ids = groups.flatMap((g) => g.rows.map((r) => r.id));
		assert.equal(new Set(ids).size, ids.length);
	}
	assert.equal(diff.kept, 3);
	// a language without a name, and a group without names
	assert.equal(rederiveDiff(item(payload), 'xx')?.specimen[0].test, 'Leukocytes');
	assert.equal(rederiveDiff(item({ ...payload, group_names: undefined }), 'es')?.specimen[0].test, 'wbc');
	// a notice with such results alone still opens
	assert.equal(rederiveDiff(item({ held: [payload.held[1]] }))?.specimen.length, 1);
});

test('the page puts each kept list under its own heading', () => {
	const page = readFileSync(new URL('../src/routes/import-review/+page.svelte', import.meta.url), 'utf8');
	assert.match(page, /heading: 'i2_rd_held_h', groups: rdiff\.heldGroups/);
	assert.match(page, /heading: 'i2_rd_specimen_h', groups: rdiff\.specimenGroups/);
	assert.match(page, /\{t\(kept\.heading\)\}/);
	for (const words of [dict.en, dict.es, ca, de, fr, it, pt] as Record<string, string>[]) {
		assert.ok(words.i2_rd_specimen_h && words.i2_rd_specimen_h !== words.i2_rd_held_h);
		assert.ok(words.i2_rd_f_specimen);
	}
});

test('a change of a range band or basis reads as text, never [object Object]', () => {
	const diff = rederiveDiff(
		item({
			rows: [
				{
					old: 'obs-1',
					new: 'obs-2',
					src: 'src-1',
					changed: {
						alias_group: ['ldl_c', 'ldl_c'],
						ref_applies: [null, { age_min: 18 }],
						ref_basis: [
							{ source: 'printed', unit: 'mg/dL', lang: 'es' },
							{ source: 'received', unit: 'mmol/L', lang: 'es', inactive: true }
						]
					}
				}
			]
		})
	);
	assert.ok(diff);
	const changes = diff.rows[0].changes;
	const of = (field: string) => changes.find((c) => c.field === field);
	assert.deepEqual(of('ref_applies'), { field: 'ref_applies', before: null, after: '≥18' });
	assert.deepEqual(of('ref_basis'), {
		field: 'ref_basis',
		before: 'mg/dL · printed',
		after: 'mmol/L · received · inactive'
	});
	assert.ok(!JSON.stringify(changes).includes('[object Object]'), JSON.stringify(changes));
	// the range fields follow the fields that name the analyte, in a fixed order
	assert.deepEqual(
		changes.map((c) => c.field),
		['alias_group', 'ref_applies', 'ref_basis']
	);
});

test('ignores other review kinds or empty payloads', () => {
	assert.equal(rederiveDiff(item({ rows: [{ old: 'a', new: 'b', changed: { loinc: [null, '1'] } }] }, 'job_failed')), null);
	assert.equal(rederiveDiff(item({})), null);
	assert.equal(rederiveDiff(item({ rows: [] })), null);
	assert.equal(rederiveDiff(item({ rows: [], held: [] })), null);
});

test('every rederive_diff UI label exists in en and es', () => {
	const en = dict.en as Record<string, string>;
	const es = dict.es as Record<string, string>;
	for (const k of [
		'i2_rd_t',
		'i2_rd_t_one',
		'i2_rd_open',
		'i2_rd_hide',
		'i2_rd_trend',
		'i2_rd_f_loinc',
		'i2_rd_f_alias_group',
		'i2_rd_f_unit_ucum',
		'i2_rd_f_unit_canonical',
		'i2_rd_f_value_canonical',
		'i2_rd_f_method',
		'i2_rd_f_interpretation',
		'i2_rd_f_ref_low',
		'i2_rd_f_ref_high',
		'i2_rd_f_ref_applies',
		'i2_rd_f_ref_basis',
		'i2_rd_held_t',
		'i2_rd_held_t_one',
		'i2_rd_held_h',
		'i2_rd_specimen_h',
		'i2_rd_f_specimen',
		'i2_rd_kept',
		'i2_rd_refused'
	]) {
		assert.ok(en[k] && es[k] && en[k] !== es[k], k);
	}
});
