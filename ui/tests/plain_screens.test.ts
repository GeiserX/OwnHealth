// What a person reads on the first screens: recovery codes they can copy or save as a file, and no
// internal labels (roadmap phase chips such as "v0.1") on any screen.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import { join, relative } from 'node:path';
import { recoveryFileName, recoveryFileText } from '../src/lib/logic/recovery.ts';
import { LANGS } from '../src/lib/i18n/langs.ts';

test('the recovery code file is named after the household and the day, with one code per line', () => {
	assert.equal(recoveryFileName('Rivera household', '2026-11-28'), 'ownhealth-recovery-codes-rivera-household-2026-11-28.txt');
	// accents and symbols become plain letters and hyphens, so every system saves the name as it is
	assert.equal(recoveryFileName('  Hogar de Lucía & Ana ', '2026-01-02'), 'ownhealth-recovery-codes-hogar-de-lucia-ana-2026-01-02.txt');
	// nothing usable in the name: the file still has one
	assert.equal(recoveryFileName('', '2026-01-02'), 'ownhealth-recovery-codes-2026-01-02.txt');
	assert.equal(recoveryFileName('你好', '2026-01-02'), 'ownhealth-recovery-codes-2026-01-02.txt');
	assert.equal(recoveryFileName('x'.repeat(200), '2026-01-02'), `ownhealth-recovery-codes-${'x'.repeat(40)}-2026-01-02.txt`);
	assert.equal(recoveryFileText(['aaaa-bbbb', 'cccc-dddd'], 'OwnHealth recovery codes'), 'OwnHealth recovery codes\naaaa-bbbb\ncccc-dddd\n');
});

function sources(dir: string): string[] {
	return readdirSync(dir).flatMap((n) => {
		const p = join(dir, n);
		return statSync(p).isDirectory() ? sources(p) : /\.(ts|svelte)$/.test(n) ? [p] : [];
	});
}
const SRC = join(import.meta.dirname, '../src');

test('no screen draws a roadmap phase chip', () => {
	assert.ok(!existsSync(join(SRC, 'lib/components/PhaseChip.svelte')), 'PhaseChip.svelte is gone');
	const files = sources(SRC);
	assert.ok(files.length > 100, 'the scan reads the sources');
	const hits = files.filter((f) => /PhaseChip|class="phase"/.test(readFileSync(f, 'utf8'))).map((f) => relative(SRC, f));
	assert.deepEqual(hits, []);
});

test('no UI string in any language carries a version label such as "v0.3"', () => {
	const chip = /\bv\d+\.\d+\b/;
	const hits = LANGS.flatMap((l) => Object.entries(l.table as Record<string, string>).filter(([, v]) => chip.test(v)).map(([k, v]) => `${l.code} ${k}: ${v}`));
	assert.deepEqual(hits, []);
	// control: the pattern does catch a chip, and leaves a plain version number alone
	assert.ok(chip.test('roles v0.1') && !chip.test('OAuth 2.1'));
});

test('a Due card row keeps its rule id for the tooltip, out of its words', async () => {
	const { dueCard } = await import('../src/lib/logic/due.ts');
	const glance = { title: 'Anticuerpos hepatitis C', why: 'nunca medido · una vez a partir de los 18 años', status: 'watch', kind: 'lab', phase: null, rule: 'infect.hcv.once_adult' };
	const [row] = dueCard([glance], []);
	assert.equal(row.rule, 'infect.hcv.once_adult');
	assert.ok(!('phase' in row));
});
