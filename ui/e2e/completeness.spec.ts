import { Buffer } from 'node:buffer';
import { expect, test } from '@playwright/test';

test('25 and 26 a rare type survives paging and stored files never say imported', async ({page}) => {
	const rows = Array.from({length:501},(_,i)=>({
		id:String(i),doc_type:i===500?'other':'lab_report',filename:{text:'Synthetic '+i},flags:{},status:'active',evidence_day:'2026-01-01',import_state:i===0?null:'done'
	}));
	await page.route('**/profiles/alex/documents*',route=>{
		const p = new URL(route.request().url()).searchParams;
		const start = Number(p.get('offset') ?? 0);
		const limit = Number(p.get('limit') ?? 100);
		return route.fulfill({json:{items:rows.slice(start,start+limit),next_offset:start+limit<rows.length ? start+limit : null}});
	});
	await page.goto('/documents?lang=en');
	await expect(page.locator('.filters button')).toHaveCount(3);
	await expect(page.getByRole('row').filter({hasText:'Synthetic 0'})).not.toContainText('Imported');
	await page.getByRole('button',{name:'Show more files'}).click();
	await expect(page.locator('table.docs td.doc')).toHaveCount(200);
});

test('48 failed tiles never imply empty history or offer setup',async ({page})=>{
	await page.route('**/api/jobs*',route=>route.fulfill({status:500}));
	await page.route('**/profiles/*/documents*',route=>route.fulfill({status:500}));
	await page.route('**/api/inboxes',route=>route.fulfill({status:403}));
	await page.goto('/import-review?lang=en');
	await expect(page.locator('.inbox')).toContainText('Not shared with you');
	await expect(page.locator('.inbox')).not.toContainText('nothing imported yet');
	await expect(page.locator('.inbox').getByRole('button',{name:'Retry'}).first()).toBeVisible();
});

test('57 dashboard errors never invite first import',async ({page})=>{
	await page.route('**/dashboard?*',route=>route.fulfill({status:500}));
	await page.goto('/?lang=en');
	await expect(page.getByRole('button',{name:'Retry'}).first()).toBeVisible();
	await expect(page.getByText(/No status for this profile yet/)).toHaveCount(0);
});

test('49 an unavailable drug check can recover in place',async ({page})=>{
	let failed = true;
	await page.route('**/drug-check?*',route=>failed && route.request().url().includes('/api/') ? route.fulfill({status:500}) : route.continue());
	await page.goto('/drug-check?lang=en&drug=codeine');
	const row = page.locator('.medrow').filter({has:page.getByRole('button',{name:'Retry'})}).first();
	const retry = row.getByRole('button',{name:'Retry'});
	await expect(retry).toBeVisible();
	failed = false;
	const before = await page.locator('.medrow').getByRole('button',{name:'Retry'}).count();
	await retry.click();
	await expect(page.locator('.medrow').getByRole('button',{name:'Retry'})).toHaveCount(before-1);
});

test('23 and 24 a second drop cannot replace an unresolved batch of 51 jobs',async ({page})=>{
	const items = Array.from({length:51},(_,i)=>({job_id:i+1,filename:'Synthetic-'+i+'.pdf',sha256:String(i),kind:'pdf'}));
	await page.route('**/api/review?*',route=>route.fulfill({json:{items:[],open:0}}));
	let uploads = 0;
	await page.route('**/api/imports',route=>{
		uploads++;
		return route.fulfill({json:{items}});
	});
	let finished = false;
	const chunks: number[] = [];
	await page.route('**/api/jobs*',route=>{
		const params = new URL(route.request().url()).searchParams;
		const ids = params.get('ids')?.split(',').map(Number) ?? [];
		if (ids.length) chunks.push(ids.length);
		return route.fulfill({json:{jobs:ids.slice(0,Number(params.get('limit') ?? 50)).map(id=>({id,kind:'import.pdf',state:finished?'done':'queued'}))}});
	});
	await page.goto('/import-review?lang=en');
	const choose = page.getByRole('button',{name:'Choose files'});
	await expect(choose).toBeVisible();
	await page.locator('input[type=file]').first().setInputFiles({name:'Synthetic.pdf',mimeType:'application/pdf',buffer:Buffer.from('%PDF-1.4','utf8')});
	await expect(page.locator('td.fname')).toHaveCount(51);
	await expect(choose).toBeDisabled();
	await page.locator('.card.up').evaluate(panel => {
		const dataTransfer = new DataTransfer();
		dataTransfer.items.add(new File(['%PDF-1.4'], 'Second.pdf', { type: 'application/pdf' }));
		panel.dispatchEvent(new DragEvent('drop', { bubbles: true, cancelable: true, dataTransfer }));
	});
	await expect.poll(()=>chunks.slice(0,2)).toEqual([50,1]);
	finished = true;
	await expect(choose).toBeEnabled({timeout:10000});
	expect(uploads).toBe(1);
});

test('22 a pinned document requests its rows even after the first hundred', async ({page}) => {
	const id = 'older';
	const row = {id:'result',kind:'candidate_row',reasons:[],document_id:id,payload:{observation:{printed_name:'Synthetic marker'}}};
	await page.route('**/api/review?*', route => {
		const params = new URL(route.request().url()).searchParams;
		const items = params.get('document_id') === id || params.get('offset') === '100' ? [row] :
			Array.from({length:100},(_,i)=>({...row,id:String(i),document_id:'recent'}));
		return route.fulfill({json:{items,open:101}});
	});
	await page.goto('/import-review?lang=en&doc='+id);
	await expect(page.locator('.imp')).toContainText('Synthetic marker');
});

test('35 Done includes past visits and excludes private or future evidence', async ({page}) => {
	await page.route('**/api/profiles/*/due?*',route=>route.fulfill({json:{items:[{key:'sample',area:'screening',status:'due',title:'Synthetic',src:[]}]}}));
	await page.route('**/api/profiles/*/records/*',route=>{
		const kind = new URL(route.request().url()).pathname.split('/').pop();
		const detail = kind==='procedure'?{performed:'2025-01-01',sensitivity:['private']}:kind==='visit'?{period_start:'2025-01-02T00:00:00Z'}:{occurred:'2099-01-01'};
		return route.fulfill({json:{items:[{kind,id:'one',title:kind,status:'current',detail}]}});
	});
	await page.route('**/api/profiles/*/documents*',route=>route.fulfill({json:{items:[]}}));
	await page.goto('/due?lang=en');
	await page.getByRole('button',{name:'Manage',exact:true}).first().click();
	await page.getByRole('button',{name:'Done',exact:true}).click();
	await expect(page.locator('.recform option[value="encounter:one"]')).toHaveCount(1);
	await expect(page.locator('.recform option')).toHaveCount(2);
});
