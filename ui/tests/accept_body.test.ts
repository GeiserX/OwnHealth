// What the accept of a review item sends of the card on screen. Synthetic data only.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import type { ReviewItem } from '../src/lib/api/types.ts';
import { acceptBody } from '../src/lib/logic/accept_body.ts';

test('an item that holds results sends the token of its card, and null when the card has none', () => {
	for (const kind of ['candidate_row', 'amended_report', 'agent_proposal'] as const) {
		assert.deepEqual(JSON.parse(JSON.stringify(acceptBody({ kind, seen: 'v1:a' }, { value_num: '94' }, kind, '2025-11-03'))), { edits: { value_num: '94' }, kind, day: '2025-11-03', seen: 'v1:a' });
		assert.deepEqual(JSON.parse(JSON.stringify(acceptBody({ kind }))), { edits: null, seen: null });
	}
});

test('only a row that has to be the only one for its test and time says so', () => {
	const item = { kind: 'candidate_row', seen: 'v1:a' } as const;
	assert.equal(acceptBody(item, {}, item.kind, null, true).alone, true);
	assert.ok(!('alone' in JSON.parse(JSON.stringify(acceptBody(item, {}, item.kind, null)))));
});

test('an item of another kind sends no token', () => {
	for (const kind of ['mcp_change', 'fhir_unmapped', 'imaging_study', 'family_change', 'document_identity'] as ReviewItem['kind'][])
		assert.ok(!('seen' in acceptBody({ kind, seen: 'v1:a' })), kind);
});

// core.ts needs the bundler, so its source is read: a decision that goes round `decide` names no account
test('every decision on review items names the account that the page shows', () => {
	const core = readFileSync(new URL('../src/lib/api/core.ts', import.meta.url), 'utf8');
	assert.match(core, /const decide = .*as: app\.me\?\.user\.id \?\? null/);
	for (const path of ['${item.id}/accept', '${id}/reject', '${id}/dismiss']) assert.ok(core.includes(`(\`${path}\``), path);
	const direct = [...core.matchAll(/post<.*>\([`']\/review\/(.*?)[`']/g)].map((m) => m[1]);
	assert.deepEqual(direct, ['${id}/recheck', '${path}', '${id}/reopen']);
});
