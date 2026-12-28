// Text a reader sees in their own language (#483, #484, #485): every key a component asks for exists, the
// server refusals and the pedigree conflict have their own sentence, and counts of one read as one.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { dict } from '../src/lib/i18n/dict.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';
import { errKey } from '../src/lib/logic/errors.ts';
import { pluralKey } from '../src/lib/logic/plural.ts';

const root = new URL('../src/', import.meta.url).pathname;
const src = (p: string) => readFileSync(join(root, p), 'utf8');
const has = (k: string) => k in dict.en;

function files(dir: string): string[] {
	return readdirSync(dir).flatMap((n) => {
		const p = join(dir, n);
		return statSync(p).isDirectory() ? files(p) : /\.(svelte|ts)$/.test(n) && !/\/i18n\//.test(p) ? [p] : [];
	});
}

/** Every whole literal key looked up with t('…'), tf('…') or tp('…') that no table has, as 'file: key'
 *  (a key built at run time, t('med_st_' + status), is not a literal key and is left out). */
function unknownKeys(sources: [string, string][]): string[] {
	const out: string[] = [];
	for (const [name, text] of sources)
		for (const m of text.matchAll(/(?<![\w.$])(?:t|tf|tp)\('([a-z][a-z0-9_]*)'\s*[,)]/g)) if (!has(m[1])) out.push(`${name}: ${m[1]}`);
	return out;
}

test('every literal key a component asks for is in the dictionary', () => {
	const all = files(root).map((p) => [p.slice(root.length), readFileSync(p, 'utf8')] as [string, string]);
	const calls = all.reduce((n, [, text]) => n + [...text.matchAll(/(?<![\w.$])(?:t|tf|tp)\('[a-z]/g)].length, 0);
	assert.ok(all.length > 150 && calls > 2000, `read ${all.length} files, ${calls} lookups`);
	assert.deepEqual(unknownKeys(all), []);
});

test('control: a lookup of a key no table has is caught, and lookups through other names are not', () => {
	assert.deepEqual(unknownKeys([['x.svelte', "{t('save')} {tf('fam_save', {})} {st('nope')} {x.t('nope')} {t('med_st_' + s)}"]]), ['x.svelte: save']);
});

test('the Family rename buttons and the cycle date error use keys every table has', () => {
	const fam = src('routes/family/+page.svelte');
	assert.doesNotMatch(fam, /t\('(save|cancel)'\)/);
	assert.match(src('routes/cycle/PeriodForm.svelte'), /error = tf\('cy_err_end_order', \{ box: t\('cy_end_known'\) \}\);/);
});

test('server refusals a screen can reach have their own sentence in every language', () => {
	for (const code of ['name_taken', 'member_enrolled', 'birth_date_changed']) {
		assert.equal(errKey(code, 'English text from the server', has), `err_${code}`, code);
		for (const l of LANGS) assert.ok((l.table as Record<string, string>)[`err_${code}`]?.trim(), `${l.code}: err_${code}`);
	}
});

test('a pedigree parent-link conflict is said in the reader language, not in English', () => {
	const thrown = [...src('lib/logic/pedigree.ts').matchAll(/throw new Error\('(Parent link[^']*)'\)/g)].map((m) => m[1]);
	assert.equal(thrown.length, 2);
	for (const message of thrown) assert.equal(errKey(null, message, has), 'err_parent_link_changed');
	for (const l of LANGS) assert.ok((l.table as Record<string, string>).err_parent_link_changed?.trim(), l.code);
});

test('a claims file that did not read is said on both lists, and the card then claims no complete record', () => {
	const card = src('lib/components/GapsCard.svelte');
	assert.match(card, /\{#if d\.claims_unread\}[^\n]*t\('gap_claims_unread'\)/);
	assert.match(card, /d\.withheld \|\| d\.claims_unread \? '' : t\('gap_none'\)/);
	assert.match(src('routes/due/+page.svelte'), /\{#if d\.claims_unread\}[^\n]*t\('gap_claims_unread'\)/);
	for (const l of LANGS) assert.ok((l.table as Record<string, string>).gap_claims_unread?.trim(), l.code);
});

const COUNTS: [string, string][] = [
	['i2_minor_rule', 'routes/genome/+page.svelte'],
	['due_withheld', 'routes/due/+page.svelte'],
	['gap_withheld', 'lib/components/GapsCard.svelte'],
	['gd_more', 'lib/components/GedcomImport.svelte'],
	['i2_up_skipped', 'lib/components/pages2/UploadPanel.svelte'],
	['fr_held_d', 'lib/components/FirstRun.svelte'],
	['fr_partial_d', 'lib/components/FirstRun.svelte']
];

test('a count of one reads as one: each count message has its singular and is said through tp()', () => {
	for (const [key, file] of COUNTS) {
		const s = src(file);
		assert.match(s, new RegExp(`tp\\('${key}', `), `${file} says ${key} through tp()`);
		assert.doesNotMatch(s, new RegExp(`tf\\('${key}'`), `${file} still says ${key} through tf()`);
		for (const l of LANGS) {
			const table = l.table as Record<string, string>;
			const one = pluralKey(l.code, 1, key, has);
			assert.equal(one, `${key}_one`, `${l.code}: ${key} for 1`);
			assert.match(table[one], /\{n\}/, `${l.code}: ${one} carries {n}`);
			// French says 0 in the singular too
			if (l.code === 'fr') assert.equal(pluralKey('fr', 0, key, has), `${key}_one`);
			assert.equal(pluralKey(l.code, 2, key, has), key);
		}
	}
});

test('the German singular of a withheld count names what is withheld (#490)', () => {
	const de = LANGS.find((l) => l.code === 'de')!.table as Record<string, string>;
	assert.match(de.gap_withheld_one, /^\{n\} weiterer Eintrag braucht \{scopes\}/);
	assert.match(de.gap_withheld, /^\{n\} weitere brauchen \{scopes\}/);
});

/** Whether a text of any registry language names a purge of one item. OwnHealth has none. */
const namesPurge = (s: string) => /purg/i.test(s);
/** The same for the "clean-up" some languages used for it, checked only in the retract text. */
const namesCleanUp = (s: string) => /clean-?up|limpieza|neteja|bereinigung|nettoyage|pulizia|limpeza/i.test(s);

test('the retract text says the file stays until the profile is deleted, and no text promises a purge', () => {
	assert.ok(LANGS.length >= 7, `${LANGS.length} languages`);
	for (const l of LANGS) {
		const table = l.table as Record<string, string>;
		assert.deepEqual(Object.keys(table).filter((k) => namesPurge(table[k])), [], l.code);
		const text = table.i2_retract_d;
		assert.ok(text?.trim(), `${l.code}: i2_retract_d`);
		assert.ok(!namesCleanUp(text), `${l.code}: ${text}`);
		assert.match(text, /profil|perfil/i, `${l.code}: ${text}`);
	}
});

test('control: the texts that promised a purge or a clean-up are caught', () => {
	assert.ok(namesPurge('the file stays until a purge.') && namesPurge('se guarda hasta una purga.'));
	assert.ok(namesCleanUp('bis zu einer Bereinigung.') && namesCleanUp('fino a una pulizia.') && namesCleanUp('até uma limpeza.'));
});
