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
