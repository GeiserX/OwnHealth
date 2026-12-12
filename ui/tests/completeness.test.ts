import { test } from 'node:test';
import assert from 'node:assert/strict';
import { collect, readState, pendingJobs, evidenceOption, importStatus } from '../src/lib/logic/completeness.ts';

test('06/22/25 complete queues and tied-date lists include the last row once', async () => {
	const rows = Array.from({length: 503}, (_, i) => ({id: String(i), type: i === 502 ? 'scan' : 'report'}));
	const result = await collect(async offset => ({
		items: rows.slice(offset, offset+100), next: offset+100 < rows.length ? offset+100 : null
	}),0);
	assert.deepEqual(result,rows);
	await assert.rejects(collect(async offset => ({items: rows, next: offset}),0));
});
test('23/24 retain completed jobs, bound the requests and signal missing IDs', async () => {
	for (const size of [51,201]) {
		const ids = Array.from({length:size},(_,i)=>i+1);
		const jobs: Record<number,{id:number;state:string}> = {};
		assert.ok(await pendingJobs(ids,jobs,async group => {
			assert.ok(group.length <= 50);
			return group.map(id=>({id,state:'done'}));
		}));
		assert.equal(Object.keys(jobs).length,size);
		delete jobs[2];
		await assert.rejects(pendingJobs(ids,jobs,async group => {assert.deepEqual(group,[2]); return [];}));
	}
});
test('26 absent jobs cannot say imported', () => {
	assert.equal(importStatus(undefined),'unknown');
	assert.equal(importStatus(null),'stored');
	assert.equal(importStatus('done'),'done');
	assert.equal(importStatus('dead'),'dead');
});
test('35 visits map to encounters, excluding future or sensitive evidence', () => {
	const visit = {kind:'visit',id:'a',title:'Visit',status:'current',detail:{period_start:'2026-01-01T21:00:00Z'}};
	assert.equal(evidenceOption(visit,'2026-01-01')?.value,'encounter:a');
	assert.equal(evidenceOption({...visit,kind:'procedure',detail:{performed:'2026-01-01',sensitivity:['private']}},'2026-01-01'),null);
	assert.equal(evidenceOption({...visit,kind:'immunization',detail:{occurred:'2026-01-02'}},'2026-01-01'),null);
});
test('48/49/57 failed, denied and unknown reads remain distinct from a successful empty read', async () => {
	for (const [error,kind] of [[{status:403},'denied'],[{status:500},'failed'],[{code:'drug_unknown'},'unknown']] as const) {
		assert.equal(readState({loading:false,error,data:null}),kind);
	}
	assert.equal(readState({loading:false,error:null,data:[]}), 'ready');
});
