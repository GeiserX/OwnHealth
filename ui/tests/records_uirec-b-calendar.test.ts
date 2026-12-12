import test from 'node:test';
import assert from 'node:assert/strict';
import {fieldsOf,recordBody} from '../src/lib/logic/manual_entry.ts';
import {appointmentTime} from '../src/routes/care-plans/care-plans.ts';
import {historyGroups, type MedRecord} from '../src/lib/logic/meds.ts';
import {visitPeriod} from '../src/lib/logic/visit.ts';
process.env.TZ='Europe/Madrid';
test('33 a missing hour and a repeated hour both require intervention',()=>{
	assert.equal(appointmentTime('2027-03-28T02:30',null),null);
	assert.equal(appointmentTime('2027-10-31T02:30',null),null);
	for(const original of ['2027-10-31T00:30:11Z','2027-10-31T01:30:11Z']) {
		assert.equal(appointmentTime('2027-10-31T02:30',original),original);
	}
});
test('34 a timed visit keeps its duration across local calendar days',()=>{
	const visit={period_start:'2027-02-12T23:30:00Z',period_end:'2027-02-13T00:15:00Z'};
	assert.equal(fieldsOf('visit',visit).period_start,'2027-02-13');
	assert.deepEqual(visitPeriod('2027-02-13',visit),{period_start:visit.period_start});
	assert.deepEqual(visitPeriod('2027-02-14',visit),{period_start:'2027-02-13T23:30:00.000Z',period_end:'2027-02-14T00:15:00.000Z'});
});
test('37 a shared ingredient names a group of distinct products',()=>{
	const entries=['A','B'].map(name=>({detail:{name,ingredient:'Example'},status:'current',recorded_at:'2026-01-01'} as MedRecord));
	assert.equal(historyGroups(entries,'2026-01-01')[0].title,'Example');
});
test('14, 38 a replacement clears old codes and a resumed course clears its hold',()=>{
	const old={name:'A',ingredient:'Example',code:'123',med_status:'on_hold'};
	const f={...fieldsOf('medication',old),name:'B',medicine_identity:'remove',course:'active'};
	const next={...old,...recordBody('medication',f,'2026-01-01',old)};
	assert.equal(next.code,null);
	assert.equal(next.ingredient,null);
	assert.equal(next.med_status,'active');
});

import {relativeTime, occurrences} from '../src/lib/logic/calendar.ts';
import {todayIso} from '../src/lib/logic/people.ts';
import {medicationState} from '../src/lib/logic/meds.ts';
test('33, 55 offset choices and local calendar differences',()=>{
	assert.deepEqual(occurrences('2027-10-31T02:30'),['2027-10-31T00:30:00.000Z','2027-10-31T01:30:00.000Z']);
	const now=new Date('2027-01-13T08:00:00Z');
	assert.equal(relativeTime('2027-01-11T17:00:00Z',now,'en'),'2027-01-11');
	assert.equal(relativeTime('2027-01-10T23:30:00Z',now,'en'),'2027-01-11');
	assert.equal(relativeTime('2027-01-12T22:59:00Z',now,'en'),'yesterday');
});
test('39 start inclusive and stop exclusive in both local zones',()=>{
	const course={status:'current',detail:{started:'2027-01-11',stopped:'2027-01-12'}} as MedRecord;
	for(const zone of ['Europe/Madrid','America/New_York']){
		process.env.TZ=zone;
		assert.equal(medicationState(course,todayIso(new Date(2027,0,10,23,59))),'later');
		assert.equal(medicationState(course,todayIso(new Date(2027,0,11,0,1))),'active');
		assert.equal(medicationState(course,todayIso(new Date(2027,0,12,0,1))),'stopped');
	}
	process.env.TZ='Europe/Madrid';
});
