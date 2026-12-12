import { expect, test, type Page } from '@playwright/test';

async function review(page: Page, marker = () => 'Marker') {
	const profile_id = (await (await page.request.get('/api/me')).json()).profiles.find((p: {slug:string}) => p.slug === 'alex').id;
	const docs = ['a','b'].map(id => ({ id, profile_id, flags: {}, filename: {text: id + '.pdf'}, mime: 'application/pdf', pages_info: [], open_review: 1 }));
	const items = docs.map(d => ({id: d.id, status:'open', profile_id, document_id: d.id, kind:'candidate_row', reasons:[], payload:{observation:{printed_name:'Marker'}}}));
	const proposal = {...items[0], id:'proposal', kind:'agent_proposal', payload:{kind:'observations',rows:[0,1].map(i => ({
		input:{name:'Marker '+i,value:i}, grounding:i?'ungrounded':'grounded', observation:{}, bbox:[1,1,2,2]
	}))}};
	await page.route('**/profiles/alex/documents*', route => route.fulfill({json:{items:docs}}));
	await page.route('**/api/documents/*', route => route.fulfill({json:docs.find(d => route.request().url().endsWith(d.id))}));
	await page.route('**/api/review?*', route => {
		const current = items.map(row => ({...row, payload:{observation:{printed_name:marker()}}}));
		return route.fulfill({json:{items:[...current,proposal], open:3}});
	});
	await page.goto('/import-review?lang=en&doc=a');
}

test('08 withdrawal text cannot follow the selected file or Back', async ({page}) => {
	await review(page);
	await page.locator('.rowacts .no').click();
	await page.locator('.rejdoc input').fill('Only for A');
	await page.locator('.dochd select').selectOption('b');
	await expect(page.locator('.rejdoc')).toHaveCount(0);
	await page.goBack();
	await page.locator('.rowacts .no').click();
	await expect(page.locator('.rejdoc input')).toHaveValue('');
});

test('12 failed proposal keeps explicit exceptions across reload', async ({page}) => {
	let refreshed = false;
	await page.route('**/review/proposal/accept', route => {
		refreshed = true;
		return route.fulfill({status:409});
	});
	await review(page, () => refreshed ? 'Refreshed marker' : 'Initial marker');
	const boxes = page.locator('.prop .pr input');
	await boxes.first().uncheck();
	await boxes.last().check();
	const accepted = page.waitForRequest(r => r.url().endsWith('/review/proposal/accept'));
	await page.locator('.prop .pr .ok').click();
	expect((await accepted).postDataJSON().edits.rows).toEqual([1]);
	// Wait for the new queue to render, including the other tile requests.
	await expect(page.locator('.imp button.nm').first()).toHaveText('Refreshed marker');
	await expect(boxes.first()).not.toBeChecked();
	await expect(boxes.last()).toBeChecked();
	const retry = page.waitForRequest(r => r.url().endsWith('/review/proposal/accept'));
	await page.locator('.prop .pr .ok').click();
	expect((await retry).postDataJSON().edits.rows).toEqual([1]);
});

test('15 no earlier guidance under another name', async ({page}) => {
	await page.goto('/drug-check?lang=en&drug=codeine');
	const input = page.locator('form.search.big input');
	const result = page.locator('form.search.big ~ .drug');
	await expect(result).toBeVisible();
	await input.fill('warfarin');
	await expect(result).toHaveCount(0);
	await expect(page.locator('form.search.big .chip')).toHaveCount(0);
	await input.clear();
	await expect(result).toHaveCount(0);
	await input.fill('warfarin');
	await page.locator('form.search.big button').click();
	await expect(page.getByRole('heading',{name:/warfarin/i})).toBeVisible();
});

test('41 reselect and return keep email setup', async ({page}) => {
	await page.goto('/inbox?lang=en');
	await page.getByRole('button',{name:'Add source'}).first().click();
	const host = page.getByPlaceholder('imap.rivera.example');
	await host.fill('mail.synthetic.example');
	const email = page.getByRole('radio',{name:'Email in'});
	await email.click();
	await expect(host).toHaveValue('mail.synthetic.example');
	await email.press('ArrowRight');
	await expect(host).toHaveCount(0);
	await email.click();
	await expect(host).toHaveValue('mail.synthetic.example');
});

test('50 switch clears the previous timeline country', async ({page}) => {
	await page.route('**/api/profiles/*/timeline?*', route => {
		const alex = route.request().url().includes('/alex/');
		const date = '2025-01-01';
		const title = alex ? 'First visit' : 'Second visit';
		const label = alex ? 'First course' : 'Second course';
		return route.fulfill({ json: {
			events:[{type:'visit', date, title, country:alex ? 'ES' : null, flags:[]}],
			spans:[{type:'medication',label,segments:[{date,end:null,label,src:null,src_label:null}]}],
			withheld:{by_scope:[]}
		} });
	});
	await page.goto('/timeline?lang=en');
	await page.locator('.filters button').filter({hasText:/^ES$/}).click();
	await expect(page.locator('.tl .ev')).toContainText('First visit');
	await page.getByRole('button',{name:'Lucía Rivera',exact:true}).click();
	await expect(page.locator('.ph .sub')).toContainText('Lucía Rivera');
	await expect(page.locator('.tl .ev')).toContainText('Second visit');
	await expect(page.locator('.lrow .lname').filter({hasText:'Second course'})).toBeVisible();
	await expect(page.locator('.filters button').filter({hasText:/^ES$/})).toHaveCount(0);
});

test('36 a pending correction locks fields and a failed save keeps the draft', async ({page}) => {
	let finish!: () => void;
	const wait = new Promise<void>(resolve => { finish = resolve; });
	await page.route('**/records/medication/*/correct',async route => {
		await wait;
		await route.fulfill({status:409});
	});
	await page.goto('/drug-check?lang=en');
	const row = page.locator('.medrow').first();
	await row.getByRole('button',{name:'Correct',exact:true}).click();
	const reason = row.getByLabel('Reason for the change');
	await reason.fill('Synthetic change');
	const saving = page.waitForRequest(r => r.url().endsWith('/correct'));
	await row.getByRole('button',{name:'Save as new version'}).click();
	await saving;
	try {
		await expect(reason).toBeDisabled();
	} finally {
		finish();
	}
	await expect(reason).toBeEnabled();
	await expect(reason).toHaveValue('Synthetic change');
});

test('40 PDF passwords never follow another sender', async ({page}) => {
	const source = {id:'src',kind:'email',label:'Synthetic',config:{},enabled:true,consecutive_failures:0,stale:false};
	const senders = ['a','b'].map(id=>({id,profile_id:'profile',pattern:id+'@rivera.example',pdf_passwords:[]}));
	await page.route('**/api/inboxes', route=>route.fulfill({json:{items:[source]}}));
	await page.route('**/api/inboxes/src/senders', route=>route.fulfill({json:{items:senders}}));
	await page.goto('/inbox?lang=en');
	await page.getByRole('button',{name:'Senders',exact:true}).click();
	const toggle = page.getByRole('button',{name:'PDF password',exact:true});
	await toggle.first().click();
	const password = page.locator('.sr input[type=password]');
	await password.fill('synthetic-example');
	await toggle.last().click();
	await expect(password).toHaveValue('');
	await toggle.first().click();
	await expect(password).toHaveValue('');
});
