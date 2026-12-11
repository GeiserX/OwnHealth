// The Genome screen's lab deliveries: plain words for every file role, test and problem in every
// language, sizes as labs state them, and no way to name a file's path.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { LANGS } from '../src/lib/i18n/langs.ts';
import { dict } from '../src/lib/i18n/dict.ts';
import {
	ASSAYS,
	PROBLEMS,
	ROLES,
	assayText,
	bytesText,
	canSave,
	problemText,
	reviewFits,
	reviewProblemText,
	roleText,
	storageText,
	suggestedDatasets
} from '../src/lib/logic/genome_deliveries.ts';

const tr = (table: Record<string, string>) => (k: string) => table[k] ?? k;
const tfOf = (t: (k: string) => string) => (k: string, vars: Record<string, string | number>) =>
	t(k).replace(/\{(\w+)\}/g, (_, v) => String(vars[v] ?? `{${v}}`));

test('every role, test, problem and check result has words in every language', () => {
	for (const l of LANGS) {
		const t = tr(l.table as unknown as Record<string, string>);
		for (const r of ROLES) assert.notEqual(roleText(r, t), r, `${l.code} role ${r}`);
		for (const a of ASSAYS) assert.notEqual(assayText(a, t), a.toUpperCase(), `${l.code} assay ${a}`);
		for (const p of PROBLEMS) assert.ok(t('gdl_pr_' + p) !== 'gdl_pr_' + p, `${l.code} problem ${p}`);
		for (const s of ['size_mismatch', 'checksum_mismatch', 'missing', 'unreachable']) assert.ok(problemText(s, t), `${l.code} ${s}`);
		for (const k of ['tl_ty_genome_delivery', 'tl_ty_genome_asset']) assert.ok(t(k) !== k, `${l.code} ${k}`);
	}
});

test('an unknown role or test shows as written, and a passed check has no problem words', () => {
	const t = tr(dict.en);
	assert.equal(roleText('methylation_calls', t), 'methylation_calls');
	assert.equal(assayText('rna', t), 'RNA');
	assert.equal(problemText('verified', t), null);
	assert.equal(problemText('unchecked', t), null);
});

test('a file is placed by its folder name only', () => {
	const en = tr(dict.en);
	const es = tr(dict.es);
	assert.equal(storageText({ storage: 'reference', root: 'lab' }, en, tfOf(en)), 'Kept in the “lab” folder');
	assert.equal(storageText({ storage: 'reference', root: 'lab' }, es, tfOf(es)), 'En la carpeta «lab»');
	assert.equal(storageText({ storage: 'managed', root: null }, en, tfOf(en)), 'Stored in OwnHealth');
	assert.equal(storageText({ storage: 'unavailable', root: null }, en, tfOf(en)), 'Not available here');
});

test('sizes use decimal units in the reader’s number format', () => {
	assert.equal(bytesText(0, 'en-GB'), '0 B');
	assert.equal(bytesText(999, 'en-GB'), '999 B');
	assert.equal(bytesText(1536, 'en-GB'), '1.5 KB');
	assert.equal(bytesText(98_400_000_000, 'en-GB'), '98.4 GB');
	assert.equal(bytesText(98_400_000_000, 'es-ES'), '98,4 GB');
	assert.equal(bytesText(null, 'en-GB'), null);
	assert.equal(bytesText(-1, 'en-GB'), null);
});

test('review problems name the file by label, then role; only refused problems block the save', () => {
	const en = tr(dict.en);
	const files = [
		{ key: 'bam', role: 'alignment', label: null },
		{ key: 'rep', role: 'report', label: 'Carrier report' }
	];
	assert.equal(reviewProblemText({ code: 'file_missing', key: 'bam' }, files, en, tfOf(en)), 'Alignment: not found in its folder.');
	assert.equal(reviewProblemText({ code: 'size_mismatch', key: 'rep' }, files, en, tfOf(en)), 'Carrier report: its size differs from the list.');
	assert.equal(reviewProblemText({ code: 'new_code' }, files, en, tfOf(en)), 'new_code');
	assert.equal(canSave([{ code: 'file_missing' }, { code: 'build_mismatch' }]), true);
	assert.equal(canSave([{ code: 'unknown_root' }]), false);
	assert.equal(canSave([{ code: 'already_imported' }]), false);
	assert.deepEqual(suggestedDatasets([{ id: 'a', suggested: true }, { id: 'b', suggested: false }]), ['a']);
});

test('a review stands only for the exact manifest text it checked', () => {
	const m = '{"schema":"ownhealth.genome-delivery/v1","subject":{"sample_id":"LN-1"}}';
	assert.equal(reviewFits(m, m), true);
	assert.equal(reviewFits(null, m), false, 'no review yet');
	assert.equal(reviewFits(m, m.replace('LN-1', 'LN-2')), false, 'edited after the review');
	assert.equal(reviewFits(m, m + ' '), false, 'even a trailing space is another manifest');
	assert.equal(reviewFits(m, ''), false);
});
