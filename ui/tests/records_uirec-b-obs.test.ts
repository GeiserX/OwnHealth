import { test } from 'node:test';
import assert from 'node:assert/strict';
import { canonicalReading, clinicalText, deltaText, exactLines, observation, signedAxis } from '../src/lib/logic/observation.ts';
import type { MarkerRow, TrendPoint } from '../src/lib/api/types.ts';

const p = {src:'one',date:'2025-10-01',printed:'3.4 mmol/L',unit:'mg/dL',value:131.5,range:'≤ 3,36',ref_high:130,ref_low:null,flag:'H'} as TrendPoint;
test('03, 59 numeric and printed-only ranges retain their units', () => {
	assert.equal(observation(p,'es').range, '≤ 130');
	assert.ok(observation(p,'es').converted);
	const text = observation({...p,ref_high:null},'es');
	assert.equal(text.range,'≤ 3,36 mmol/L');
	assert.equal(text.hasBounds,false);
});
test('04 significant decimals and calculated differences', () => {
	assert.equal(clinicalText('<0.0040','es'),'<0,0040');
	assert.equal(clinicalText(0.004,'en'),'0.004');
	assert.equal(deltaText(0.0041-0.004,'es'),'0,0001');
});
test('19, 54 status and plotted units belong to the point', () => {
	const marker = {src:'other', date:p.date, status:'ok'} as MarkerRow;
	assert.equal(observation(p,'en',marker).status,undefined);
	assert.equal(observation(p,'en',marker).unit,'mg/dL');
	assert.equal(observation({...p,flag:null,src:'other',date:'2025-10-02'},'en',marker).status,undefined);
});
test('30 only equivalent limits collapse', () => {
	for(const cmp of ['<','<=','>','>=']) {
		const row = {printed_value:cmp+'5',value_cmp:cmp,value_canonical:5,unit_canonical:'mg/L',printed_unit:'mg/L'};
		assert.equal(canonicalReading(row,'en'),'');
		assert.match(canonicalReading({...row,unit_canonical:'g/L',value_canonical:0.005},'en'),/^[<>≤≥]0.005 g\/L$/);
	}
});
test('31 negative and tiny series have ascending axes', () => {
	for (const values of [[-2,2],[-4,-2],[-3],[-0.00000004,-0.00000003]]) {
		const {y0,y1,ticks} = signedAxis(values);
		assert.ok(y0<Math.min(...values) && y1>Math.max(...values));
		assert.ok(ticks.length>=2 && ticks.every((v,i)=>!i || ticks[i-1]<v));
	}
});
test('32 no interpolation across a bound', () => {
	assert.deepEqual(exactLines([{}, {}, {comparator:'>'},{}],[[0,0],[1,1],[2,2],[3,3]]),['0,0 1,1']);
});
