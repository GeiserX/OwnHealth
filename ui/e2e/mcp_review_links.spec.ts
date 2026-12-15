// The links an agent hands a person open what they name: a proposal's review_url finds its item on its
// own profile even past the first queue page, a settled item says so, and a citation's crop_url
// selects the cited box on its page (or says the page is all it has). The citations are seeded with
// psql into the database serve.sh made. Synthetic data only.
import { expect, test } from '@playwright/test';
import { execFileSync } from 'node:child_process';

const db = process.env.OWNHEALTH_E2E_DB ?? '';

function sql(q: string): string {
	return execFileSync('docker', ['exec', 'ownhealth-testpg', 'psql', '-v', 'ON_ERROR_STOP=1', '-U', 'postgres', '-d', db, '-qAtc', q], { encoding: 'utf8' }).trim();
}

test('a note proposal link opens its item on its own profile, then says when it is settled', async ({ page }) => {
	const marker = 'Synthetic agent note L208';
	const profile = 'mcp-link-test';
	const relative = await page.request.post('/api/household/profiles', {
		data: { slug: profile, display_name: 'Ari Test', role: 'guardian', relationship: 'other' }
	});
	expect(relative.status()).toBe(201);
	const made = await page.request.post('/api/tokens', {
		data: { label: 'Synthetic link test', scopes: ['read:records', 'write:propose'], profiles: [profile] }
	});
	expect(made.ok()).toBeTruthy();
	const { plaintext } = await made.json();
	const queued = await page.request.post('/mcp', {
		headers: { authorization: 'Bearer ' + plaintext, accept: 'application/json, text/event-stream', 'mcp-protocol-version': '2025-11-25' },
		data: { jsonrpc: '2.0', id: 1, method: 'tools/call', params: { name: 'propose', arguments: { profile, kind: 'note', payload: { text: marker } } } }
	});
	expect(queued.ok()).toBeTruthy();
	const { result } = await queued.json();
	expect(result.isError).toBe(false);
	const link = new URL(result.structuredContent.data.review_url);
	const itemId = link.searchParams.get('item') ?? '';
	expect(itemId).not.toBe('');

	// the queue's first page comes back without the item, as it would behind 100 older ones
	await page.route('**/api/review?*', async (route) => {
		const response = await route.fetch();
		const queue = await response.json();
		queue.items = queue.items.filter((item: { id: string }) => item.id !== itemId);
		await route.fulfill({ response, json: queue });
	});
	await page.goto(link.pathname + link.search + '&lang=en');
	const row = page.locator(`[data-row="${itemId}"]`);
	await expect(row).toContainText(marker);
	await expect(row).toBeInViewport();
	await expect(row).toBeFocused();
	await expect(page.getByTestId('link-gone')).toHaveCount(0);

	const dismissed = await page.request.post(`/api/review/${itemId}/dismiss`);
	expect(dismissed.ok()).toBeTruthy();
	await page.reload();
	await expect(page.getByTestId('link-gone')).toContainText('no longer open');
	await expect(row).toHaveCount(0);
});

test('a citation link selects the cited box on its page, or says the page is all it has', async ({ page }) => {
	const [doc, pageNo] = sql(
		`select d.id || ' ' || p.page_no from document d join document_page p on p.document_id = d.id
		 join profile pr on pr.id = d.profile_id
		 where pr.slug = 'alex' and d.status = 'active' order by p.page_no desc, d.created_at, d.id limit 1`
	).split(' ');
	expect(doc).toBeTruthy();
	sql(
		`insert into src (id, profile_id, kind, document_id, page_no, bbox, label, actor_kind)
		 select v.id, d.profile_id, 'document_region', d.id, ${pageNo}, v.bbox::real[], 'Synthetic citation', 'system'
		 from document d, (values ('src_e2e_cited_box', '{60,120,320,138}'), ('src_e2e_cited_page', null)) v(id, bbox)
		 where d.id = '${doc}' on conflict (id) do nothing`
	);
	await page.goto(`/import-review?lang=en&doc=${doc}&page=${pageNo}&src=src_e2e_cited_box`);
	await page.locator('.pv').waitFor();
	await expect(page.locator('.pv .box.on')).toHaveCount(1);
	await expect(page.locator('.pv .box.on')).toHaveAttribute('title', 'Synthetic citation');

	await page.goto(`/import-review?lang=en&doc=${doc}&page=${pageNo}&src=src_e2e_cited_page`);
	await page.locator('.pv').waitFor();
	await expect(page.getByText('The cited value is on this page')).toBeVisible();
	await expect(page.locator('.pv .box.on')).toHaveCount(0);
});
