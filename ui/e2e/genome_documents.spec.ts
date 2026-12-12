import { expect, test, type Page } from '@playwright/test';

const id = 'e8249a0e-9c12-4f04-8ef2-6863dfa7c175';
const file = '/api/documents/' + id + '/file';
const src = 'synthetic-genome-page';
const filename = 'genome-facts.json';
const image = '<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2"><rect width="2" height="2"/></svg>';

async function consent(page: Page, enabled: boolean) {
	await page.route('**/api/me', async (route) => {
		const response = await route.fetch();
		const me = await response.json();
		const owner = me.profiles.find((p: { slug: string; is_self: boolean }) => p.slug === 'alex' && p.is_self);
		expect(owner).toBeTruthy();
		owner.genome_sensitive_ui = enabled;
		await route.fulfill({ response, json: me });
	});
}

async function stepUp(page: Page) {
	let fresh = false;
	await page.route('**/api/auth/step-up/begin', (route) => route.fulfill({ json: { method: 'password' } }));
	await page.route('**/api/auth/step-up/finish', async (route) => {
		expect(route.request().postDataJSON()).toEqual({ password: 'synthetic-pass-phrase-10' });
		fresh = true;
		await route.fulfill({ json: { ok: true, valid_seconds: 300 } });
	});
	return () => fresh;
}

async function confirm(page: Page) {
	const dialog = page.getByRole('dialog', { name: 'Confirm it is you' });
	await expect(dialog).toBeVisible();
	await dialog.getByLabel('Password').fill('synthetic-pass-phrase-10');
	await dialog.getByRole('button', { name: 'Confirm' }).click();
}

async function documentList(page: Page) {
	await page.route('**/api/profiles/alex/documents', (route) => route.fulfill({ json: { items: [{
		id, filename: { text: filename }, doc_type: 'genomics', status: 'active', flags: {},
		collected_at: '2026-04-21T00:00:00Z', pages: null, open_review: 0
	}] } }));
}

test('an owner confirms a stale sign-in before opening a genome document', async ({ page }) => {
	await consent(page, true);
	await documentList(page);
	const fresh = await stepUp(page);
	const attempts: boolean[] = [];
	await page.route('**' + file, async (route) => {
		attempts.push(fresh());
		if (!fresh()) {
			await route.fulfill({ status: 403, json: { detail: { code: 'step_up_required' } } });
		} else {
			await route.fulfill({ json: { sample: 'synthetic' } });
		}
	});
	await page.goto('/documents?lang=en');
	await page.getByText(filename, { exact: true }).click();
	await confirm(page);
	const viewer = page.getByRole('dialog', { name: filename });
	await expect(viewer).toBeVisible();
	await expect(viewer.frameLocator('iframe').getByText('synthetic')).toBeVisible();
	expect(attempts).toEqual([false, true]);
});

test('a genome file shows why it is unavailable when consent is off', async ({ page }) => {
	await consent(page, false);
	await documentList(page);
	await page.goto('/documents?lang=en');
	await expect(page.getByText(filename, { exact: true })).toBeVisible();
	await expect(page.getByText('Turn on sensitive genome data for this profile to open this file.')).toBeVisible();
	await expect(page.getByRole('link', { name: filename })).toHaveCount(0);
	// Only the separate withdrawal action names this file. The filename itself cannot open it.
	const actions = page.getByRole('button', { name: filename });
	await expect(actions).toHaveCount(1);
	await expect(actions).toHaveAccessibleName('Retract · ' + filename);
	await expect(page.getByRole('button', { name: filename, exact: true })).toHaveCount(0);
});

async function openGenomeSource(page: Page, fresh: () => boolean, refusal?: string) {
	const attempts: boolean[] = [];
	await page.route('**/api/profiles/alex/timeline?*', async (route) => {
		const response = await route.fetch();
		const timeline = await response.json();
		timeline.events = [{
			date: '2026-04-21', type: 'genome', title: 'Synthetic genome event', flags: [],
			src, src_label: 'Synthetic genome source'
		}];
		await route.fulfill({ response, json: timeline });
	});
	await page.route('**/api/sources/' + src, (route) => route.fulfill({ json: {
		src_id: src, label: 'Synthetic genome source', status: 'active',
		document: { id, doc_type: 'vcf', mime: 'application/pdf', pages: 1 },
		location: { page: 1 }, ...(fresh() ? {} : { content_withheld: 'step_up_required' })
	} }));
	await page.route('**/api/documents/' + id, (route) => route.fulfill({ json: { pages_info: [] } }));
	await page.route('**/api/documents/' + id + '/pages/1.png', async (route) => {
		attempts.push(fresh());
		const code = fresh() ? refusal : 'step_up_required';
		if (code) await route.fulfill({ status: 403, json: { detail: { code } } });
		else await route.fulfill({ body: image, contentType: 'image/svg+xml' });
	});

	await page.goto('/timeline?lang=en');
	await page.getByRole('button', { name: /open source.*synthetic genome source/i }).click();
	return { panel: page.getByRole('dialog', { name: 'Synthetic genome source' }), attempts };
}

test('a genome source preview confirms a stale sign-in before showing the page', async ({ page }) => {
	const { panel, attempts } = await openGenomeSource(page, await stepUp(page));
	await expect(panel.getByRole('img')).toHaveCount(0);
	await expect(panel.getByText('Confirm it is you to see this page.')).toBeVisible();
	await panel.getByRole('button', { name: 'Confirm it is you' }).click();
	await confirm(page);
	await expect(panel.getByRole('img', { name: 'Page 1' })).toBeVisible();
	expect(attempts).toEqual([false, true]);
});

test('an inconclusive passkey failure keeps confirmation available on the genome source preview', async ({ page }) => {
	await page.addInitScript(() => {
		Object.defineProperty(CredentialsContainer.prototype, 'get', {
			value: async () => { throw new DOMException('The request was cancelled', 'NotAllowedError'); }
		});
	});
	await page.route('**/api/auth/step-up/begin', (route) => route.fulfill({
		json: { method: 'passkey', options: { challenge: 'AA' } }
	}));
	const { panel, attempts } = await openGenomeSource(page, () => false);
	const button = panel.getByRole('button', { name: 'Confirm it is you' });
	await button.click();
	await expect(panel.getByRole('alert')).toHaveText('The passkey request was cancelled or timed out. Try again when you are ready.');
	await expect(panel.getByText('Confirmation was cancelled.')).toHaveCount(0);
	await expect(button).toBeEnabled();
	await expect(panel.getByRole('img')).toHaveCount(0);
	expect(attempts).toEqual([false]);
});

test('a page refusal after confirmation shows the reason', async ({ page }) => {
	const { panel, attempts } = await openGenomeSource(page, await stepUp(page), 'consent_required');
	await panel.getByRole('button', { name: 'Confirm it is you' }).click();
	await confirm(page);
	await expect(panel.getByText('Turn on sensitive genome data for this profile to open this file.')).toBeVisible();
	await expect(panel.getByText('Confirmation was cancelled.')).toHaveCount(0);
	await expect(panel.getByRole('button', { name: 'Confirm it is you' })).toHaveCount(0);
	expect(attempts).toEqual([false, true]);
});

test('a failed page request after confirmation shows the error without prompting again', async ({ page }) => {
	const fresh = await stepUp(page);
	const { panel, attempts } = await openGenomeSource(page, fresh);
	await page.unroute('**/api/documents/' + id + '/pages/1.png');
	await page.route('**/api/documents/' + id + '/pages/1.png', (route) => {
		attempts.push(fresh());
		return route.fulfill(fresh()
			? { status: 500, json: { detail: { code: 'synthetic_failure', message: 'Synthetic page error' } } }
			: { status: 403, json: { detail: { code: 'step_up_required' } } });
	});
	await panel.getByRole('button', { name: 'Confirm it is you' }).click();
	await confirm(page);
	await expect(panel.getByRole('alert')).toHaveText('Synthetic page error');
	await expect(panel.getByRole('button', { name: 'Confirm it is you' })).toHaveCount(0);
	expect(attempts).toEqual([false, true]);
});

test('import review previews a JPEG missing from the document summaries', async ({ page }) => {
	const item = 'f8249a0e-9c12-4f04-8ef2-6863dfa7c175';
	const photo = 'synthetic-scan.jpg';
	await page.route('**/api/review?*', (route) => route.fulfill({ json: { items: [{
		id: item, kind: 'pending_document', status: 'open', document_id: id, created_at: '2026-04-21T00:00:00Z', reasons: [], payload: { why: 'no_text', pages: [1] }
	}] } }));
	await page.route('**/api/profiles/alex/documents**', (route) => route.fulfill({ json: { items: [] } }));
	await page.route('**/api/documents/' + id, (route) => route.fulfill({ json: {
		id, filename: { text: photo }, doc_type: 'lab_report', mime: 'image/jpeg', pages_info: []
	} }));
	await page.route('**' + file, (route) => route.fulfill({
		path: new URL('../../fixtures/shc/vaccine-photo.jpg', import.meta.url).pathname,
		contentType: 'image/jpeg'
	}));
	await page.goto('/import-review?lang=en');
	await page.getByRole('button', { name: 'Open', exact: true }).click();
	const viewer = page.getByRole('dialog', { name: photo });
	const preview = viewer.getByRole('img', { name: photo });
	await expect(preview).toBeVisible();
	await expect.poll(() => preview.evaluate((img: HTMLImageElement) => img.naturalWidth)).toBeGreaterThan(0);
});

test('the source preview reports a failed confirmation and can retry', async ({ page }) => {
	await page.route('**/api/auth/step-up/begin', (route) => route.fulfill({
		status: 500, json: { detail: { code: 'synthetic_failure', message: 'Synthetic confirmation error' } }
	}));
	const { panel, attempts } = await openGenomeSource(page, () => false);
	const button = panel.getByRole('button', { name: 'Confirm it is you' });
	await button.click();
	await expect(panel.getByRole('alert')).toContainText('Synthetic confirmation error');
	await expect(panel.getByText('Confirmation was cancelled.')).toHaveCount(0);
	await expect(button).toBeEnabled();
	expect(attempts).toEqual([false]);
});

test('a file refusal after confirmation is visible', async ({ page }) => {
	await consent(page, true);
	await documentList(page);
	const fresh = await stepUp(page);
	const attempts: boolean[] = [];
	await page.route('**' + file, (route) => {
		attempts.push(fresh());
		return route.fulfill({
			status: 403, json: { detail: { code: 'step_up_required', message: 'Confirm again to open this file' } }
		});
	});
	await page.goto('/documents?lang=en');
	await page.getByText(filename, { exact: true }).click();
	await confirm(page);
	await expect(page.getByRole('alert')).toHaveText('Confirm it is you first: log in again in this browser.');
	expect(attempts).toEqual([false, true]);
});

test('the import entry form waits for a document summary before displaying a scan', async ({ page }) => {
	const item = 'f8249a0e-9c12-4f04-8ef2-6863dfa7c175';
	await page.route('**/api/review?*', (route) => route.fulfill({ json: { items: [{
		id: item, kind: 'pending_document', status: 'open', document_id: id, created_at: '2026-04-21T00:00:00Z', reasons: [], payload: { why: 'no_text', pages: [1] }
	}] } }));
	await page.route('**/api/profiles/alex/documents**', (route) => route.fulfill({
		status: 500, json: { detail: { code: 'synthetic_failure' } }
	}));
	const requests: string[] = [];
	await page.route('**' + file, (route) => {
		requests.push(route.request().url());
		return route.fulfill({ body: image, contentType: 'image/svg+xml' });
	});
	await page.goto('/import-review?lang=en');
	await page.getByRole('button', { name: 'Enter values' }).click();
	await expect(page.locator('.entry')).toBeVisible();
	await expect(page.locator('.entry img.scan')).toHaveCount(0);
	expect(requests).toEqual([]);
});

test('dismissing the password dialog reports cancellation and allows another attempt', async ({ page }) => {
	const { panel, attempts } = await openGenomeSource(page, await stepUp(page));
	const button = panel.getByRole('button', { name: 'Confirm it is you' });
	await button.click();
	await page.getByRole('dialog', { name: 'Confirm it is you' }).getByRole('button', { name: 'Cancel' }).click();
	await expect(panel.getByText('Confirmation was cancelled.')).toBeVisible();
	await expect(panel.getByRole('alert')).toHaveCount(0);
	await expect(button).toBeEnabled();
	expect(attempts).toEqual([false]);
});
