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
	const card=page.locator('.card',{has:page.getByRole('heading',{name:'Records',exact:true})});
	await card.getByRole('button',{name:'Visit',exact:true}).click();
	const row=card.locator('.p2row',{hasText:'Synthetic clinic'});
	await expect(row).toContainText('2026-02-13');
	await row.getByRole('button',{name:/Correct/}).click();
	await expect(page.getByRole('dialog').locator('input[type=date]')).toHaveValue('2026-02-13');
});
