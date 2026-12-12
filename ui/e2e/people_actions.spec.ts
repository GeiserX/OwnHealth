import { expect, test, type Page } from '@playwright/test';

async function stepUp(page: Page) {
	await page.route('**/api/auth/step-up/begin', r => r.fulfill({ json: { method: 'password' } }));
	await page.route('**/api/auth/step-up/finish', r => r.fulfill({ json: { ok: true } }));
}
async function confirm(page: Page) {
	await page.locator('#su-pw').fill('synthetic');
	await page.locator('dialog[open] button[type=submit]').click();
}
const challenge = { status: 403, json: { detail: { code: 'step_up_required' } } };

test('01, 12 a role change preserves restrictions and expiry through step-up', async ({ page }) => {
	await stepUp(page);
	const expires = '2099-10-01T10:00:00Z';
	await page.route('**/api/household', async r => {
		const hh = await (await r.fetch()).json();
		for (const g of hh.grants) if (g.role !== 'owner') Object.assign(g, { categories: ['read:summary'], expires_at: expires });
		await r.fulfill({ json: hh });
	});
	const sent: unknown[] = [];
	await page.route('**/api/grants', r => {
		sent.push(r.request().postDataJSON());
		return r.fulfill(sent.length === 1 ? challenge : { json: { ok: true } });
	});
	await page.goto('/settings?lang=en');
	await page.locator('table select').first().selectOption('caregiver');
	await confirm(page);
	await expect.poll(() => sent.length).toBe(2);
	expect(sent[0]).toMatchObject({ role: 'caregiver', expires_at: expires, categories: ['read:summary'] });
	expect(sent[1]).toEqual(sent[0]);
});

test('02 a slow household refresh cannot drop the first lock', async ({ page }) => {
	const sent: string[][] = [];
	let release!: () => void;
	const delayed = new Promise<void>(resolve => (release = resolve));
	await page.route('**/api/household', async r => {
		const hh = await (await r.fetch()).json();
		if (sent.length === 1) await delayed;
		hh.profiles.find((p: { slug: string }) => p.slug === 'alex').locks = sent.at(-1) ?? [];
		await r.fulfill({ json: hh });
	});
	await page.route('**/api/profiles/alex/locks', r => {
		sent.push(r.request().postDataJSON().locks);
		return r.fulfill({ json: { ok: true, locks: sent.at(-1) } });
	});
	await page.goto('/settings?lang=en');
	const labs = page.getByRole('switch', { name: /Lock Read lab results.*Alex/ });
	const records = page.getByRole('switch', { name: /Lock Read records.*Alex/ });
	await expect(labs).toBeEnabled();
	// Wait for the follow-up GET (not the initial household read) and the next paint.
	await Promise.all([page.waitForRequest('**/api/household'), labs.click()]);
	await page.evaluate(() => new Promise<void>(resolve => requestAnimationFrame(() => resolve())));
	await expect(records).toBeDisabled();
	release();
	await records.click();
	await expect.poll(() => sent.at(-1)).toEqual(['read:labs', 'read:records']);
});

test('06 cancelling a claim and inviting someone else sends no profile', async ({ page }) => {
	await page.route('**/api/household/invites', r => r.fulfill({ json: { code: 'demo', url: 'https://demo.invalid', expires_in_days: 7 } }));
	await page.goto('/family?lang=en');
	const invite = page.getByRole('button', { name: 'Invite member' });
	await invite.click();
	const form = page.locator('form:has(#fm-inv-h)');
	await form.getByRole('textbox').fill('Alex Demo');
	await form.locator('select').last().selectOption({ index: 1 });
	await form.getByRole('button', { name: 'Cancel' }).click();
	await invite.click();
	await expect(form.getByRole('textbox')).toHaveValue('');
	await form.getByRole('textbox').fill('Sam Demo');
	const [request] = await Promise.all([page.waitForRequest('**/api/household/invites'), form.getByRole('button', { name: 'Create invite' }).click()]);
	expect(request.postDataJSON().claim_profile).toBeNull();
});

test('07 only the displayed notices are marked read', async ({ page }) => {
	const notice = { id: 'first', kind: 'ice.access', profile: { id: 'demo', display_name: 'Alex Demo' }, created_at: '2026-01-01T00:00:00Z', read_at: null };
	let read = false;
	await page.route('**/api/notifications', r => r.fulfill({ json: {
		items: [{ ...notice, id: read ? 'later' : 'first' }], unread: 1, uses: [], unread_ids: [read ? 'later' : 'first']
	} }));
	await page.route('**/api/notifications/read', r => { read = true; return r.fulfill({ json: { read: 1 } }); });
	await page.goto('/family?lang=en');
	const [request] = await Promise.all([page.waitForRequest('**/api/notifications/read'), page.getByRole('button', { name: 'Mark all as read' }).click()]);
	expect(request.postDataJSON()).toEqual({ ids: ['first'] });
	await expect(page.getByTestId('nt-badge')).toHaveText('1');
});

test('15 a committed relative retries only the refresh', async ({ page }) => {
	let created = 0;
	let reads = 0;
	await page.route('**/api/household/profiles', r => {
		created++;
		return r.fulfill({ status: 201, json: { id: 'made', slug: 'made' } });
	});
	await page.route('**/api/me', async r => {
		if (created && ++reads === 1) return r.fulfill({ status: 503 });
		const me = await (await r.fetch()).json();
		if (created) me.profiles.push({ ...me.profiles[0], id: 'made', slug: 'made', display_name: 'Noa Demo', is_self: false });
		await r.fulfill({ json: me });
	});
	await page.goto('/family?lang=en');
	await page.getByRole('button', { name: 'Add relative' }).click();
	await page.locator('form:has(#fm-rel-h) input').first().fill('Noa Demo');
	await page.getByRole('button', { name: 'Add profile' }).click();
	await expect(page.locator('form:has(#fm-rel-h)')).toHaveCount(0);
	await page.getByRole('status').filter({ hasText: 'made' }).getByRole('button').click();
	await expect(page.locator('.profiles .on')).toContainText('Noa Demo');
	expect(created).toBe(1);
});

test('23 approving OAuth locks and retries the displayed decision', async ({ page }) => {
	await stepUp(page);
	await page.route('**/api/oauth/requests/demo', r => r.fulfill({ json: { id: 'demo', client_id: 'https://demo.invalid',
		redirect_uri: 'https://demo.invalid/start', scopes: ['read:summary'], profiles: [{ id: 'p', display_name: 'Noa Demo' }] } }));
	const sent: unknown[] = [];
	await page.route('**/api/oauth/requests/demo/approve', r => {
		sent.push(r.request().postDataJSON());
		return r.fulfill(sent.length === 1 ? challenge : { json: { redirect: '/family' } });
	});
	await page.goto('/oauth/consent?request=demo&lang=en');
	await page.getByRole('checkbox').first().check();
	await page.locator('form button[type=submit]').click();
	await expect(page.locator('#su-pw')).toBeVisible();
	await expect(page.locator('form select')).toBeDisabled();
	await confirm(page);
	await expect.poll(() => sent.length).toBe(2);
	expect(sent[1]).toEqual(sent[0]);
});

test('42 stale identity changes are reviewed before resubmission', async ({ page }) => {
	const sent: Record<string, unknown>[] = [];
	await page.route('**/api/profiles/alex/identity', r => {
		sent.push(r.request().postDataJSON());
		return r.fulfill({ status: 409, json: { detail: { code: 'stale_edit' } } });
	});
	await page.route('**/api/household', async r => {
		const hh = await (await r.fetch()).json();
		if (sent.length) hh.profiles.find((p: { slug: string }) => p.slug === 'alex').birth_date = '1977-04-05';
		await r.fulfill({ json: hh });
	});
	await page.goto('/settings?lang=en');
	await page.locator('#pid-edit-alex').click();
	const form = page.locator('form:has(input[type=date])').first();
	await form.getByRole('textbox', { name: 'Name', exact: true }).fill('Alex Demo');
	await form.locator('[type=submit]').click();
	await expect(form.locator('input[type=date]')).toHaveValue('1977-04-05');
	await expect(form.getByRole('textbox', { name: 'Name', exact: true })).toHaveValue('Alex Demo');
	expect(sent[0].expected).toMatchObject({ display_name: 'Alex Rivera' });
	expect(sent).toHaveLength(1);
});
