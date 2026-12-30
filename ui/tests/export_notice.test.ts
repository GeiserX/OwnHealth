// The note next to the export button: what the ZIP leaves out while the sensitive-genome switch is off (#562),
// or while the reader's own access does not open the genome data.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { dict } from '../src/lib/i18n/dict.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';
import { exportGap } from '../src/lib/logic/people.ts';

const ALL = ['read:summary', 'read:genome', 'read:genome_raw', 'read:sensitive'];
const gap = (genome_sensitive_ui: boolean, is_minor = false, own_scopes = ALL) => exportGap({ genome_sensitive_ui, is_minor, own_scopes });
const without = (scope: string) => ALL.filter((s) => s !== scope);

test('an adult with full access: the switch alone decides, and the note says where it is', () => {
	assert.deepEqual(gap(false), { note: 'st_export_gap', fix: true });
	assert.equal(gap(true), null);
});

test('a minor: the ZIP never has the data, and the switch cannot change that', () => {
	for (const on of [false, true]) assert.deepEqual(gap(on, true), { note: 'st_export_gap', fix: false });
});

test('closed access keeps the note with the switch on, and never sends the reader to a switch that is not enough', () => {
	for (const scope of ['read:genome', 'read:sensitive'])
		for (const on of [false, true]) assert.deepEqual(gap(on, false, without(scope)), { note: 'st_export_gap', fix: false }, scope);
	// the findings are in the ZIP, so the note names only the files
	assert.deepEqual(gap(true, false, without('read:genome_raw')), { note: 'st_export_gap_files', fix: false });
	assert.deepEqual(gap(false, false, without('read:genome_raw')), { note: 'st_export_gap', fix: false });
});

test('emergency access opens the data in the app and adds nothing to the ZIP, so the note stays', () => {
	const open = { genome_sensitive_ui: true, is_minor: false, scopes: ALL };
	assert.deepEqual(exportGap({ ...open, own_scopes: without('read:genome') }), { note: 'st_export_gap', fix: false });
	assert.deepEqual(exportGap({ ...open, own_scopes: without('read:genome_raw') }), { note: 'st_export_gap_files', fix: false });
	assert.deepEqual(exportGap({ ...open, own_scopes: [] }), { note: 'st_export_gap', fix: false });
});

test('every language names the switch and its group, and the row no longer promises every file', () => {
	const en = dict.en as Record<string, string>;
	for (const { code, table } of LANGS) {
		const d = table as Record<string, string>;
		for (const k of ['st_export_gap', 'st_export_gap_files']) {
			assert.ok(d[k] && !/[{}]/.test(d[k]), `${code}: ${d[k]}`);
			if (code !== 'en') assert.notEqual(d[k], en[k], code);
		}
		assert.ok(d.st_export_gap_fix?.includes('{switch}') && d.st_export_gap_fix.includes('{group}'), `${code}: ${d.st_export_gap_fix}`);
		if (code !== 'en') assert.notEqual(d.st_export_gap_fix, en.st_export_gap_fix, code);
		assert.doesNotMatch(d.st_export_d, /\b(every|todos|jede|tous|tutti|tots)\b/, code);
	}
});
