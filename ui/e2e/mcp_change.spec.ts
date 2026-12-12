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
	// Only the initial queue should omit the linked proposal. Let the real reload prove it is gone.
	await page.unroute('**/api/review?*');
	const accepted = page.waitForResponse(`**/api/review/${proposal_id}/accept`);
	await row.getByRole('button', { name: 'Accept', exact: true }).click();
	expect((await accepted).ok()).toBe(true);
	await expect(row).toHaveCount(0);
	expect(await records()).toContain(marker);
});

test('procedure corrections and retractions identify their existing target', async ({ page }) => {
	const profile = 'alex';
	const description = 'Synthetic procedure with date-only correction';
	const date = '2026-06-19';
	const created = await page.request.post('/api/profiles/alex/records/procedure', {
		data: { text: description, performed: date }
	});
	expect(created.status()).toBe(201);
	const { id } = await created.json();
	const made = await page.request.post('/api/tokens', {
		data: { label: 'Synthetic target test', scopes: ['read:records', 'write:propose'], profiles: [profile] }
	});
	expect(made.ok()).toBeTruthy();
	const { plaintext } = await made.json();
	const call = async (name: string, args: Record<string, unknown>) => {
		const response = await page.request.post('/mcp', {
			headers: {
				authorization: 'Bearer ' + plaintext,
				accept: 'application/json, text/event-stream',
				'mcp-protocol-version': '2025-11-25'
			},
			data: { jsonrpc: '2.0', id: 1, method: 'tools/call', params: { name, arguments: args } }
		});
		expect(response.ok()).toBeTruthy();
		const { result } = await response.json();
		expect(result.isError).toBe(false);
		return result.structuredContent.data;
	};
	const view = await call('list_records', { profile, kind: 'procedure', id });
	const [record] = view.records;
	const target = { id: record.id, version: record.version };
	const base = { profile, record_kind: 'procedure', target, reason: 'Synthetic review reason' };
	const correction = await call('propose_change', {
		...base, request_id: crypto.randomUUID(), op: 'correct', fields: { performed: '2026-06-20' }
	});
	const retraction = await call('propose_change', { ...base, request_id: crypto.randomUUID(), op: 'retract' });
	await page.goto('/import-review?lang=en&item=' + correction.proposal_id);
	for (const proposal of [correction, retraction]) {
		const row = page.locator(`[data-row="${proposal.proposal_id}"]`);
		await expect(row).toContainText(`Target procedure · ${description} · ${date}`);
	}
});

test('a review link opens an agent proposal that is not on the first queue page', async ({ page }) => {
	const marker = 'Synthetic agent note B572';
	const made = await page.request.post('/api/tokens', {
		data: { label: 'Synthetic proposal link test', scopes: ['read:records', 'write:propose'], profiles: ['alex'] }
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
			params: { name: 'propose', arguments: { profile: 'alex', kind: 'note', payload: { text: marker } } }
		}
	});
	expect(queued.ok()).toBeTruthy();
	const { result } = await queued.json();
	expect(result.isError).toBe(false);
	const link = new URL(result.structuredContent.data.review_url);
	const item = link.searchParams.get('item') ?? '';
	expect(item).not.toBe('');
	// Simulate a queue page that comes back without the linked proposal.
	let omittedFromQueue = false;
	await page.route('**/api/review?*', async (route) => {
		const response = await route.fetch();
		const queue = await response.json();
		const firstPage = queue.items.filter((row: { id: string }) => row.id !== item);
		omittedFromQueue ||= firstPage.length < queue.items.length;
		queue.items = firstPage;
		await route.fulfill({ response, json: queue });
	});
	await page.goto(link.pathname + link.search + '&lang=en');
	const row = page.locator(`[data-row="${item}"]`);
	await expect(row).toContainText(marker);
	await expect(row).toBeInViewport();
	await expect(row).toBeFocused();
	expect(omittedFromQueue).toBe(true);
});
