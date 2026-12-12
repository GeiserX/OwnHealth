import type { McpChangeReview, ProfileSummary, ReviewItem } from '../api/types.ts';
import type {FamilyCatalog} from '../api/family.ts';
import type {Key} from '../i18n/dict.ts';
import { changeRows, type ChangeRow } from './mcp_change.ts';
import { canImport } from './importAccess.ts';
import { reinterpText } from './inbox.ts';

type Fields = Record<string, unknown>;
type Translate = (key:string)=>string;
export const kindLabels = {
	condition:'me_k_condition', medication:'me_k_medication', allergy:'me_k_allergy', immunization:'me_k_immunization',
	procedure:'tl_ty_procedure', visit:'h1_ty_visit', observation:'me_k_observation', appointment:'cp_appointments',
	supplement_plan:'cp_supplement_plans', family_member:'rv_member', family_edge:'rv_edge', inbox_import:'i2_transfer_title'
} as const satisfies Record<string, Key>;
type Kind = keyof typeof kindLabels;
const identity: Record<Kind,string[]> = {
	medication:['name','strength','started'], observation:['name','value','unit','timing'], procedure:['text','performed'],
	condition:['text','onset'],allergy:['substance','reaction_text'],immunization:['vaccine','occurred'],
	visit:['provider_name','reason_text','period_start'],appointment:['title','starts_at'],supplement_plan:['name','starts_on'],
	family_member:['display_name','relationship','born_date','born_year'],family_edge:['from_id','relationship','to_id'],inbox_import:[]
};
const labels: Record<string,Key> = {
	name:'i2_mc_display_name',strength:'me_f_strength',ingredient:'rv_ingredient',dose_text:'me_f_dose',started:'me_f_start_lbl',
	stopped:'me_f_stop_lbl',kind:'med_f_kind',schedule_text:'med_f_schedule',prescriber:'med_f_prescriber',med_status:'me_f_cstatus',
	decision:'med_sup_decision',decision_reason:'i2_mc_reason',decision_on:'me_f_date',codes:'med_codes',reason_text:'i2_mc_reason',
	value:'me_f_value',category:'i2_type',unit:'me_f_unit',timing:'i2_mc_effective_at',date:'me_f_date',value_code:'i2_mc_code',
	loinc:'h1_th_loinc',note:'me_f_note',clinical_status:'me_f_cstatus',verification_status:'me_f_verif',criticality:'me_f_crit',
	onset:'me_f_onset',abatement:'me_f_abate',substance:'me_f_subst',reaction_text:'me_f_reaction',vaccine:'me_f_vaccine',
	occurred:'me_f_occurred',dose_number:'me_f_dosen',lot:'rv_lot',class:'i2_type',provider_name:'tl_f_provider',
	period_start:'cp_start_time',period_end:'cp_end_time',title:'cp_appointment_title',starts_at:'cp_start_time',ends_at:'cp_end_time',
	status:'me_f_cstatus',provider:'cp_provider',location:'cp_location',prep:'cp_preparation',visit_id:'cp_linked_visit',
	starts_on:'cp_start_date',ends_on:'me_f_end',course_id:'cp_linked_course',from_id:'rv_member',to_id:'rv_member',
	system:'i2_mc_code_system',display:'i2_mc_display_name',detail:'fam_cond_detail',condition:'fam_cond_text',
	onset_age:'fam_onset',onset_approx:'fam_approx',at:'i2_mc_effective_at',day:'me_f_date'
};
const object = (v:unknown): Fields => v && typeof v === 'object' && !Array.isArray(v) ? v as Fields : {};
const string = (v:unknown) => typeof v === 'string' ? v : '';
const kindOf = (v:unknown) => typeof v==='string' && Object.hasOwn(kindLabels,v) ? v as Kind : null;
const translated = (key:string, t:Translate, fallback:string) => t(key) === key ? fallback : t(key);
export function fieldLabel(field:string,t:Translate) {
	return Object.hasOwn(labels,field) ? t(labels[field]) : translated('i2_mc_'+field,t,t('bgl_details'));
}

export function readable(field:string, value:unknown, t:Translate, lang:string, documentName:(id:string)=>string,catalog?:FamilyCatalog):string {
	const format = (key:string,v:unknown) => readable(key,v,t,lang,documentName,catalog);
	if (value == null || value === '' || (Array.isArray(value) && !value.length)) return t('i2_mc_empty');
	if (typeof value === 'boolean') return t(value ? 'due_ans_yes' : 'due_ans_no');
	if (Array.isArray(value)) return value.map(v=>format(field,v)).join(', ');
	if (typeof value === 'object') {
		const data = object(value);
		if (data.trust === 'untrusted_text') return string(data.text);
		return Object.entries(data).filter(([key])=>key !== 'fhir' && key !== 'profile_id')
			.map(([key,v])=>[fieldLabel(key,t),format(key,v)].join(' · ')).join(', ');
	}
	if (field.endsWith('_document_ids')) return documentName(String(value)) || t('cp_link_unavailable');
	if (field.endsWith('_id') || ['linked_profile','ancestor_record'].includes(field)) return t('cp_link_unavailable');
	const raw = String(value);
	if (field === 'sex_at_birth') return t(raw==='female' ? 'gd_sex_f' : raw==='male' ? 'gd_sex_m' : 'gd_sex_u');
	if (field === 'relationship' || (field === 'kind' && !['medication','supplement'].includes(raw))) {
		const term = field === 'relationship' ? catalog?.relationships.find(r=>r.code===raw) : catalog?.conditions.find(c=>c.kind===raw);
		return string(object(term)[lang]) || raw.replaceAll('_',' ');
	}
	if (field === 'verification_status') {
		const labels: Record<string,Key> = {confirmed:'me_l_cond_confirmed',refuted:'me_l_refuted','entered-in-error':'me_l_error',unconfirmed:'me_l_suspected'};
		if (Object.hasOwn(labels,raw)) return t(labels[raw]);
	}
	if (field === 'criticality') return translated('me_l_crit_'+(raw==='unable-to-assess'?'unknown':raw),t,t('me_l_crit_unknown'));
	if (field === 'decision' && t('med_sup_dec_'+raw)!=='med_sup_dec_'+raw) return t('med_sup_dec_'+raw);
	const prefix:Record<string,string>={med_status:'med_st_',kind:'med_k_',status:'cp_appointment_',clinical_status:'me_cs_',decision:'cp_decision_'};
	if (Object.hasOwn(prefix,field)) return translated(prefix[field]+raw,t,raw.replaceAll('_',' '));
	if (/^\d{4}-\d\d-\d\dT/.test(raw) && Number.isFinite(Date.parse(raw)))
		return new Intl.DateTimeFormat(lang,{dateStyle:'medium',timeStyle:'medium'}).format(new Date(raw));
	return raw;
}

type Decision =
	| {type:'assignment'; destination: ProfileSummary | undefined}
	| {type:'amendment'; oldId:string; oldFile:string; before:string; after:string; name:string; date:string}
	| {type:'projection'; kind:Kind; fields:ChangeRow[]; target:string; replacing:boolean}
	| {type:'proposal'; change:McpChangeReview; kind:Kind; target:string; fields:ChangeRow[]}
	| {type:'genome'; summary:string; event:string; releases:string}
	| {type:'transfer'|'unsupported'|'unverified'|'other'};

export function reviewModel(item:ReviewItem,profiles:ProfileSummary[],lang:string,t:Translate,docName:(id:string)=>string):Decision {
	const p=item.payload;
	const target = (kind:Kind, data:Fields) => {
		const keys=identity[kind];
		if (!keys.length || !data[keys[0]] && !(kind==='family_member' && data.relationship || kind==='visit' && (data.reason_text || data.period_start))) return '';
		return keys.filter(key=>data[key]!=null && data[key]!=='').map(key=>readable(key,data[key],t,lang,docName)).join(' · ');
	};
	switch(item.kind){
		case 'amended_report': {
			const obs=object(p.observation);
			const after=[obs.printed_value,obs.printed_unit].filter(v=>v!=null).join(' ');
			if (!p.old_observation_id || !p.old_printed_value || !obs.printed_value) return {type:'unverified'};
			return {type:'amendment',oldId:String(p.old_observation_id),oldFile:string(p.old_document_id),before:String(p.old_printed_value),
				after,name:string(obs.printed_name),date:string(obs.effective_at).slice(0,10)};
		}
		case 'document_identity': return {type:'assignment',destination:profiles.find(profile=>profile.id===p.suggested_profile_id &&
			canImport(profile))};
		case 'fhir_unmapped': {
			if (p.projection===null) return {type:'unsupported'};
			const family=p.projection==='family_member';
			const kind=family?'family_member':p.projection==='record'?kindOf(p.record_kind):null;
			const record=object(family?p.member:p.record);
			if (!kind || (!family && !['condition','medication','allergy','immunization','procedure','visit'].includes(kind)) || !target(kind,record)) return {type:'unverified'};
			const fields=Object.entries(record).filter(([key,value])=>value!=null && !['fhir','profile_id','id','src_id'].includes(key))
				.map(([field,after])=>({field,after,hasBefore:false,implied:false}));
			return {type:'projection',kind,fields,target:target(kind,record),replacing:!!p.supersedes};
		}
		case 'mcp_change': {
			const draft=object(p.draft);
			const kind=kindOf(draft.record_kind);
			if (kind==='inbox_import') return {type:'transfer'};
			if (!kind || !['add','correct','retract'].includes(string(draft.op))) return {type:'unverified'};
			if (draft.fields != null && (typeof draft.fields!=='object' || Array.isArray(draft.fields))) return {type:'unverified'};
			if (draft.op === 'add' && draft.target != null || draft.op === 'retract' && draft.fields != null) return {type:'unverified'};
			if (p.next_fields != null && (typeof p.next_fields !== 'object' || Array.isArray(p.next_fields))) return {type:'unverified'};
			const change=p as McpChangeReview;
			const current=target(kind,object(p.previous_fields));
			if (draft.op!=='add' && (!object(draft.target).id || !current || kind==='family_edge')) return {type:'unverified'};
			if (draft.op!=='retract' && !Object.keys(object(draft.fields)).length) return {type:'unverified'};
			return {type:'proposal',change,kind,target:current,fields:changeRows(change)};
		}
		case 'genome_reinterpretation': {
			const safe = {summary:p.summary,['summary_'+lang]:p['summary_'+lang]};
			return {type:'genome',summary:reinterpText(safe,lang),event:string(p.event_id),releases:[p.release_from,p.release_to].filter(Boolean).join(' → ')};
		}
		default:return {type:'other'};
	}
}
export function recoverable(item:ReviewItem){
	return item.kind!=='source_gap' && !(item.kind==='mcp_change' && (!object(item.payload.draft).record_kind || object(item.payload.draft).record_kind==='inbox_import'));
}
