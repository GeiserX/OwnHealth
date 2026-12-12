import { expect, test } from '@playwright/test';

test('01 card creation sends every reviewed version even if excluded', async ({page}) => {
	await page.goto('/summary?lang=en');
	const card = page.locator('.ice');
	await card.locator('details summary').first().click();
	await card.locator('details input').first().uncheck();
	const request = page.waitForRequest(r => r.method() === 'POST' && r.url().endsWith('/ice'));
	await card.locator('button.pri').click();
	const body = (await request).postDataJSON();
	expect(body.reviewed_ids).toContain(body.left_out[0]);
});

test('07 changing profile clears pinned preview parameters', async ({page}) => {
	const me = await (await page.request.get('/api/me')).json();
	const profile_id = me.profiles.find((p:{slug:string}) => p.slug === 'alex').id;
	await page.route('**/api/documents/pinned', route => route.fulfill({json:{
		id:'pinned',profile_id, filename:{text:'Synthetic A.pdf'},pages_info:[],flags:{},mime:'application/pdf'
	}}));
	await page.goto('/import-review?lang=en&doc=pinned&page=2');
	await expect(page.locator('.dochd')).toContainText('Synthetic A.pdf');
	await page.getByRole('button',{name:'Lucía Rivera',exact:true}).click();
	await expect(page).not.toHaveURL(/[?&](doc|page|item)=/);
	await expect(page.locator('.dochd').filter({hasText:'Synthetic A.pdf'})).toHaveCount(0);
});

test('06 and 44 bulk acceptance submits the displayed candidates as one transaction', async ({page}) => {
	const profile_id = (await (await page.request.get('/api/me')).json()).profiles.find((p:{slug:string}) => p.slug === 'alex').id;
	const doc = {id:'pinned',profile_id,filename:{text:'Synthetic A.pdf'},pages_info:[],flags:{},mime:'application/pdf'};
	const items = ['first','second','third'].map(id => ({id, profile_id, document_id:doc.id, kind:'candidate_row',status:'open',row_conf:1,reasons:[],payload:{observation:{printed_name:id}}}));
	await page.route('**/api/documents/pinned', route => route.fulfill({json:doc}));
	await page.route('**/api/review?*', route => route.fulfill({json:{items,open:3}}));
	const requests: unknown[] = [];
	await page.route('**/api/review/**', route => {
		requests.push(route.request().postDataJSON());
		return route.fulfill({status:409});
	});
	await page.goto('/import-review?doc=pinned&lang=en');
	await page.getByRole('button',{name:/Accept the rows/}).click();
	await expect.poll(() => requests).toEqual([expect.objectContaining({item_ids:items.map(i => i.id),profile_id})]);
	for (const box of await page.locator('.imp input[type=checkbox]').all()) await box.check();
	await page.getByRole('button',{name:'Accept selected (3)'}).click();
	await expect.poll(() => requests[1]).toMatchObject({item_ids:items.map(i => i.id),selected:true});
});

test('16 confirming a release retries the same person and sender choice', async ({page}) => {
	const items = ['a','b'].map(id => ({id, source_id:'source',received_at:new Date().toISOString(),sender:{text:id+'@rivera.example'},reason:'unknown_sender',attachments:[]}));
	await page.route('**/api/inboxes/quarantine?*',route => route.fulfill({json:{items}}));
	const calls: unknown[] = [];
	await page.route('**/quarantine/a/release', route => {
		calls.push(route.request().postDataJSON());
		return calls.length === 1 ? route.fulfill({status:403,json:{detail:{code:'step_up_required'}}}) : route.fulfill({json:{document_ids:[]}});
	});
	await page.route('**/step-up/begin',route => route.fulfill({json:{method:'password'}}));
	await page.route('**/step-up/finish',route => route.fulfill({json:{ok:true}}));
	await page.goto('/inbox?lang=en');
	const release = page.getByRole('button',{name:'Release',exact:true});
	await release.first().click();
	await page.locator('.rel select').selectOption({label:'Lucía Rivera'});
	await page.getByRole('button',{name:'Release and allow sender'}).click();
	const dialog = page.getByRole('dialog');
	await expect(dialog).toContainText('Lucía Rivera');
	await expect(release.last()).toBeDisabled();
	await dialog.getByLabel('Password').fill('synthetic-pass-phrase-10');
	await dialog.getByRole('button',{name:'Confirm'}).click();
	await expect.poll(() => calls.length).toBe(2);
	expect(calls[1]).toEqual(calls[0]);
});
