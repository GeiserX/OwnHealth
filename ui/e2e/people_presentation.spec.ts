import { expect, test } from '@playwright/test';

test('31 same names remain distinct on a phone and in the Share picker', async ({page}) => {
	await page.setViewportSize({width:360,height:740});
	await page.route('**/api/me',async route=>{
		const me=await (await route.fetch()).json();
		me.profiles=me.profiles.slice(0,2).map((p:object)=>({...p,display_name:'Alex Example',initials:'AE'}));
		await route.fulfill({json:me});
	});
	await page.goto('/share?lang=en');
	await expect(page.locator('.phone-profile')).toBeVisible();
	await expect(page.getByRole('button',{name:'Alex Example · alex',exact:true})).toBeAttached();
	const options=page.locator('main select option');
	await expect(options).toHaveCount(2);
	expect(new Set(await options.allTextContents()).size).toBe(2);
	await page.locator('.phone-profile').focus();
	await page.keyboard.press('ArrowDown');
	await expect(page.locator('.phone-profile')).toHaveValue('sam');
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
