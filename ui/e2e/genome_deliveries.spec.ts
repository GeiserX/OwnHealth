import { expect, test, type Page } from '@playwright/test';

// Synthetic delivery: made-up lab, sample and files only.
const deliveryId = '3f0b8c1e-7d3a-4c39-9a51-0c2b6b1f7a10';
const datasetId = '9b7e2f4c-1a6d-4e0b-8c3f-5d2a7e9b1c04';
const asset = (over: Record<string, unknown>) => ({
	id: crypto.randomUUID(),
	role: 'alignment',
	label: null,
	parent_id: null,
	byte_size: 98_400_000_000,
	sha256: 'ab'.repeat(32),
	storage: 'reference',
	root: 'lab',
	document_id: null,
	dataset_id: null,
	dataset_file: null,
	pipeline_version: null,
	reference_version: null,
	verification_state: 'verified',
	integrity: 'verified',
	verified_at: '2026-04-02T10:00:00Z',
	checking: false,
	src: 'synthetic-src',
	recorded_at: '2026-04-01T10:00:00Z',
	...over
});
const delivery = {
	id: deliveryId,
	revision_id: deliveryId,
	revisions: 1,
	sample_id: 'LN-SAMPLE-7',
	assay: 'wgs',
	supplier: 'LabNorte',
	build: 'GRCh38',
	received_on: '2026-03',
	received_precision: 'month',
	revision: 'first run',
	source_ref: 'LN-ORDER-0001',
	src: 'synthetic-src',
	recorded_at: '2026-04-01T10:00:00Z',
	integrity: { verified: 1, unchecked: 0, problem: 1, unavailable: 1 },
	assets: [
		asset({ role: 'variant_calls', storage: 'managed', root: null, byte_size: 1536 }),
		asset({ verification_state: 'checksum_mismatch', integrity: 'problem' }),
		asset({ role: 'raw_reads', label: 'Lane 1 reads', storage: 'unavailable', root: null, byte_size: null, sha256: null, verification_state: 'unchecked', integrity: 'unavailable' })
	],
	datasets: [{ id: datasetId, assay: 'WGS', build: 'GRCh38', status: 'current', imported_at: '2026-04-03T09:00:00Z', src_id: 'synthetic-ds' }]
};

async function deliveries(page: Page, body: Record<string, unknown>) {
	await page.route('**/api/profiles/alex/genome/deliveries', async (route) => {
		if (route.request().method() !== 'GET') return route.fallback();
		await route.fulfill({ json: body });
	});
}

async function stepUp(page: Page) {
	let fresh = false;
	await page.route('**/api/auth/step-up/begin', (route) => route.fulfill({ json: { method: 'password' } }));
	await page.route('**/api/auth/step-up/finish', async (route) => {
		fresh = true;
		await route.fulfill({ json: { ok: true, valid_seconds: 300 } });
	});
	return () => fresh;
}

test('the owner sees each file, its integrity and the genome it led to, and asks for a check', async ({ page }) => {
	await deliveries(page, { deliveries: [delivery], withheld: { raw: 0, sensitive: 0, minor_rule: 0 }, can_manage: true, roots: ['lab'] });
	let checked = false;
	await page.route(`**/api/profiles/alex/genome/deliveries/${deliveryId}/verify`, async (route) => {
		checked = true;
		await route.fulfill({ json: { files: 2, queued: 2 } });
	});
	await page.goto('/genome?lang=en');
	const card = page.getByRole('region', { name: 'Lab deliveries' });
	await expect(card).toBeVisible();
	const row = card.getByRole('listitem', { name: 'Delivery from LabNorte: Whole genome' });
	await expect(row.getByText('Received 2026-03')).toBeVisible();
	const files = row.getByRole('list', { name: 'Files' });
	await expect(files.getByRole('listitem')).toHaveCount(3);
	await expect(files.getByText('Variant calls')).toBeVisible();
	await expect(files.getByText('Stored in OwnHealth')).toBeVisible();
	await expect(files.getByText('1.5 KB')).toBeVisible();
	await expect(files.getByText('Problem found')).toBeVisible();
	await expect(files.getByText('Its content does not match what the lab stated.')).toBeVisible();
	await expect(files.getByText('Kept in the “lab” folder')).toBeVisible();
	await expect(files.getByText('Lane 1 reads')).toBeVisible();
	await expect(files.getByText('Not available here')).toBeVisible();
	await expect(row.getByText('Whole genome imported 2026-04-03')).toBeVisible();
	await row.getByRole('button', { name: 'Verify files' }).click();
	await expect(row.getByRole('status')).toHaveText('Checking 2 files. Large files can take a while.');
	expect(checked).toBe(true);
});

test('adding a delivery confirms it is you, reviews the manifest, then saves the chosen genomes', async ({ page }) => {
	await deliveries(page, { deliveries: [], withheld: { raw: 0, sensitive: 0, minor_rule: 0 }, can_manage: true, roots: ['lab'] });
	const fresh = await stepUp(page);
	const manifest = JSON.stringify({ schema: 'ownhealth.genome-delivery/v1', subject: { sample_id: 'LN-SAMPLE-7' } });
	const reviews: boolean[] = [];
	await page.route('**/api/profiles/alex/genome/deliveries/review', async (route) => {
		reviews.push(fresh());
		expect(route.request().postDataJSON()).toEqual({ manifest });
		if (!fresh()) return route.fulfill({ status: 403, json: { detail: { code: 'step_up_required' } } });
		await route.fulfill({
			json: {
				manifest_sha256: 'cd'.repeat(32),
				profile: { slug: 'alex', display_name: 'Alex Rivera' },
				delivery: { sample_id: 'LN-SAMPLE-7', assay: 'wgs', supplier: 'LabNorte', build: 'GRCh38', revision: null, source_ref: null },
				received_on: '2026-03',
				files: [
					{ key: 'bam', role: 'alignment', label: null, size: 2000, sha256: 'ab'.repeat(32), parent: null, storage: 'reference', managed_by: null, root: 'lab', found: false, size_matches: null },
					{ key: 'reads', role: 'raw_reads', label: null, size: null, sha256: null, parent: null, storage: 'unavailable', managed_by: null, root: null, found: null, size_matches: null }
				],
				datasets: [{ id: datasetId, assay: 'WGS', build: 'GRCh38', sample_id: 'LN-SAMPLE-7', status: 'current', imported_at: '2026-04-03T09:00:00Z', suggested: true }],
				problems: [{ code: 'file_missing', key: 'bam' }]
			}
		});
	});
	let saved: unknown = null;
	await page.route('**/api/profiles/alex/genome/deliveries', async (route) => {
		if (route.request().method() !== 'POST') return route.fallback();
		saved = route.request().postDataJSON();
		await route.fulfill({ status: 201, json: { id: deliveryId } });
	});
	await page.goto('/genome?lang=en');
	const card = page.getByRole('region', { name: 'Lab deliveries' });
	await expect(card.getByText('No lab deliveries recorded yet.')).toBeVisible();
	await card.getByRole('button', { name: 'New lab delivery' }).click();
	await card.getByLabel('Or paste its text').fill(manifest);
	await card.getByRole('button', { name: 'Review' }).click();
	const dialog = page.getByRole('dialog', { name: 'Confirm it is you' });
	await dialog.getByLabel('Password').fill('synthetic-pass-phrase-10');
	await dialog.getByRole('button', { name: 'Confirm' }).click();
	const review = card.getByRole('region', { name: 'Delivery for Alex Rivera' });
	await expect(review).toBeVisible();
	expect(reviews).toEqual([false, true]);
	await expect(review.getByText('2 files')).toBeVisible();
	// a file without a label is named once, by its role
	await expect(review.getByText('Alignment', { exact: true })).toHaveCount(1);
	await expect(review.getByRole('list', { name: 'Things to check' })).toHaveText(/Alignment: not found in its folder\./);
	const pick = review.getByRole('checkbox', { name: /Whole genome imported 2026-04-03/ });
	await expect(pick).toBeChecked();

	// any edit after the review takes the review and its Save away, even back to the same text
	const text = card.getByLabel('Or paste its text');
	await text.fill(manifest.replace('LN-SAMPLE-7', 'LN-SAMPLE-8'));
	await expect(review).toHaveCount(0);
	await expect(card.getByRole('button', { name: 'Save delivery' })).toHaveCount(0);
	await text.fill(manifest);
	await expect(review).toHaveCount(0);
	await card.getByRole('button', { name: 'Review' }).click();
	await expect(review).toBeVisible();
	expect(reviews).toEqual([false, true, true]);
	await review.getByRole('button', { name: 'Save delivery' }).click();
	await expect(card.getByText('Delivery saved. Its files are being checked.')).toBeVisible();
	expect(saved).toEqual({ manifest, dataset_ids: [datasetId] });
});

test('a review that fails leaves nothing to save', async ({ page }) => {
	await deliveries(page, { deliveries: [], withheld: { raw: 0, sensitive: 0, minor_rule: 0 }, can_manage: true, roots: ['lab'] });
	await stepUp(page);
	const good = JSON.stringify({ schema: 'ownhealth.genome-delivery/v1', subject: { sample_id: 'LN-SAMPLE-7' } });
	await page.route('**/api/profiles/alex/genome/deliveries/review', async (route) => {
		if (route.request().postDataJSON().manifest !== good) {
			return route.fulfill({ status: 422, json: { detail: { code: 'bad_input', message: 'the manifest is not a genome delivery manifest' } } });
		}
		await route.fulfill({
			json: {
				manifest_sha256: 'cd'.repeat(32),
				profile: { slug: 'alex', display_name: 'Alex Rivera' },
				delivery: { sample_id: 'LN-SAMPLE-7', assay: 'wgs', supplier: 'LabNorte', build: 'GRCh38', revision: null, source_ref: null },
				received_on: null,
				files: [],
				datasets: [],
				problems: []
			}
		});
	});
	let posted = false;
	await page.route('**/api/profiles/alex/genome/deliveries', async (route) => {
		if (route.request().method() !== 'POST') return route.fallback();
		posted = true;
		await route.fulfill({ status: 201, json: { id: deliveryId } });
	});
	await page.goto('/genome?lang=en');
	const card = page.getByRole('region', { name: 'Lab deliveries' });
	await card.getByRole('button', { name: 'New lab delivery' }).click();
	const text = card.getByLabel('Or paste its text');
	await text.fill(good);
	await card.getByRole('button', { name: 'Review' }).click();
	const dialog = page.getByRole('dialog', { name: 'Confirm it is you' });
	await dialog.getByLabel('Password').fill('synthetic-pass-phrase-10');
	await dialog.getByRole('button', { name: 'Confirm' }).click();
	const review = card.getByRole('region', { name: 'Delivery for Alex Rivera' });
	await expect(review).toBeVisible();
	await text.fill('{"schema": "not a manifest"');
	await card.getByRole('button', { name: 'Review' }).click();
	await expect(card.getByRole('alert')).toBeVisible();
	await expect(review).toHaveCount(0);
	await expect(card.getByRole('button', { name: 'Save delivery' })).toHaveCount(0);
	expect(posted).toBe(false);
});

test('a reader without raw genome access sees what is hidden, in their language, and cannot add', async ({ page }) => {
	const shown = { ...delivery, assets: [], integrity: { verified: 0, unchecked: 0, problem: 0, unavailable: 0 } };
	await deliveries(page, { deliveries: [shown], withheld: { raw: 3, sensitive: 1, minor_rule: 0 }, can_manage: false, roots: [] });
	await page.goto('/genome?lang=es');
	const card = page.getByRole('region', { name: 'Entregas del laboratorio' });
	await expect(card.getByText('3 archivos ocultos: requieren acceso a los archivos genómicos en bruto.')).toBeVisible();
	await expect(card.getByText('1 informe oculto: requiere acceso a resultados sensibles.')).toBeVisible();
	await expect(card.getByRole('button', { name: 'Añadir una entrega' })).toHaveCount(0);
	await expect(card.getByRole('button', { name: 'Comprobar archivos' })).toHaveCount(0);
});
