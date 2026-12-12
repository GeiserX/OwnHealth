import { expect, test, type Locator, type Page } from '@playwright/test';

async function viewer(page:Page) {
	await page.route('**/api/me', async route => {
		const me = await (await route.fetch()).json();
		const active=me.profiles.find((p:{slug:string})=>p.slug==='alex');
		Object.assign(active,{role:'viewer', can_manage:false, scopes:['read:summary','read:records']});
		me.profiles.filter((p:{slug:string})=>p.slug!==active.slug).forEach((p:{can_manage:boolean}) => p.can_manage=true);
		await route.fulfill({json:me});
	});
}
test('42 release destinations require management', async ({page})=>{
	await viewer(page);
	await page.route('**/api/inboxes/quarantine?*',route=>route.fulfill({json:{items:[{
		id:'held',received_at:'2026-01-01T00:00:00Z',sender:'sample@example.invalid',attachments:[],reason:'unknown_sender'
	}]}}));
	await page.goto('/inbox?lang=en');
	await page.getByRole('button',{name:'Release',exact:true}).click();
	await expect(page.locator('.qt select')).toBeVisible();
	await expect(page.locator('.qt select')).not.toContainText('Alex Rivera');
});
test('43 import actions disappear for a viewer',async ({page})=>{
	await viewer(page);
	await page.goto('/import-review?lang=en');
	await expect(page.getByRole('heading',{level:1})).toBeVisible();
	await expect(page.getByRole('button',{name:/^(Upload|Health card)$/})).toHaveCount(0);
	await expect(page.locator('input[type=file]')).toHaveCount(0);
});
test('58 file name search exposes the scope restriction',async ({page})=>{
	await viewer(page);
	await page.goto('/documents?lang=en');
	const search = page.locator('form.search input');
	await expect(search).toHaveAccessibleName(/Search file names/);
	await expect(search).toHaveAccessibleDescription(/only file names/);
});
const records = ['current','current','superseded'].map((status,i)=>({
	id:'version'+i,src:'source'+i,kind:'medication',title:'Sample A',status,status_reason:i===2?'Earlier version':null,recorded_at:'2025-01-01T00:00:00Z',
	detail:{name:'Sample A',strength:'10 mg',started:'2025-0'+(i+1)+'-01'}
}));
test('52 actions identify each dated course',async ({page})=>{
	await page.route('**/records/medication?*',route=>route.fulfill({json:{items:records}}));
	await page.goto('/drug-check?lang=en');
	for(const day of ['2025-01-01','2025-02-01']) {
		await expect(page.getByRole('button',{name:new RegExp('Correct.*Sample A.*'+day)})).toHaveCount(1);
	}
});
async function contrast(locator:Locator) {
	const ratio=await locator.first().evaluate(el=>{
		const channels=(css:string)=>css.match(/[\d.]+/g)!.slice(0,3).map(Number);
		const luminance=(rgb:number[])=>rgb.reduce((sum,c,i)=>{
			const s=c/255;
			return sum+[.2126,.7152,.0722][i]*(s<=.04045?s/12.92:((s+.055)/1.055)**2.4);
		},0);
		let opacity=1;
		let bg:number[]=[];
		for(let n:Element|null=el;n;n=n.parentElement){
			const style=getComputedStyle(n);
			opacity*=Number(style.opacity);
			if(!bg.length && style.backgroundColor.startsWith('rgb(')) bg=channels(style.backgroundColor);
		}
		const fg=channels(getComputedStyle(el).color).map((c,i)=>c*opacity+bg[i]*(1-opacity));
		return (luminance(fg)+.05)/(luminance(bg)+.05);
	});
	expect(ratio).toBeGreaterThanOrEqual(4.5);
}
test('53 historical metadata has full contrast',async ({page})=>{
	await page.route('**/records/medication?*',route=>route.fulfill({json:{items:records}}));
	await page.goto('/drug-check?lang=en');
	for(const selector of ['.muted','.dim','.src']) await contrast(page.locator('.hist .old '+selector));
	await page.route('**/api/profiles/*/documents*',route=>route.fulfill({json:{items:[
		{id:'old',filename:'sample.pdf',status:'retracted',flags:{},provider_name:'LabNorte'}
	]}}));
	await page.goto('/documents?lang=en');
	await contrast(page.locator('.gone .doc .dim'));
});
