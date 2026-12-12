import {test,expect} from '@playwright/test';
test.use({timezoneId:'Europe/Madrid'});

test('33 appointment gap and repeated hour',async ({page})=>{
	await page.goto('/care-plans?lang=en');
	await page.getByRole('button',{name:'New appointment'}).click();
	const start=page.locator('input[type=datetime-local]').first();
	await start.fill('2027-03-28T02:30');
	await expect(page.getByText(/time does not exist/)).toBeVisible();
	await start.fill('2027-10-31T02:30');
	await expect(page.getByRole('option',{name:/UTC\+/})).toHaveCount(2);
});

test('14, 37, 38, 39 medicine versions, local start day and explicit decisions',async ({page})=>{
	await page.clock.setFixedTime(new Date('2027-01-10T23:30:00Z'));
	const items=['Brand A','Brand B','Brand C'].map((name,i)=>({
		id:'synthetic'+i,src:'source'+i,title:name,kind:'medication',recorded_at:'2027-01-01T00:00:00Z',
		status:i===0?'superseded':'current',detail:{name,ingredient:'Synthetic ingredient',code:'sample',strength:(i+1)+' mg',
			started:'2027-01-'+(i+10),med_status:i===2?'on_hold':'active'}
	}));
	await page.route('**/records/medication?*',route=>route.fulfill({json:{items}}));
	await page.goto('/drug-check?lang=en');
	await expect.soft(page.locator('.hist')).toContainText('Brand A');
	await expect.soft(page.locator('.hist').getByRole('button',{name:/Correct.*Brand C/})).toBeVisible();
	const current=page.locator('section[aria-labelledby=med-current] .medrow').filter({hasText:'Brand B'});
	await expect(current).toBeVisible();
	await current.getByRole('button',{name:/Correct/}).click();
	await current.getByLabel('Medicine or supplement').fill('Brand D');
	await expect(current.getByRole('option',{name:/Remove ingredient/})).toHaveCount(1);
	await expect(current.getByRole('option',{name:'On hold'})).toHaveCount(1);
});

test('55 calendar age is local to the reader',async ({page})=>{
	await page.clock.setFixedTime(new Date('2027-01-13T08:00:00Z'));
	await page.route('**/api/inboxes/quarantine?*',route=>route.fulfill({json:{items:[{
		id:'sample',received_at:'2027-01-11T17:00:00Z',sender:'sample@example.invalid',attachments:[],reason:'unknown_sender'
	}]}}));
	await page.goto('/inbox?lang=en');
	await expect(page.locator('.qt tbody')).toContainText('2027-01-11');
});

test('34 the visit editor and list agree on the local day',async ({page})=>{
	await page.route('**/records/visit*',route=>route.fulfill({json:{items:[{
		id:'visit',title:'Synthetic clinic',kind:'visit',status:'current',detail:{
			period_start:'2026-02-12T23:30:00Z',period_end:'2026-02-13T00:15:00Z',reason_text:'Synthetic clinic'
		}
	}]}}));
	await page.goto('/timeline?lang=en');
	const card=page.locator('.card',{has:page.getByRole('heading',{name:/^Records/})});
	await card.getByRole('button',{name:'Visit',exact:true}).click();
	const row=card.locator('.p2row',{hasText:'Synthetic clinic'});
	await expect(row).toContainText('2026-02-13');
	await row.getByRole('button',{name:/Correct/}).click();
	await expect(page.getByRole('dialog').locator('input[type=date]')).toHaveValue('2026-02-13');
});

test('14, 38 a coded correction, pause and resume replace a single course', async ({ page }) => {
	const profile = 'course-' + crypto.randomUUID().slice(0, 8);
	const created = await page.request.post('/api/household/profiles', {
		data: { slug: profile, display_name: 'Sample profile', role: 'guardian', relationship: 'other' }
	});
	expect(created.status()).toBe(201);
	const base = '/api/profiles/' + profile;
	try {
		const url = base + '/records/medication';
		const added = await page.request.post(url, { data: {
			name: 'Sample brand A', ingredient: 'Sample ingredient', code: '123', code_system: 'example', started: '2025-01-01'
		} });
		expect(added.status()).toBe(201);
		await page.addInitScript(slug=>localStorage.setItem('oh.profile',slug),profile);
		await page.goto('/drug-check?lang=en');
		const current = page.locator('section[aria-labelledby=med-current]');
		await current.getByRole('button',{name:/Correct/}).click();
		const form = current.getByRole('form');
		await form.getByLabel('Medicine or supplement').fill('Sample brand B');
		const decision = form.getByRole('combobox',{name:/medicine name changed/});
		await expect(decision).toBeVisible();
		await decision.selectOption('remove');
		await form.getByLabel('Reason for the change').fill('Synthetic correction');
		const query = page.waitForRequest(r => new URL(r.url()).searchParams.get('drug')==='Sample brand B');
		await form.getByRole('button',{name:'Save as new version'}).click();
		await query;
		await expect(current).toContainText('Sample brand B');
		for (const state of ['on_hold','active']) {
			const section=state==='active'?page.locator('.hist'):current;
			await section.getByRole('button',{name:/Correct/}).click();
			const editor=section.getByRole('form');
			await editor.getByRole('combobox',{name:'Status',exact:true}).selectOption(state);
			await editor.getByLabel('Reason for the change').fill('Synthetic course change');
			await editor.getByRole('button',{name:'Save as new version'}).click();
			await expect(editor).toHaveCount(0);
			await page.reload();
			await expect(current.locator('.medrow')).toHaveCount(state==='active'?1:0);
		}
		const {items}=await (await page.request.get(url)).json();
		expect(items).toHaveLength(1);
		expect(items[0].detail).toMatchObject({name:'Sample brand B',ingredient:null,code:null,med_status:'active'});
	} finally {
		await page.request.delete(base,{params:{confirm:profile}});
	}
});
