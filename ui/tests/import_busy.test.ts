// An import that needs a report which another change holds: its job is queued again, and the person reads our
// sentence in each registry language, never the server's English.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { errKey } from '../src/lib/logic/errors.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';
import { dict } from '../src/lib/i18n/dict.ts';

const has = (k: string) => k in dict.en;
const SERVER = [
	['BusyError', 'another change holds a document that this import needs: the import runs again in a minute', 'err_import_busy'],
	['BusyWaitError', 'another change still holds a document that this import needs, more than a day after the import was added', 'err_import_busy_over']
];

test('the wait for a busy report, and its end, read as our sentences', () => {
	const jobs = readFileSync(new URL('../../server/crates/ownhealth-core/src/jobs.rs', import.meta.url), 'utf8');
	for (const [name, words, key] of SERVER) {
		assert.equal(errKey(null, `${name}: ${words}`, has), key);
		assert.ok(jobs.includes(`"${words}"`) && jobs.includes(`"${name}"`), `the server writes these words: ${name}`);
	}
});

test('both sentences exist in every registry language', () => {
	for (const l of LANGS) {
		const table = l.table as Record<string, string>;
		for (const [, , key] of SERVER) assert.ok(table[key]?.trim(), `${l.code}: ${key}`);
	}
});
