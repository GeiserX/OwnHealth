// The questions sheet for a visit: what a preview stands for, what stays ticked after the list is read
// again, and that only ids leave the page.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import type { QuestionSource } from '../src/lib/api/visit-questions.ts';
import { PasskeyCancelled, passkeyClosed } from '../src/lib/components/pages2/webauthn.ts';
import { sheetKey, stillListed } from '../src/routes/care-plans/questions/selection.ts';

const source = (kind: QuestionSource['kind'], id: string, ...lines: number[]): QuestionSource => ({
	kind,
	id,
	title: null,
	at: '2026-11-07T10:00:00Z',
	sensitivity: [],
	questions: lines.map((line) => ({ id: `${kind}:${id}:${line}`, text: `Question ${line}?` }))
});

test('a preview stands for a language and a selection, in whatever order it was ticked', () => {
	const picked = ['b:1', 'a:2'];
	assert.equal(sheetKey('en', picked), sheetKey('en', ['a:2', 'b:1']));
	assert.deepEqual(picked, ['b:1', 'a:2'], 'the selection itself is not reordered');
	assert.notEqual(sheetKey('en', picked), sheetKey('es', picked));
	assert.notEqual(sheetKey('en', picked), sheetKey('en', ['b:1']));
	assert.notEqual(sheetKey('en', []), sheetKey('en', ['b:1']));
});

test('only the questions the list still has stay ticked', () => {
	const sources = [source('appointment', 'a', 1, 3), source('note', 'b', 1)];
	const picked = ['note:b:1', 'appointment:a:2', 'note:a:3', 'appointment:a:3', 'note:gone:1'];
	assert.deepEqual(stillListed(picked, sources), ['note:b:1', 'appointment:a:3']);
	assert.deepEqual(stillListed(['appointment:a:1'], []), []);
});

test('a passkey prompt that was closed is no failure, and another error is one', () => {
	assert.equal(passkeyClosed(new PasskeyCancelled()), true);
	assert.equal(passkeyClosed(new DOMException('refused', 'NotAllowedError')), true);
	assert.equal(passkeyClosed(new DOMException('refused', 'SecurityError')), false);
	assert.equal(passkeyClosed(new Error('failed to fetch')), false);
	const page = readFileSync(new URL('../src/routes/care-plans/questions/VisitQuestions.svelte', import.meta.url), 'utf8');
	assert.match(page, /if \(code === 'step_up_required' \|\| passkeyClosed\(e\)\) return;/);
});

test('the page sends ids and keeps the ticks out of storage and the address', () => {
	const page = readFileSync(new URL('../src/routes/care-plans/questions/VisitQuestions.svelte', import.meta.url), 'utf8');
	assert.match(page, /previewVisitQuestions\(slug, \{ ids: \[\.\.\.picked\], lang \}\)/);
	assert.match(page, /withStepUp\(\(\) => printVisitQuestions\(slug, body\)\)/);
	assert.doesNotMatch(page, /localStorage|sessionStorage|storage'|searchParams|goto\(/);
	const route = readFileSync(new URL('../src/routes/care-plans/questions/+page.svelte', import.meta.url), 'utf8');
	assert.match(route, /\{#key profile\.slug/);
});
