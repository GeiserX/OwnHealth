// MCP & access keys every answer by what it was asked for: after a new profile is picked the old
// rows go at once and a late answer for the old pick never comes back; the budget card shows a live
// token, never an expired one, and lets the person pick which. Synthetic tokens only.
import { expect, test } from '@playwright/test';

test('a new audit selection clears the old rows until its own answer arrives', async ({ page }) => {
	const me = await (await page.request.get('/api/me')).json();
	const slugs: string[] = me.profiles.map((p: { slug: string }) => p.slug);
	expect(slugs.length).toBeGreaterThan(1);
	const [first, second] = slugs;
	// the answer for the second profile is slow; the first profile's is a fixed synthetic row
	let release: () => void = () => {};
	const held = new Promise<void>((r) => (release = r));
	await page.route('**/api/audit?*', async (route) => {
		const url = new URL(route.request().url());
		if (url.searchParams.get('profile') === second) {
			await held;
			await route.fulfill({ json: { items: [] } });
			return;
		}
		const items = url.searchParams.get('profile') === first ? [{
			id: 123, ts: '2026-01-01T12:00:00Z', actor: 'Synthetic audit row', via: 'mcp',
			action: 'tools/call', tool: 'list_records', profile: first, rows_out: 1, bytes_out: 32, result_kind: 'ok'
		}] : [];
		await route.fulfill({ json: { items } });
	});
	await page.goto('/mcp-access?lang=en');
	await page.getByLabel('Show', { exact: true }).selectOption('all');
	await page.getByRole('combobox', { name: 'Profile', exact: true }).selectOption(first);
	const audit = page.locator('table.t.nw.stack').first();
	await expect(audit.locator('tbody tr td.num.muted').first()).toBeVisible();

	await page.getByRole('combobox', { name: 'Profile', exact: true }).selectOption(second);
	// at once: no row of the first profile is left under the second one's name
	await expect(audit.locator('tbody tr td.num.muted')).toHaveCount(0);
	await expect(audit).toContainText('Loading');
	release();
	await expect(audit).not.toContainText('Loading');
	await expect(audit.locator('tbody tr td.num.muted')).toHaveCount(0);
});

test('the budget card shows the live token used last, and another one on request', async ({ page }) => {
	const make = async (label: string) => {
		const made = await page.request.post('/api/tokens', { data: { label, scopes: ['read:summary'], profiles: ['alex'] } });
		expect(made.ok()).toBeTruthy();
		return (await made.json()) as { token: { id: string }; plaintext: string };
	};
	const used = await make('Synthetic budget used');
	await make('Synthetic budget idle');
	const call = await page.request.post('/mcp', {
		headers: { authorization: 'Bearer ' + used.plaintext, accept: 'application/json, text/event-stream', 'mcp-protocol-version': '2025-11-25' },
		data: { jsonrpc: '2.0', id: 1, method: 'tools/call', params: { name: 'list_profiles', arguments: {} } }
	});
	expect(call.ok()).toBeTruthy();
	// a newer token that has already expired is listed as expired and never picked
	await page.route('**/api/tokens', async (route) => {
		if (route.request().method() !== 'GET') return route.continue();
		const response = await route.fetch();
		const body = await response.json();
		const past = new Date(Date.now() - 3_600_000).toISOString();
		body.items.unshift({ ...body.items[0], id: '00000000-0000-4000-8000-0000000000e1', label: 'Synthetic expired', prefix: 'oh_pat_expd', expires_at: past, last_used_at: past, revoked_at: null });
		await route.fulfill({ response, json: body });
	});
	await page.goto('/mcp-access?lang=en');
	const pick = page.getByRole('combobox', { name: 'Token whose budget is shown' });
	await expect(pick.locator('option:checked')).toHaveText('Synthetic budget used');
	await expect(pick.locator('option', { hasText: 'Synthetic expired' })).toHaveCount(0);
	await expect(page.getByRole('row').filter({ hasText: 'Synthetic expired' })).toContainText('Expired');
	await pick.selectOption({ label: 'Synthetic budget idle' });
	await expect(pick.locator('option:checked')).toHaveText('Synthetic budget idle');
});
