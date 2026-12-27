// What a person reads on the first screens: recovery codes they can copy or save as a file, and no
// internal labels (roadmap phase chips such as "v0.1") on any screen.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import { join, relative } from 'node:path';
import { recoveryFileName, recoveryFileText } from '../src/lib/logic/recovery.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';

test('the recovery code file is named after the household, the person and the day, with one code per line', () => {
	assert.equal(recoveryFileName('Rivera household', 'Luis', '2026-11-28'), 'ownhealth-recovery-codes-rivera-household-luis-2026-11-28.txt');
	// a household named after its owner (the default) names the owner once
	assert.equal(recoveryFileName('Ana García', 'Ana García', '2026-11-28'), 'ownhealth-recovery-codes-ana-garcia-2026-11-28.txt');
	// and a member of that household gets a file of their own, not one that looks like the owner's
	assert.equal(recoveryFileName('Ana García', 'Luis', '2026-11-28'), 'ownhealth-recovery-codes-ana-garcia-luis-2026-11-28.txt');
	// accents and symbols become plain letters and hyphens, so every system saves the name as it is
	assert.equal(recoveryFileName('  Hogar de Lucía & Ana ', '', '2026-01-02'), 'ownhealth-recovery-codes-hogar-de-lucia-ana-2026-01-02.txt');
	assert.equal(recoveryFileName('', 'Lucía', '2026-01-02'), 'ownhealth-recovery-codes-lucia-2026-01-02.txt');
	// nothing usable in the names: the file still has one
	assert.equal(recoveryFileName('', '', '2026-01-02'), 'ownhealth-recovery-codes-2026-01-02.txt');
	assert.equal(recoveryFileName('你好', '你好', '2026-01-02'), 'ownhealth-recovery-codes-2026-01-02.txt');
	assert.equal(recoveryFileName('x'.repeat(200), 'y'.repeat(200), '2026-01-02'), `ownhealth-recovery-codes-${'x'.repeat(40)}-${'y'.repeat(40)}-2026-01-02.txt`);
	assert.equal(recoveryFileText(['aaaa-bbbb', 'cccc-dddd'], 'OwnHealth recovery codes'), 'OwnHealth recovery codes\naaaa-bbbb\ncccc-dddd\n');
});

test('the recovery code words fit a password sign-in and a phone, in every language', () => {
	for (const l of LANGS) {
		const tb = l.table as Record<string, string>;
		// the codes stand in for a lost passkey or a forgotten password, so the words name the password too
		const pw = tb.i2_pw.toLowerCase();
		for (const k of ['i2_rc_d', 'i2_rc_setup', 'i2_rc_file_head']) assert.ok(tb[k].toLowerCase().includes(pw), `${l.code} ${k}: ${tb[k]}`);
		// a phone has no Ctrl key: the copy fallback also names the browser's menu and the .txt download
		assert.ok(tb.i2_rc_selected.includes(tb.i2_rc_download), `${l.code} i2_rc_selected: ${tb.i2_rc_selected}`);
	}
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

test('the words and styles of the removed stub screen and phase chip are gone', () => {
	for (const l of LANGS) assert.ok(!('stub' in (l.table as Record<string, string>)), `${l.code} stub`);
	assert.doesNotMatch(readFileSync(join(SRC, 'lib/styles/app.css'), 'utf8'), /(^|[}\s])\.phase\s*\{/);
});
