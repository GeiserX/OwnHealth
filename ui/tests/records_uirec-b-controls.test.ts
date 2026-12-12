import {test} from 'node:test';
import assert from 'node:assert/strict';
import {canImport, destinations, recordName, searchScope} from '../src/lib/logic/recordControls.ts';

test('42 management loss invalidates a selection, multiple destinations need a choice',()=>{
	const a={id:'a',can_manage:true}, b={id:'b',can_manage:true}, c={id:'c',can_manage:false};
	assert.equal(destinations([a,b,c],'c').initial,'');
	assert.equal(destinations([a,c],'c').initial,'a');
	assert.equal(destinations([c]).choices.length,0);
	assert.equal(destinations([c,b],'c').allows('c'),false);
});
test('43 write controls require an import role',()=>{
	assert.ok(canImport({role:'caregiver',break_glass:false}));
	assert.ok(!canImport({role:'viewer',break_glass:false}));
	assert.ok(!canImport({role:'guardian',break_glass:true}));
});
test('52 actions name the course, 58 filename search names its scope',()=>{
	assert.equal(recordName('Correct',{title:'Example',detail:{started:'2025-02-01'},recorded_at:'2025-03-01'}),'Correct · Example · 2025-02-01');
	assert.equal(searchScope(false).label,'i2_docs_q_name');
	assert.ok(searchScope(false).description);
	assert.equal(searchScope(true).description,undefined);
});
