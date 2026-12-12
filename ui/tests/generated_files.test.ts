import { test } from 'node:test';
import assert from 'node:assert/strict';
import { generatedFiles } from '../src/lib/logic/generated_files.ts';

test('02 both downloads retire together and a partial generation is disposed', () => {
	const retired: string[] = [];
	const files = generatedFiles(url => retired.push(url));
	const first = files.begin();
	first.keep('pdf');
	first.keep('png');
	const second = files.begin();
	assert.deepEqual(retired, ['pdf', 'png']);
	second.keep('partial');
	files.clear();
	assert.deepEqual(retired, ['pdf', 'png', 'partial']);
});
test('05 late results and responses after unmount cannot publish', () => {
	const files = generatedFiles();
	const first = files.begin();
	const next = files.begin();
	assert.equal(first.current(), false);
	assert.ok(next.current());
	files.clear();
	assert.equal(next.current(), false);
});
test('29 even retrying identical options retires the previous generation', () => {
	const retired: string[] = [];
	const files = generatedFiles(url => retired.push(url));
	const first = files.begin();
	first.keep('sensitive');
	files.begin();
	assert.deepEqual(retired, ['sensitive']);
	assert.equal(first.current(), false);
});
