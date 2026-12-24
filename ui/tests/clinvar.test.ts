// Unit tests for the ClinVar helpers: the Settings card (logic/inbox.ts), what the switch shows before the
// household has its source and what a save sends, and the Genome subtitle's release (logic/genome.ts).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { CLINVAR_WAITS, clinvarConfig, clinvarNote, clinvarOn, clinvarWaits } from '../src/lib/logic/inbox.ts';
import { releaseParts } from '../src/lib/logic/genome.ts';

test('before the first genome the switch shows the default: on, except in the demo', () => {
	assert.equal(clinvarOn(null, false), true);
	assert.equal(clinvarOn(null, true), false);
	assert.equal(clinvarOn({ enabled: false }, false), false);
	assert.equal(clinvarOn({ enabled: true }, true), true);
});

test('the demo never says the check turns on by itself, since there it stays off', async () => {
	const { dict } = await import('../src/lib/i18n/dict.ts');
	assert.equal(clinvarNote(false), 'gen_cv_set_auto');
	assert.equal(clinvarNote(true), 'gen_cv_set_demo');
	for (const lang of ['en', 'es'] as const) {
		const table = dict[lang] as Record<string, string>;
		for (const k of ['gen_cv_set_d', 'gen_cv_set_auto', 'gen_cv_set_demo']) assert.ok(table[k], `${lang} ${k}`);
		assert.ok(!/by itself|sola/.test(table.gen_cv_set_d), table.gen_cv_set_d);
	}
});

test('a save keeps a mirror set through the API unless a path is typed', () => {
	const mirror = { url: 'http://mirror.lan/clinvar.vcf.gz', allow_private: true };
	assert.deepEqual(clinvarConfig('', mirror), mirror);
	assert.deepEqual(clinvarConfig('  ', { url: 'https://mirror.example/c.vcf.gz' }), { url: 'https://mirror.example/c.vcf.gz' });
	assert.deepEqual(clinvarConfig(' /srv/c.vcf.gz ', mirror), { path: '/srv/c.vcf.gz' });
	assert.deepEqual(clinvarConfig('', { path: '/srv/old.vcf' }), {});
	assert.deepEqual(clinvarConfig('', undefined), {});
});

test('a check that waits for the older release says so, and says before a save that NCBI is contacted', async () => {
	const rust = await readFile(new URL('../../server/crates/ownhealth-genome/src/clinvar_fetch.rs', import.meta.url), 'utf8');
	assert.ok(rust.includes(`"${CLINVAR_WAITS}"`), 'the text of the server');
	assert.equal(clinvarWaits({ consecutive_failures: 1, last_error: CLINVAR_WAITS }), true);
	assert.equal(clinvarWaits({ consecutive_failures: 0, last_error: CLINVAR_WAITS }), false);
	assert.equal(clinvarWaits({ consecutive_failures: 2, last_error: 'clinvar: no route' }), false);
	const { dict } = await import('../src/lib/i18n/dict.ts');
	for (const lang of ['en', 'es'] as const) {
		const table = dict[lang] as Record<string, string>;
		assert.match(table.gen_cv_set_older_d, /NCBI/, lang);
	}
	// the note names NCBI, the public file name as the only content, and every genome of the household
	const says = {
		dict: [/covers every genome in the household/, /todos los genomas de la casa/],
		ca: [/tots els genomes de la casa/],
		de: [/alle Genome im Haushalt/],
		fr: [/tous les génomes du foyer/],
		it: [/tutti i genomi della famiglia/],
		pt: [/todos os genomas da família/]
	};
	for (const [file, all] of Object.entries(says)) {
		const text = await readFile(new URL(`../src/lib/i18n/${file}.ts`, import.meta.url), 'utf8');
		const notes = [...text.matchAll(/gen_cv_set_older_d: "([^"]*)"/g)].map((m) => m[1]);
		assert.equal(notes.length, all.length, file);
		notes.forEach((note, n) => {
			assert.match(note, all[n], file);
			assert.match(note, /NCBI/, file);
		});
	}
	const card = await readFile(new URL('../src/lib/components/ClinvarSwitch.svelte', import.meta.url), 'utf8');
	assert.ok(card.indexOf('gen_cv_set_older_d') < card.indexOf('gen_cv_set_older_go'), 'the note stands before the button');
});

test('the Genome subtitle names the ClinVar release in use, also when the genome file names none', () => {
	assert.deepEqual(releaseParts({ clinvar: '2026-09-28', cpic: '2026-09' }, null), ['ClinVar 2026-09-28', 'CPIC 2026-09']);
	assert.deepEqual(releaseParts({ clinvar: '2026-09-28', cpic: '2026-09' }, '2026-10-05'), ['ClinVar 2026-10-05', 'CPIC 2026-09']);
	assert.deepEqual(releaseParts({ cpic: '2026-09', clinvar: '2026-09-28' }, '2026-10-05'), ['CPIC 2026-09', 'ClinVar 2026-10-05']);
	assert.deepEqual(releaseParts({ cpic: '2026-09' }, '2026-10-05'), ['CPIC 2026-09', 'ClinVar 2026-10-05']);
	assert.deepEqual(releaseParts({ cpic: '2026-09', pharmcat: '3.4.0' }, null), ['CPIC 2026-09']);
	assert.deepEqual(releaseParts({}, null), []);
});
