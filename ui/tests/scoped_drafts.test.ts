import { test } from 'node:test';
import assert from 'node:assert/strict';
import { draftScope } from '../src/lib/logic/draft_scope.ts';

test('08 document withdrawal and 40 sender credentials lose ownership on A → B → A', () => {
	for (const item of ['withdrawal','password']) {
		const scope = draftScope();
		const a = scope.open('alex', item+'A');
		assert.equal(scope.current(a), true);
		scope.open('alex', item+'B');
		scope.open('alex', item+'A');
		assert.equal(scope.current(a), false);
	}
});
test('12 equivalent proposal revision retains choices until a real change', () => {
	const scope = draftScope();
	const choice = scope.open('alex','item',{rows:[1,2]});
	assert.equal(scope.open('alex','item',{rows:[1,2]}), choice);
	assert.notEqual(scope.open('alex','item',{rows:[1,3]}), choice);
});
test('15 drug results and 50 timeline filters expire on profile or query changes', () => {
	const scope = draftScope();
	const result = scope.open('alex','codeine');
	scope.open('alex','warfarin');
	assert.ok(!scope.current(result));
	const filter = scope.open('alex','timeline');
	scope.open('sam','timeline');
	assert.ok(!scope.current(filter));
});
test('36 and 41 closing and reopening an identical form invalidates its prior save', () => {
	const scope = draftScope();
	for (const item of ['due','correction','email']) {
		const form = scope.open('alex',item);
		scope.close();
		assert.notEqual(scope.open('alex',item),form);
	}
});
