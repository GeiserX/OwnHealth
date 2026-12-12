import { Buffer } from 'node:buffer';
import { expect, test, type Page } from '@playwright/test';

const profile = { id: 'remote', slug: 'remote', display_name: 'Remote Demo' };
const emergency = {
	id: 'pending', status: 'active', contact: { user_id: 'contact', display_name: 'Pat Demo' },
	reason: 'Synthetic request', categories: ['read:summary'], requested_at: '2025-01-01T00:00:00Z',
	activates_at: '2025-01-02T00:00:00Z', expires_at: '2099-01-02T00:00:00Z'
};

function switchTo(page: Page, who: string) {
	return page.locator('.profiles .prof').filter({ hasText: who }).first().click();
}
async function follow(page: Page, href: string) {
	await page.evaluate((url) => {
		const a = document.createElement('a');
		a.href = url;
		document.body.appendChild(a);
		a.click();
		a.remove();
	}, href);
}
function deferred() {
	let release!: () => void;
	const wait = new Promise<void>((resolve) => (release = resolve));
	return { wait, release };
}

for (const allowed of [false, true]) for (const late of [false, true]) test(`03 raw lookup stays with one profile (late=${late}, allowed=${allowed})`, async ({ page }) => {
	await page.route('**/api/me', async route => {
		const me = await (await route.fetch()).json();
		me.profiles.find((p: { slug: string }) => p.slug === 'sam').scopes = allowed ? ['read:genome_raw'] : [];
		await route.fulfill({ json: me });
	});
	const hold = deferred();
	await page.route('**/genome/variant?*', async route => {
		if (late) await hold.wait;
		await route.fulfill({ json: { variant: { gene: 'DEMO', rsid: 'rs123' }, calls: [{ genotype: 'DEMO-CALL-123' }] } });
	});
	await page.goto('/genome?lang=en');
	await page.getByRole('button', { name: 'Lookup variant' }).click();
	await page.locator('#rsid').fill('rs123');
	await Promise.all([page.waitForRequest('**/genome/variant?*'), page.locator('form:has(#rsid) button[type=submit]').click()]);
	if (!late) await expect(page.locator('dl.lk').getByText('DEMO-CALL-123', { exact: true }).first()).toBeVisible();
	await switchTo(page, 'Sam');
	hold.release();
	await expect(page.locator('#rsid')).toHaveCount(0);
	await switchTo(page, 'Alex');
	await expect(page.locator('#rsid')).toHaveCount(0);
	await expect(page.locator('dl.lk').getByText('DEMO-CALL-123', { exact: true })).toHaveCount(0);
});

test('08 revoked emergency access stays on Family', async ({ page }) => {
	await page.route('**/api/break-glass', r => r.fulfill({ json: { items: [{ profile, delay_hours: 24, categories: emergency.categories, request: emergency }] } }));
	await page.goto('/family?lang=en');
	await page.getByRole('button', { name: /Open Remote Demo/ }).click();
	await expect(page.getByRole('alert').first()).toBeVisible();
	await expect(page).toHaveURL(/family/);
});

test('13 Share keeps later files and reviews the original batch', async ({ page }) => {
	const hold = deferred();
	await page.route('**/api/ingest/share', async r => {
		await hold.wait;
		await r.fulfill({ json: { items: [{ filename: 'first.pdf' }] } });
	});
	await page.goto('/share?lang=en');
	const input = page.locator('main input[type=file]');
	const file = (name: string) => ({ name, mimeType: 'application/pdf', buffer: Buffer.from('%PDF-synthetic', 'utf8') });
	await input.setInputFiles(file('first.pdf'));
	const [request] = await Promise.all([page.waitForRequest('**/api/ingest/share'), page.getByRole('button', { name: /Send to Alex/ }).click()]);
	expect(request.postData()).toContain('alex');
	await input.setInputFiles(file('second.pdf'));
	await switchTo(page, 'Sam');
	hold.release();
	await expect(page.locator('main section').last()).toContainText('first.pdf');
	await expect(page.getByText('second.pdf')).toBeVisible();
	await expect(page.locator('main select')).toHaveValue('sam');
	await page.locator('main section').last().getByRole('button', { name: /Alex/ }).click();
	await expect(page).toHaveURL(/import-review/);
	await expect(page.locator('.profiles .on')).toContainText('Alex');
});

for (const initial of [false, true]) test('16 document controls follow privacy edits from ' + initial, async ({ page }) => {
	let enabled = initial;
	for (const path of ['me', 'household']) {
		await page.route('**/api/' + path, async r => {
			const json = await (await r.fetch()).json();
			json.profiles.find((p: { slug: string }) => p.slug === 'alex').genome_sensitive_ui = enabled;
			await r.fulfill({ json });
		});
	}
	await page.route('**/api/profiles/alex/sensitive', r => {
		enabled = r.request().postDataJSON().ui;
		return r.fulfill({ json: { ok: true, ui: enabled } });
	});
	await page.route('**/api/profiles/alex/documents', r => r.fulfill({ json: { items: [{
		id: 'document', filename: { text: 'demo.json' }, doc_type: 'genomics', status: 'active',
		flags: {}, collected_at: '2026-01-01T00:00:00Z', pages: null, open_review: 0
	}] } }));
	await page.goto('/settings?lang=en');
	const action = page.getByRole('switch', { name: /Show in the app.*Alex/ });
	await action.click();
	await expect(action).toHaveAttribute('aria-checked', String(!initial));
	await follow(page, '/documents');
	await expect(page.getByText('demo.json', { exact: true })).toBeVisible();
	await expect(page.getByRole('button', { name: 'demo.json' })).toHaveCount(initial ? 0 : 1);
});

test('21 focus catches a late calendar fetch and request navigation clears confirmation', async ({ page }) => {
	let active = false;
	await page.route('**/api/break-glass/requests/*', r => r.fulfill({ json: { profile, request: { ...emergency,
		id: r.request().url().split('/').pop(), status: active ? 'active' : 'requested', waiting_for_calendar: !active } } }));
	await page.goto('/family/break-glass/pending?lang=en');
	const step = page.getByTestId('bgc-step');
	await expect(step).toContainText(/Cancel/);
	active = true;
	await page.evaluate(() => window.dispatchEvent(new Event('focus')));
	await expect(step).toContainText(/End access/);
	await step.getByRole('button').click();
	await expect(step.getByRole('button')).toHaveCount(2);
	await follow(page, '/family/break-glass/other');
	await expect(page).toHaveURL(/other/);
	await expect(step.getByRole('button')).toHaveCount(1);
});

test('23 OAuth identity and defaults belong to the request', async ({ page }) => {
	await page.route('**/api/oauth/requests/*', r => {
		const id = r.request().url().split('/').pop();
		return r.fulfill({ json: { id, client_name: id, client_id: 'https://demo.invalid', redirect_uri: 'https://demo.invalid/start',
			scopes: ['read:summary'], profiles: [profile], default_days: id === 'first' ? 10 : 20 } });
	});
	await page.goto('/oauth/consent?request=first&lang=en');
	const identity = page.locator('form select');
	await identity.selectOption('full');
	await follow(page, '/oauth/consent?request=second');
	await expect(page.locator('form input[type=number]')).toHaveValue('20');
	await expect(identity).toHaveValue('pseudonymous');
});

test('33 pending and refused imaging imports stay with their sender', async ({ page }) => {
	const hold = deferred();
	await page.route('**/api/imaging/import', async r => {
		await hold.wait;
		await r.fulfill({ status: 409, json: { detail: 'Old refusal' } });
	});
	await page.goto('/imaging?lang=en');
	await Promise.all([page.waitForRequest('**/api/imaging/import'), page.locator('input[accept*="zip"]').setInputFiles({
		name: 'demo.zip', mimeType: 'application/zip', buffer: Buffer.from('synthetic', 'utf8')
	})]);
	await switchTo(page, 'Sam');
	hold.release();
	await expect(page.locator('.banner.up')).toHaveCount(0);
	await switchTo(page, 'Alex');
	await expect(page.locator('.banner.up')).toHaveCount(0);
});

test('39 enrolling replaces a signed-in shell before Continue', async ({ page }) => {
	let enrolled = false;
	let refreshed = false;
	await page.route('**/api/me', async r => {
		const me = await (await r.fetch()).json();
		if (enrolled) {
			refreshed = true;
			me.user = { ...me.user, id: 'new', display_name: 'New Demo' };
			me.profiles = [{ ...me.profiles[0], ...profile, is_self: true }];
			me.review_open = 0;
		}
		await r.fulfill({ json: me });
	});
	await page.route('**/api/auth/invite/demo', r => r.fulfill({ json: { display_name: 'New Demo', household: 'Demo', password_allowed: true } }));
	await page.route('**/api/auth/enroll/password', r => {
		enrolled = true;
		return r.fulfill({ json: { recovery_codes: ['synthetic'] } });
	});
	await page.goto('/share?lang=en');
	await expect(page.locator('.profiles .on')).toContainText('Alex');
	await follow(page, '/enroll?code=demo&lang=en');
	await page.locator('input[type=password]').fill('synthetic-password-01');
	await page.locator('button[type=submit]').click();
	// A document reload on Continue could otherwise mask the old session.
	await expect.poll(() => refreshed).toBe(true);
	await page.locator('a[href="/"]').click();
	await expect(page.locator('.profiles .on')).toContainText('Remote Demo');
	await expect(page.locator('.profiles')).not.toContainText('Alex');
});

test('41 shared browser never restores a different account’s selection', async ({ page }) => {
	await page.goto('/share?lang=en');
	await switchTo(page, 'Sam');
	await page.route('**/api/me', async r => {
		const me = await (await r.fetch()).json();
		me.user.id = 'new-account';
		await r.fulfill({ json: me });
	});
	await page.reload();
	await expect(page.locator('.profiles .on')).toContainText('Alex');
	await expect(page.locator('main select')).toHaveValue('alex');
});

test('43 an unavailable notification never opens another profile’s controls', async ({ page }) => {
	await page.goto('/links?profile=former&lang=en');
	await expect(page.getByRole('alert')).toContainText('unavailable');
	await expect(page.locator('#shl-new')).toHaveCount(0);
});

test('43 switching valid profiles resets the entire link draft', async ({ page }) => {
	await page.goto('/links?lang=en');
	const days = page.getByLabel('Expires after');
	const language = page.getByLabel('Language of the summary');
	await days.selectOption('90');
	await language.selectOption('es');
	await switchTo(page, 'Luc');
	await expect(days).toHaveValue('7');
	await expect(language).toHaveValue('en');
});

test('33 a late viewer refusal cannot disable the next study', async ({ page }) => {
	const hold = deferred();
	await page.route('**/api/profiles/alex/timeline?*', r => r.fulfill({ json: {
		withheld: { by_scope: [] }, events: ['1', '2'].map(id => ({
			study_id: id, study_instance_uid: id, title: 'Study ' + id, date: '2026-01-01', viewer_open: true
		}))
	} }));
	await page.route('**/imaging/studies/1/open', async r => {
		await hold.wait;
		await r.fulfill({ status: 409, json: { detail: 'Synthetic viewer refusal' } });
	});
	await page.goto('/imaging?lang=en');
	const open = page.locator('.img button.pri');
	await Promise.all([page.waitForRequest('**/imaging/studies/1/open'), open.click()]);
	await page.locator('.study').last().click();
	const finished = page.waitForResponse('**/imaging/studies/1/open');
	hold.release();
	await finished;
	await expect(open).toBeEnabled();
	await expect(page.locator('.img [role=alert]')).toHaveCount(0);
});

test('23 a delayed OAuth response cannot reset the newer form', async ({ page }) => {
	const hold = deferred();
	await page.route('**/api/oauth/requests/*', async r => {
		const id = r.request().url().split('/').pop();
		if (id === 'old') await hold.wait;
		await r.fulfill({ json: { id, client_name: id, client_id: 'https://demo.invalid', redirect_uri: 'https://demo.invalid/start',
			scopes: ['read:summary'], profiles: [profile], default_days: id === 'old' ? 10 : 20 } });
	});
	await Promise.all([page.waitForRequest('**/api/oauth/requests/old'), page.goto('/oauth/consent?request=old&lang=en')]);
	await follow(page, '/oauth/consent?request=new');
	const days = page.locator('form input[type=number]');
	await expect(days).toHaveValue('20');
	await days.fill('35');
	const finished = page.waitForResponse('**/api/oauth/requests/old');
	hold.release();
	await finished;
	await page.getByRole('checkbox').first().check();
	await expect(days).toHaveValue('35');
});
