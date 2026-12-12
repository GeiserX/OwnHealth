import { expect, test } from '@playwright/test';

test('31 same names remain distinct on a phone and in the Share picker', async ({page}) => {
	await page.setViewportSize({width:360,height:740});
	await page.route('**/api/me',async route=>{
		const me=await (await route.fetch()).json();
		me.profiles=me.profiles.filter((p:{slug:string})=>['alex','lucia'].includes(p.slug)).map((p:object)=>({...p,display_name:'Alex Example',initials:'AE'}));
		await route.fulfill({json:me});
	});
	await page.goto('/share?lang=en');
	await expect(page.locator('.phone-profile')).toBeVisible();
	await expect(page.getByRole('button',{name:'Alex Example · alex',exact:true})).toBeAttached();
	const options=page.locator('main select option');
	await expect(options).toHaveCount(2);
	expect(new Set(await options.allTextContents()).size).toBe(2);
	const lucia=page.getByRole('button',{name:'Alex Example · lucia',exact:true});
	await lucia.focus();
	await page.keyboard.press('Enter');
	await expect(lucia).toHaveAttribute('aria-pressed','true');
	await expect(page.locator('.phone-profile')).toHaveValue('lucia');
	await page.locator('.phone-profile').selectOption({label:'Alex Example · alex'});
	await expect(page.getByRole('button',{name:'Alex Example · alex',exact:true})).toHaveAttribute('aria-pressed','true');
});

test('27 failed logout covers records and retries, callback failures are visible',async({page})=>{
	await page.route('**/api/auth/logout',r=>r.fulfill({status:500}));
	await page.goto('/settings?lang=en&auth_error=oidc_not_linked');
	await expect(page.getByText(/not linked to an account/)).toBeVisible();
	await page.getByRole('button',{name:'Log out'}).click();
	await expect(page.getByText(/Sign-out failed/)).toBeVisible();
	await expect(page.locator('.profiles')).toHaveCount(0);
	await page.route('**/api/auth/logout',r=>r.fulfill({status:401}));
	await page.getByRole('button',{name:'Retry'}).click();
	await expect(page).toHaveURL(/\/login/);
});

test('37 the initial notice failure has a retry even without data',async({page})=>{
	await page.route('**/api/notifications',r=>r.fulfill({status:503}),{times:1});
	await page.goto('/?lang=en');
	const retry=page.locator('.top').getByRole('button',{name:'Retry'});
	await expect(retry).toBeVisible();
	await retry.click();
	await expect(retry).toHaveCount(0);
});

test('28 repeated genome searches prefill the lookup without reading raw calls',async({page})=>{
	let raw=0;
	await page.route('**/genome/variant*',route=>{raw++;return route.fulfill({json:{calls:[]}});});
	await page.goto('/genome?lang=en&q=rs42');
	await expect(page.locator('#rsid')).toHaveValue('rs42');
	await page.locator('.search input').fill('rs24');
	await page.locator('.search input').press('Enter');
	await expect(page.locator('#rsid')).toHaveValue('rs24');
	expect(raw).toBe(0);
});

test('38 late and empty deliveries after a share navigation',async({page})=>{
	await page.goto('/share?received=1&lang=en');
	await expect(page.locator('main input[type=file]')).toBeAttached();
	const deliver = (empty:boolean) => page.evaluate(empty => navigator.serviceWorker.dispatchEvent(new MessageEvent('message',{data:{type:'share-files',files:empty?[]:[new File(['sample'],'example.pdf',{type:'application/pdf'})]}})),empty);
	await deliver(true);
	await expect(page.locator('main .note[role=status]')).toBeVisible();
	await deliver(false);
	await expect(page.getByText('example.pdf')).toBeVisible();
	await expect(page.locator('main .note[role=status]')).toHaveCount(0);
});

test('04 masked recipients have distinct references and only an existing share can be withdrawn',async({page})=>{
	let body:unknown;
	const ids=['00000000-0000-4000-8000-000000000001','00000000-0000-4000-8000-000000000002'];
	await page.route('**/api/profiles/alex/family-shares',r=>{
		if(r.request().method()==='PUT'){
			body=r.request().postDataJSON();
			return r.fulfill({json:{categories:[]}});
		}
		const items=ids.map((profile,i)=>({profile,masked:true,display_name:null,minor:null,history:false,categories:i===1&&!body?['labs']:[]}));
		return r.fulfill({json:{profile:'alex',minor:false,categories:['labs','cascade'],items}});
	});
	await page.goto('/family?lang=en');
	const boxes=page.locator('[aria-labelledby=fam-share-h] input[type=checkbox]');
	await expect(boxes).toHaveCount(4);
	await expect(boxes.nth(0)).toBeDisabled();
	await expect(boxes.nth(2)).toHaveAccessibleName(new RegExp(ids[1]));
	await boxes.nth(2).click();
	await page.locator('[aria-labelledby=fam-share-h]').getByRole('button',{name:'Revoke',exact:true}).click();
	await expect.poll(()=>body).toEqual({target:ids[1],categories:[]});
});

test('34 and 35 the displayed reference and local expiry identify one of two identical links',async({page})=>{
	const ids=['11111111-1111-4000-8000-000000000001','11111111-1111-4000-8000-000000000002'];
	let deleted='';
	await page.route('**/api/profiles/alex/shl',r=>r.fulfill({json:{open:['read:summary'],items:ids.map(id=>({
		id,label:null,passcode:false,categories:['read:summary'],created_at:'2026-12-12T23:30Z',expires_at:'2099-12-12T23:30Z',
		state:'active',opened:0,reason:null,last_access_at:null
	}))}}));
	await page.route('**/api/profiles/alex/shl/*',r=>{
		deleted=r.request().url();
		return r.fulfill({json:{id:ids[1],revoked:true}});
	});
	await page.goto('/links?lang=en');
	const row=page.getByTestId('shl-row').filter({hasText:ids[1]});
	await expect(row).toContainText(/2099.*\d\d:\d\d/);
	await row.getByRole('button',{name:new RegExp('Revoke.*'+ids[1])}).click();
	await expect(row.getByText(new RegExp(ids[1]))).toHaveCount(2);
	await row.getByRole('button',{name:'Revoke',exact:true}).click();
	await expect.poll(()=>deleted).toContain('/shl/'+ids[1]);
});

test('30 facts-only variant displays its GT, source and translated unknown state',async({page})=>{
	await page.route('**/api/profiles/alex/genome/variant?*',r=>r.fulfill({json:{calls:[{gt:'0/1',source:'Example array',zygosity:'unknown',call_state:'no_call'}],limitations:[]}}));
	await page.goto('/genome?lang=en');
	await page.getByRole('button',{name:'Lookup variant'}).click();
	await page.locator('#rsid').fill('rs42');
	await page.locator('form').filter({has:page.locator('#rsid')}).getByRole('button',{name:'Search'}).click();
	for(const text of ['GT 0/1','Example array','Unknown','No reliable result']) await expect(page.locator('dl.lk')).toContainText(text);
});

test('38 signed-out Share keeps the initiating document while signing in',async({page})=>{
	let signed=false;
	await page.route('**/api/me',r=>signed?r.continue():r.fulfill({status:401}));
	await page.route('**/api/auth/state',r=>r.fulfill({json:{setup_needed:false,passkeys_possible:false,password_allowed:true,oidc:{enabled:false}}}));
	await page.route('**/api/auth/password/login',r=>{signed=true;return r.fulfill({json:{user_id:'example'}});});
	await page.goto('/share?received=1&lang=en');
	await page.locator('input[autocomplete=username]').fill('Alex Example');
	await page.locator('input[type=password]').fill('synthetic example');
	await page.evaluate(()=>document.documentElement.dataset.initiator='yes');
	await page.locator('form button[type=submit]').click();
	await expect(page.locator('main input[type=file]')).toBeAttached();
	await expect(page.locator('html')).toHaveAttribute('data-initiator','yes');
});

test('40 and 47 the first-run date has a full row and a visible boundary on a narrow screen',async({page})=>{
	await page.setViewportSize({width:320,height:800});
	await page.route('**/api/me',r=>r.fulfill({status:401}));
	await page.route('**/api/auth/state',r=>r.fulfill({json:{setup_needed:true,passkeys_possible:true,oidc:{enabled:false}}}));
	await page.goto('/login?lang=es');
	const date=page.locator('.su-row input[type=date]');
	await date.fill('2001-01-02');
	await expect(date).toHaveCSS('border-top-color','rgb(118, 138, 160)');
	expect(await date.evaluate(el=>el.clientWidth)).toBeGreaterThan(180);
	await date.focus();
	await expect(date).toHaveCSS('outline-style','solid');
	await page.locator('.su-row select').selectOption('unknown');
	await page.locator('.su-row').evaluate(el=>{el.style.fontSize='200%';});
	expect(await page.locator('.su-row').evaluate(el=>el.scrollWidth<=el.clientWidth)).toBe(true);
});

test('26 the chosen invitation language follows enrollment through the first signed-in page', async ({page, browser, baseURL}) => {
	await page.goto('/family?lang=en');
	await page.getByRole('button',{name:'Invite member',exact:true}).click();
	const form=page.locator('form[aria-labelledby=fm-inv-h]');
	await form.locator('input[autocomplete=off]').fill('Example Invitee');
	await form.locator('select').first().selectOption('es');
	await form.getByRole('button',{name:'Create invite'}).click();
	const link=new URL((await page.getByTestId('invite-url').innerText()).trim());
	expect(link.searchParams.get('lang')).toBe('es');
	const guest=await browser.newContext({baseURL,locale:'fr-FR'});
	try {
		const enroll=await guest.newPage();
		await enroll.goto(link.pathname+link.search);
		await expect(enroll.locator('html')).toHaveAttribute('lang','es');
		await enroll.locator('input[autocomplete=new-password]').fill('example-password-1234');
		await enroll.locator('form button[type=submit]').click();
		await expect(enroll.getByTestId('recovery-codes')).toBeVisible();
		await enroll.getByRole('link',{name:'Continuar'}).click();
		await expect(enroll).toHaveURL(/\/$/);
		await expect(enroll.locator('html')).toHaveAttribute('lang','es');
	} finally { await guest.close(); }
});
