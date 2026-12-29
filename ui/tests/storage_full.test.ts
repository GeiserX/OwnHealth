// A disk of the server without enough space: the UI goes by the type name of a job's error or the code of
// an answer, reads which storage it is, and says it in every registry language, without a size.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { storageFull } from '../src/lib/logic/errors.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';

const AGAIN = 'The job runs again by itself and finishes once there is space';
const OVER = 'The import waited 30 days for space and ended. Import the file again once there is space';
const NOTHING = 'Nothing was changed. The same request works again once there is space';

test('a waiting job names the storage', () => {
	for (const [name, disk] of [['document storage', 'documents'], ['temporary files', 'temporary'], ['the database', 'database'], ['server storage', 'server']]) {
		assert.deepEqual(storageFull(`StorageFullError: not enough free space for ${name}. ${AGAIN}`), { disk, then: 'again' });
	}
});

test('an import that waited too long does not promise another run', () => {
	assert.deepEqual(storageFull(`StorageWaitError: not enough free space for document storage. ${OVER}`), { disk: 'documents', then: 'over' });
});

test('a refused request goes by its code and does not promise another run', () => {
	const message = `not enough free space for document storage. ${NOTHING}`;
	assert.deepEqual(storageFull(message, 'storage_full'), { disk: 'documents', then: 'nothing' });
	assert.equal(storageFull(message), null);
});

test('a mailbox folder named like a storage does not change which storage is full', () => {
	for (const folder of ['document storage', 'not enough free space for temporary files']) {
		const both = `StorageFullError: not enough free space for the database. ${AGAIN}. 1 handled message(s) could not be moved to the done folder "${folder}": NO refused`;
		assert.deepEqual(storageFull(both), { disk: 'database', then: 'again' }, folder);
	}
});

test('the same words in another error are not about space', () => {
	assert.equal(storageFull('OSError: No space left on device'), null);
	assert.equal(storageFull('OSError: not enough free space for document storage. The job runs again'), null);
	assert.equal(storageFull('ValueError: the zip holds 2 Apple Health exports'), null);
});

test('the sentences exist in every registry language, without a size', () => {
	const keys = ['documents', 'temporary', 'database', 'server', 'again', 'over', 'nothing'].map((k) => `err_storage_${k}`);
	for (const l of LANGS) {
		const table = l.table as Record<string, string>;
		for (const k of keys) {
			assert.ok(table[k]?.trim(), `${l.code} ${k}`);
			assert.doesNotMatch(table[k], /\{(needed|free)\}|\bM[Bo]\b/, `${l.code} ${k}`);
		}
	}
});
