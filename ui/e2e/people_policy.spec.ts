import {test,expect} from '@playwright/test';

test('01 and 20 editing a temporary grant preserves expiry and renewal is explicit', async ({page})=>{
	const expires = '2099-01-01T00:00:00.123456Z';
	let body:unknown;
	await page.route('**/api/household',async route=>{
		const data=await (await route.fetch()).json();
		const sam=data.members.find((m:{own_profile:string})=>m.own_profile==='sam');
		data.grants=[{user_id:sam.user_id,profile:'alex',role:'caregiver',active:true,categories:['read:summary'],expires_at:expires},
			{user_id:sam.user_id,profile:'lucia',role:'viewer',active:false,categories:['read:summary'],expires_at:'2020-01-01T00:00:00Z'}];
		await route.fulfill({json:data});
	});
	await page.route('**/api/grants',r=>{body=r.request().postDataJSON();return r.fulfill({json:{ok:true}});});
	await page.goto('/settings?lang=en');
	const row=page.getByRole('row').filter({hasText:'Alex Rivera'}).filter({hasText:'Sam Rivera'}).first();
	await row.getByRole('button',{name:/Edit/}).click();
	await row.getByRole('combobox').selectOption('viewer');
	await row.getByRole('button',{name:'Save'}).click();
	await expect.poll(()=>body).toMatchObject({profile:'alex',role:'viewer',categories:['read:summary'],expires_at:expires});
	const expired=page.getByRole('row').filter({hasText:'Expired'}).first();
	await expired.getByRole('button',{name:/Renew access/}).click();
	await expired.locator('[type=datetime-local]').fill('');
	await expect(expired.getByRole('button',{name:'Save'})).toBeDisabled();
	await expired.getByRole('checkbox',{name:'Renew access'}).check();
	await expect(expired.getByRole('button',{name:'Save'})).toBeEnabled();
});

test('32 viewer has neither Share destinations nor Imaging uploads',async({page})=>{
	await page.route('**/api/me',async route=>{
		const me=await (await route.fetch()).json();
		for (const p of me.profiles) { p.can_import=false; p.role='viewer'; }
		await route.fulfill({json:me});
	});
	await page.goto('/share?lang=en');
	await expect(page.locator('main select')).toBeDisabled();
	await expect(page.getByText(/No available profile/)).toBeVisible();
	await page.goto('/imaging?lang=en');
	await expect(page.getByText(/You cannot import/)).toBeVisible();
	await expect(page.locator('.ph .right button:enabled')).toHaveCount(0);
});

test('14 and 44 creation shows the founder and no unusable role',async({page})=>{
	await page.goto('/family?lang=en');
	await page.getByRole('button',{name:'Add relative',exact:true}).click();
	const form=page.getByRole('form',{name:/Add relative/});
	await expect(form.getByRole('combobox',{name:'Relationship to Alex Rivera'})).toHaveValue('');
	await expect(form.locator('option[value=caregiver]')).toHaveCount(0);
});

test('22 and 36 the owner can review the household threshold and every lock',async({page})=>{
	await page.goto('/settings?lang=en');
	await expect(page.getByRole('spinbutton',{name:/Age of majority/})).toHaveAttribute('min','14');
	await expect(page.getByText('read:summary',{exact:true}).first()).toBeVisible();
	await expect(page.getByText('write:propose',{exact:true}).first()).toBeVisible();
});

test('18 a former manager can revoke a personal calendar feed',async({page})=>{
	let revoked=false;
	await page.route('**/api/household',async route=>{
		const data=await (await route.fetch()).json();
		const profile=data.profiles.find((p:{slug:string})=>p.slug==='lucia');
		Object.assign(profile,{can_manage:false,claimed:true,can_manage_feeds:true});
		await route.fulfill({json:data});
	});
	await page.route('**/api/profiles/lucia/calendar-feeds',route=>route.fulfill({json:{items:revoked?[]:[
		{id:'example',prefix:'ExampleFeed',detail:'generic',created_at:'2026-01-01T00:00Z',last_used_at:null}
	]}}));
	await page.route('**/api/profiles/lucia/calendar-feeds/example',route=>{
		revoked=route.request().method()==='DELETE';
		return route.fulfill({json:{id:'example',revoked}});
	});
	await page.goto('/settings?lang=en');
	await page.getByRole('button',{name:'Revoke ExampleFeed'}).click();
	await page.locator('[aria-labelledby=ics-lucia]').getByRole('button',{name:'Revoke',exact:true}).click();
	await expect.poll(()=>revoked).toBe(true);
	await expect(page.getByText('ExampleFeed…')).toHaveCount(0);
});

test('24 a multi-person token needs an explicit default and supports English from a French account',async({page})=>{
	let body:unknown;
	await page.route('**/api/me',async route=>{
		const me=await (await route.fetch()).json();
		me.user.locale='fr';
		await route.fulfill({json:me});
	});
	await page.route('**/api/tokens',route=>{
		if(route.request().method()!=='POST')return route.fulfill({json:{items:[]}});
		body=route.request().postDataJSON();
		return route.fulfill({json:{token:{id:'example',label:'Example'},plaintext:'synthetic'}});
	});
	await page.goto('/mcp-access?lang=fr');
	await page.locator('button[aria-expanded]').filter({hasText:/jeton/i}).first().click();
	const form=page.locator('form[aria-labelledby=tf-h]');
	await form.locator('input[value=lucia]').check();
	const target=form.locator('select[required]');
	await expect(target).toHaveValue('');
	await target.selectOption('lucia');
	await form.locator('label').filter({hasText:'MCP'}).locator('select').selectOption('en');
	await form.locator('button[type=submit]').click();
	await expect.poll(()=>body).toMatchObject({profiles:['alex','lucia'],default_profile:'lucia',lang:'en'});
});

test('29 a reader can hide sensitive rows and the raw lookup while offline',async({page})=>{
	let writes=0;
	await page.route('**/api/profiles/alex/genome?*',async route=>{
		const g=await (await route.fetch()).json();
		g.consent.can_change=false;
		g.findings=[{...g.findings[0],id:'example',gene:'EXAMPLE1',rsid:'rs42',variants:[],category:'carrier',call_state:'alt',sensitive:true}];
		await route.fulfill({json:g});
	});
	await page.route('**/api/profiles/alex/genome/consent',r=>{writes++;return r.abort();});
	await page.route('**/api/profiles/alex/genome/variant?*',r=>r.fulfill({json:{calls:[{gt:'0/1',source:'Example array'}],limitations:[]}}));
	await page.goto('/genome?lang=en&q=rs42');
	await page.locator('form').filter({has:page.locator('#rsid')}).getByRole('button',{name:'Search'}).click();
	await expect(page.locator('dl.lk')).toContainText('GT 0/1');
	await page.context().setOffline(true);
	await page.getByRole('button',{name:'Hide',exact:true}).first().click();
	await expect(page.getByText(/Profile settings are unchanged/)).toBeVisible();
	await expect(page.locator('dl.lk, #rsid, .gtab')).toHaveCount(0);
	expect(writes).toBe(0);
});
