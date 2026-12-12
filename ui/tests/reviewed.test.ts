import assert from 'node:assert/strict';
import { test } from 'node:test';
import { reviewed, belongsTo } from '../src/lib/logic/reviewed.ts';

test('01 and 06 immutable review membership never grows with the live list', () => {
	const ids = ['first'];
	const command = reviewed({profile:'alex',target:'doc',fields:{ids}});
	ids.push('second');
	assert.deepEqual(command.fields.ids, ['first']);
	assert.throws(() => command.fields.ids.push('third'));
});
test('07 and 08 a pinned report belongs only to its verified owner and document', () => {
	const doc = {profile_id:'alex',id:'a'};
	assert.ok(belongsTo(doc,'alex','a'));
	assert.ok(!belongsTo(doc,'sam','a'));
	assert.ok(!belongsTo(doc,'alex','b'));
});
test('12 and 44 a retry sends the exact selected rows', () => {
	const rows = [1,2,3];
	const command = reviewed({profile:'alex',target:'report',fields:{rows}});
	rows.splice(1);
	assert.deepEqual(command.fields.rows,[1,2,3]);
});
test('16 a confirmation retry cannot change the destination or sender rule', () => {
	const fields = {profile_id:'alex',allow_sender:true};
	const command = reviewed({profile:'alex',target:'message',fields});
	fields.profile_id = 'sam';
	fields.allow_sender = false;
	assert.deepEqual(command.fields,{profile_id:'alex',allow_sender:true});
});
