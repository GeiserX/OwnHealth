import assert from 'node:assert/strict';
import test from 'node:test';
import { LANGS } from '../src/lib/i18n/langs.ts';
import { kindLabels, readable, recoverable, reviewModel } from '../src/lib/logic/reviewModel.ts';
import type {ProfileSummary, ReviewItem} from '../src/lib/api/types.ts';
const item=(kind:ReviewItem['kind'],payload:Record<string,unknown>)=>({kind,payload} as ReviewItem);
const model=(row:ReviewItem,profiles:ProfileSummary[]=[])=>reviewModel(row,profiles,'en',key=>key,()=>'');
test('09, 10 named amendments and only permitted destinations',()=>{
	const amended=model(item('amended_report',{old_observation_id:'one',old_printed_value:'2',observation:{printed_name:'Example',printed_value:'3',printed_unit:'mg/L'}}));
	assert.ok(amended.type==='amendment' && amended.after==='3 mg/L' && amended.before==='2');
	const identity=item('document_identity',{suggested_profile_id:'other'});
	const result=model(identity,[{id:'other',role:'viewer'} as ProfileSummary]);
	assert.ok(result.type==='assignment' && !result.destination);
});
test('11 approval requires a recognized FHIR projection',()=>{
	assert.equal(model(item('fhir_unmapped',{projection:null})).type,'unsupported');
	assert.equal(model(item('fhir_unmapped',{projection:'unknown'})).type,'unverified');
	assert.equal(model(item('fhir_unmapped',{projection:'record',record_kind:'family_member',record:{display_name:'Example'}})).type,'unverified');
	assert.equal(model(item('mcp_change',{draft:{op:'add',record_kind:'condition',fields:{text:'Example'},target:{id:'one'}}})).type,'unverified');
	const held=model(item('fhir_unmapped',{projection:'record',record_kind:'medication',record:{name:'Sample',dose_text:'2 mg'}}));
	assert.ok(held.type==='projection' && held.fields.some(row=>row.after==='2 mg'));
});
test('20 different targets distinguish identical patches',()=>{
	for(const kind of ['medication','observation']){
		const target=(name:string)=>model(item('mcp_change',{draft:{op:'correct',record_kind:kind,target:{id:'id'},fields:{value:2}},previous_fields:{name,unit:'mg/L'}}));
		assert.notDeepEqual(target('A'),target('B'));
		assert.equal(target('').type,'unverified');
	}
});
test('21, 28 staged transfers cannot be recovered',()=>{
	const transfer=item('mcp_change',{draft:{record_kind:'inbox_import'}});
	assert.equal(model(transfer).type,'transfer');
	assert.equal(recoverable(transfer),false);
	assert.equal(recoverable(item('source_gap',{})),false);
	assert.equal(recoverable(item('candidate_row',{})),true);
});
test('47 safe alert summary, 51 localized readable values and withheld documents',()=>{
	for(const {code,table} of LANGS){
		const t=(key:string)=>(table as Record<string,string>)[key]??key;
		for(const key of Object.values(kindLabels)) assert.notEqual(t(key),key);
		assert.doesNotMatch(readable('conditions',[{text:'Example',deceased:true}],t,code,()=>''),/true|\{|deceased/);
		assert.equal(readable('med_status','on_hold',t,code,()=>''),t('med_st_on_hold'));
		assert.equal(readable('decision','do_not_repurchase',t,code,()=>''),t('med_sup_dec_do_not_repurchase'));
		assert.equal(readable('attach_document_ids',['private'],t,code,()=>''),t('cp_link_unavailable'));
		const alert=reviewModel(item('genome_reinterpretation',{['summary_'+code]:'safe',gene:'secret'}),[],code,t,()=>'');
		assert.ok(alert.type==='genome' && alert.summary==='safe');
	}
});
