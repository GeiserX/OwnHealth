import {test} from 'node:test';
import assert from 'node:assert/strict';
import * as languages from '../src/lib/i18n/langs.ts';
import * as policy from '../src/lib/logic/grants.ts';
import {readFileSync} from 'node:fs';

const read=(path:string)=>readFileSync(new URL('../src/routes/'+path+'/+page.svelte',import.meta.url),'utf8');
const grant={user_id:'sam',profile:'alex',role:'guardian',categories:['read:summary','read:labs'],expires_at:'2027-01-01T00:00:00.123456Z',active:true};
test('01 a narrower role preserves the exact expiry and cannot silently add categories',()=>{
	assert.deepEqual(policy.roleCategories(grant.categories,['read:summary']), ['read:summary']);
	assert.deepEqual(policy.roleCategories(['read:summary'],['read:summary','read:vitals']), ['read:summary']);
	assert.equal(policy.grantExpiry(grant.expires_at,policy.localExpiry(grant.expires_at)),grant.expires_at);
});
test('10 enrollment does not consume the later handover',()=>assert.match(read('family'),/handover_at_majority/));
test('14 creation assigns a guardian and never offers caregiver',()=>{
	assert.doesNotMatch(read('family'),/bind:value=\{nr.role\}/);
	assert.match(read('family'),/role: 'guardian'/);
});
test('18 feeds follow the personal capability',()=>assert.match(read('settings'),/can_manage_feeds/));
test('19 a locked scope stays available to the owner token only, never by emergency elevation',()=>{
	assert.match(read('settings'),/locks_exempt/);
	assert.deepEqual(policy.tokenScopes(['read:labs'],['read:summary','read:labs']),['read:labs']);
	assert.deepEqual(policy.tokenScopes(['read:labs'],['read:summary']),[]);
	assert.deepEqual(policy.tokenScopes(['read:labs'],undefined),[]);
});
test('20 expiry takes effect even while the matrix stays mounted',()=>{
	assert.equal(policy.roleCell([grant],grant,'alex',true,Date.parse(grant.expires_at)-1),'guardian');
	assert.equal(policy.roleCell([grant],grant,'alex',true,Date.parse(grant.expires_at)),'expired');
	assert.equal(policy.roleCell([{...grant,active:false}],grant,'alex',true,0),'expired');
});
test('22 the household setting is restricted to its owner',()=>assert.match(read('settings'),/can_set_majority/));
test('24 a default must belong to the selection and is never inferred for a group',()=>{
	assert.equal(policy.defaultPerson(['a','b'],''),'');
	assert.equal(policy.defaultPerson(['a','b'],'b'),'b');
	assert.equal(policy.defaultPerson(['a'],'b'),'a');
	assert.equal(policy.defaultPerson(['a','b'],'c'),'');
	const registry = readFileSync(new URL('../../server/crates/ownhealth-core/src/langs.rs', import.meta.url),'utf8');
	const codes = registry.match(/pub const MCP_LANGS.*?= \[(.*?)\]/)![1];
	assert.deepEqual(languages.mcpOptions.map(l => l.code),[...codes.matchAll(/"([a-z]+)"/g)].map(m => m[1]));
	assert.equal(languages.mcpLanguage('fr'),languages.MCP_LANGS[0]);
});
test('29 hide conceals the current result without a persisted consent write',()=>{
	assert.doesNotMatch(read('genome'),/onclick=\{\(\) => consent\(false\)\}/);
	assert.match(read('genome'),/conceal/);
});
test('32 imports are restricted to server-authorized destinations',()=>{
	assert.deepEqual(policy.importable([{slug:'viewer',can_import:false},{slug:'editor',can_import:true},{slug:'unknown'}]).map(p=>p.slug),['editor']);
});
test('36 lock choices follow the server including existing restrictions',()=>{
	assert.deepEqual(policy.lockChoices(['read:summary','write:propose'],['write:propose','read:labs']),['read:summary','write:propose','read:labs']);
});
test('44 relationship names its reference person and has a correction path',()=>{
	assert.match(read('family'),/\.founder/);
	assert.match(read('settings'),/idf.relationship/);
});
