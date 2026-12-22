// The couple carrier card: what it renders must never stop the card from showing.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const card = readFileSync(new URL('../src/lib/components/CoupleCarrierCard.svelte', import.meta.url), 'utf8');

test('couple card: the import-again notes are keyed by position, never by their own text', () => {
	// Each note names a person, so two partners with the same name give the same text twice: a key made
	// of the text repeats, and Svelte refuses to render the card.
	const each = card.match(/\{#each v\.import_again\b[^}]*\}/)?.[0];
	assert.ok(each, 'the card renders the import-again notes');
	const m = each.match(/ as (\w+)(?:, (\w+))?(?: \(([^)]*)\))?\}$/);
	assert.ok(m, each);
	const [, item, , key] = m;
	assert.notEqual(key?.trim(), item, each);
	assert.ok(key === undefined || !new RegExp(`\\b${item}\\b`).test(key), each);
});
