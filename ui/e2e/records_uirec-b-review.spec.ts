import {test,expect,type Page} from '@playwright/test';
const doc='00000000-0000-4000-8000-000000000077';
function item(id:string,kind:string,payload:Record<string,unknown>){
	return {id,kind,payload,document_id:null as string|null,created_at:'2026-02-01',status:'open',reasons:[]};
}
const change=(id:string,record_kind:string,previous_fields:Record<string,unknown>,fields:Record<string,unknown>)=>
	item(id,'mcp_change',{draft:{op:'correct',record_kind,target:{id:'sample'},fields},previous_fields,checks:[]});
async function queue(page:Page,items:ReturnType<typeof item>[],lang='en'){
	await page.route('**/api/review?*',route=>route.fulfill({json:{open:items.length,items}}));
	await page.goto('/import-review?lang='+lang);
}
test('09 amendment compares both readings and offers a decision',async({page})=>{
	await page.route('**/api/profiles/*/observations?*',r=>r.fulfill({json:{items:[{id:'old',src:'sample',printed:{unit:'mg/L'},date:'2026-01-01'}]}}));
	await page.route('**/api/review/amended/accept',r=>r.fulfill({json:{status:'accepted',result_ids:['new']}}));
	await queue(page,[item('amended','amended_report',{old_observation_id:'old',old_printed_value:'12',observation:{printed_name:'Sample',printed_value:'14',printed_unit:'mg/L'}})]);
	const row=page.locator('[data-row=amended]');
	await expect(row).toContainText('12');
	await expect(row).toContainText('14 mg/L');
	await expect(row.getByRole('button',{name:/Keep original/})).toBeVisible();
	const sent=page.waitForRequest('**/api/review/amended/accept');
	await row.getByRole('button',{name:'Accept'}).click();
	expect((await sent).postDataJSON()).toEqual({edits:null});
});
test('10 assignment names only an eligible destination',async({page})=>{
	const {profiles}=await (await page.request.get('/api/me')).json();
	const destination=profiles.find((p:{role:string})=>p.role==='guardian');
	expect(destination).toBeDefined();
	await page.route('**/api/profiles/*/documents*',r=>r.fulfill({json:{items:[{id:doc,filename:'Sample.pdf',flags:{},doc_type:'laboratory',status:'active'}]}}));
	await page.route('**/api/review/assign/accept',r=>r.fulfill({json:{status:'accepted',result_ids:[]}}));
	await queue(page,[{...item('assign','document_identity',{suggested_profile_id:destination.id}),document_id:doc},item('hidden','document_identity',{suggested_profile_id:'withheld-id'})]);
	await expect(page.locator('[data-row=assign]')).toContainText(destination.display_name);
	await expect(page.locator('[data-row=hidden]')).not.toContainText('withheld-id');
	await expect(page.locator('[data-row=hidden] button')).toHaveCount(1);
	const sent=page.waitForRequest('**/api/review/assign/accept');
	await page.locator('[data-row=assign]').getByRole('button',{name:/Move and import again/}).click();
	expect((await sent).postDataJSON()).toEqual({edits:{profile_id:destination.id}});
});
test('11 projected doses differ and an unsupported resource has no Accept',async({page})=>{
	await queue(page,[...['1 mg','2 mg'].map((dose,i)=>item('dose'+i,'fhir_unmapped',{projection:'record',record_kind:'medication',record:{name:'Sample',dose_text:dose}})),
		item('unsupported','fhir_unmapped',{projection:null,resource_type:'Unknown'})]);
	for(const i of [0,1]) await expect(page.locator('[data-row=dose'+i+']')).toContainText((i+1)+' mg');
	await expect(page.locator('[data-row=unsupported] button')).toHaveText('Dismiss');
});
test('20 current target is required for a dose-only patch',async({page})=>{
	await queue(page,[change('dose','medication',{name:'Sample',started:'2026-01-01'},{dose_text:'1 mg'}),change('unknown','medication',{},{dose_text:'2 mg'})]);
	await expect(page.locator('[data-row=dose]')).toContainText('Sample');
	await expect(page.locator('[data-row=unknown]').getByRole('button',{name:'Accept'})).toHaveCount(0);
});
test('21 discarded upload needs confirmation and can be cancelled',async({page})=>{
	const writes:string[]=[];
	await page.route('**/api/review/*/reject',r=>{ writes.push(new URL(r.request().url()).pathname);return r.fulfill({json:{}}); });
	await page.route('**/api/imports/review/*',r=>r.fulfill({json:{proposal_id:'transfer',filename:'Sample.pdf',token_label:'Sample sender',bytes:123}}));
	await queue(page,[change('transfer','inbox_import',{},{format:'pdf'}),change('other','inbox_import',{},{format:'pdf'})]);
	const row=page.locator('[data-row=transfer]');
	await row.getByRole('button',{name:'Reject'}).click();
	await expect(row).toContainText('Sample.pdf');
	await row.getByRole('button',{name:'Cancel'}).click();
	expect(writes).toEqual([]);
	await row.getByRole('button',{name:'Reject'}).click();
	await row.getByRole('button',{name:'Delete for good'}).click();
	await expect.poll(()=>writes).toEqual(['/api/review/transfer/reject']);
});
test('28 rejected items support recovery after navigation',async({page})=>{
	const rejected={...item('lab','candidate_row',{observation:{printed_name:'Sample'}}),status:'rejected'};
	let reopened=false;
	await page.route('**/api/review?*',r=>r.fulfill({json:{items:r.request().url().includes('rejected')&&!reopened?[rejected]:[],open:0}}));
	await page.route('**/api/review/lab/reopen',r=>{reopened=true;return r.fulfill({json:{}});});
	await page.goto('/import-review?lang=en');
	await page.getByRole('button',{name:'Rejected items'}).click({timeout:5000});
	await page.getByRole('button',{name:/Reopen.*Sample/}).click();
	await expect.poll(()=>reopened).toBe(true);
});
test('46 locating evidence by keyboard leaves choices untouched',async({page})=>{
	await page.route('**/api/documents/'+doc,r=>r.fulfill({json:{id:doc,filename:'Sample.pdf',mime:'application/pdf',flags:{},pages:2,
		pages_info:[1,2].map(page_no=>({page_no,width_pt:600,height_pt:800,text_layer_ok:true,flags:{}}))}}));
	const rows=[1,2].map(page=>({input:{page,name:'Sample '+page,value:'5'},observation:{},grounding:'grounded',bbox:[5,5,30,30]}));
	await queue(page,[{...item('proposal','agent_proposal',{kind:'observations',rows}),document_id:doc}]);
	await page.goto('/import-review?lang=en&doc='+doc);
	const buttons=page.locator('.pr').getByRole('button',{name:/Show on the page/});
	await expect(buttons).toHaveCount(2);
	for(const b of await buttons.all()){ await b.focus(); await b.press('Enter'); await expect(b).toHaveAttribute('aria-pressed','true'); }
	await expect(page.locator('.dochd button[aria-pressed=true]')).toHaveText('p2');
	await expect(page.locator('.box.on')).toHaveAttribute('title','Sample 2');
	await expect(page.locator('.pr input:checked')).toHaveCount(2);
});
test('47 safe change summary never shows protected fields',async({page})=>{
	await queue(page,[item('alert','genome_reinterpretation',{summary_en:'Synthetic change',withheld:true,gene:'SECRET_SAMPLE',event_id:'event'})]);
	const row=page.locator('[data-row=alert]');
	await expect(row).toContainText('Synthetic change');
	await expect(row).not.toContainText('SECRET_SAMPLE');
});
test('51 translated proposals have readable nested values',async({page})=>{
	await queue(page,[change('family','family_member',{display_name:'Sample'},{conditions:[{text:'Synthetic'}],deceased:true})],'es');
	const row=page.locator('[data-row=family]');
	await expect(row).toContainText('Synthetic');
	await expect(row).not.toContainText(/family_member|\{"|true/);
});
