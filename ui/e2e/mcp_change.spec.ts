import { expect, test } from '@playwright/test';

test('an MCP procedure proposal is visible and applies only after acceptance', async ({ page }, testInfo) => {
	const marker = 'Synthetic review procedure A491';
	const profile = 'mcp-review-test';
	const relative = await page.request.post('/api/household/profiles', {
		data: { slug: profile, display_name: 'Noa Test', role: 'guardian', relationship: 'other' }
	});
	expect(relative.status()).toBe(201);
	const made = await page.request.post('/api/tokens', {
		data: { label: 'Synthetic review test', scopes: ['read:records', 'write:propose'], profiles: [profile] }
	});
	expect(made.ok()).toBeTruthy();
	const { plaintext } = await made.json();
	const queued = await page.request.post('/mcp', {
		headers: {
			authorization: 'Bearer ' + plaintext,
			accept: 'application/json, text/event-stream',
			'mcp-protocol-version': '2025-11-25'
		},
		data: {
			jsonrpc: '2.0',
			id: 1,
			method: 'tools/call',
			params: {
				name: 'propose_change',
				arguments: {
					profile,
					request_id: crypto.randomUUID(),
					record_kind: 'procedure',
					op: 'add',
					fields: { text: marker, performed: '2026-08-18' }
				}
			}
		}
	});
	expect(queued.ok()).toBeTruthy();
	const { result } = await queued.json();
	expect(result.isError).toBe(false);
	const { proposal_id } = result.structuredContent.data;

	const records = async () => {
		const response = await page.request.get('/api/profiles/' + profile + '/records/procedure');
		expect(response.ok()).toBeTruthy();
		return await response.text();
	};
	expect(await records()).not.toContain(marker);
	// Simulate a queue page that comes back without the linked proposal.
	let omittedFromQueue = false;
	await page.route('**/api/review?*', async (route) => {
		const response = await route.fetch();
		const queue = await response.json();
		const firstPage = queue.items.filter((item: { id: string }) => item.id !== proposal_id);
		omittedFromQueue ||= firstPage.length < queue.items.length;
		queue.items = firstPage;
		await route.fulfill({ response, json: queue });
	});
	await page.goto('/import-review?lang=en&item=' + proposal_id);
	const row = page.getByRole('row').filter({ hasText: marker });
	await expect(row).toContainText('Agent record change');
	await expect(row).toContainText('New Procedure');
	await expect(row).toContainText('2026-08-18');
	await expect(row).toBeInViewport();
	await expect(row).toBeFocused();
	expect(omittedFromQueue).toBe(true);
	await page.screenshot({ path: testInfo.outputPath('reviewed-change.png') });
	await row.getByRole('button', { name: 'Accept', exact: true }).click();
	await expect(row).toHaveCount(0);
	expect(await records()).toContain(marker);
});
