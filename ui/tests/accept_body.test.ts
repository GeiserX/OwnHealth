// What the accept of a review item sends of the card on screen. Synthetic data only.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { ReviewItem } from '../src/lib/api/types.ts';
import { acceptBody } from '../src/lib/logic/accept_body.ts';

test('an item that holds results sends the token of its card, and null when the card has none', () => {
	for (const kind of ['candidate_row', 'amended_report', 'agent_proposal'] as const) {
		assert.deepEqual(acceptBody({ kind, seen: 'v1:a' }, { value_num: '94' }, kind, '2025-11-03'), { edits: { value_num: '94' }, kind, day: '2025-11-03', seen: 'v1:a' });
		assert.deepEqual(JSON.parse(JSON.stringify(acceptBody({ kind }))), { edits: null, seen: null });
	}
});

test('an item of another kind sends no token', () => {
	for (const kind of ['mcp_change', 'fhir_unmapped', 'imaging_study', 'family_change', 'document_identity'] as ReviewItem['kind'][])
		assert.ok(!('seen' in acceptBody({ kind, seen: 'v1:a' })), kind);
});
