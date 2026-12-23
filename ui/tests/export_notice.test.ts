// The note next to the export button: what the ZIP leaves out while the sensitive-genome switch is off (#562).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { dict } from '../src/lib/i18n/dict.ts';
import { LANGS } from '../src/lib/i18n/langs.ts';
import { exportLeavesOutGenome } from '../src/lib/logic/people.ts';

test('the ZIP leaves genome data out while the switch is off, and always for a minor', () => {
	assert.equal(exportLeavesOutGenome({ genome_sensitive_ui: false, is_minor: false }), true);
	assert.equal(exportLeavesOutGenome({ genome_sensitive_ui: true, is_minor: false }), false);
	assert.equal(exportLeavesOutGenome({ genome_sensitive_ui: false, is_minor: true }), true);
	assert.equal(exportLeavesOutGenome({ genome_sensitive_ui: true, is_minor: true }), true);
});

test('every language names the switch and its group, and the row no longer promises every file', () => {
	const en = dict.en as Record<string, string>;
	for (const { code, table } of LANGS) {
		const d = table as Record<string, string>;
		assert.ok(d.st_export_gap && !/[{}]/.test(d.st_export_gap), `${code}: ${d.st_export_gap}`);
		assert.ok(d.st_export_gap_fix?.includes('{switch}') && d.st_export_gap_fix.includes('{group}'), `${code}: ${d.st_export_gap_fix}`);
		if (code !== 'en') assert.ok(d.st_export_gap !== en.st_export_gap && d.st_export_gap_fix !== en.st_export_gap_fix, code);
		assert.doesNotMatch(d.st_export_d, /\b(every|todos|jede|tous|tutti|tots)\b/, code);
	}
});
