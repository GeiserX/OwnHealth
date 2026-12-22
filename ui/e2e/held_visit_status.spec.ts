// A held FHIR visit whose source did not say whether it took place is saved with the status a person picks.
import { expect, test } from '@playwright/test';
import { execFileSync } from 'node:child_process';

const db = process.env.OWNHEALTH_E2E_DB ?? '';
function sql(query: string): string {
	return execFileSync('docker', ['exec', 'ownhealth-testpg', 'psql', '-v', 'ON_ERROR_STOP=1', '-U', 'postgres', '-d', db, '-qAtc', query], { encoding: 'utf8' }).trim();
}

test('a held past visit asks for its status and is saved with it', async ({ page }, testInfo) => {
	const mark = `synthetic-visit-${crypto.randomUUID().slice(0, 8)}`;
	const id = sql(`insert into review_item (kind, household_id, profile_id, document_id, payload, reasons, row_conf)
		select 'fhir_unmapped', p.household_id, p.id, d.id,
		jsonb_build_object('projection', 'record', 'record_kind', 'visit',
			'record', jsonb_build_object('profile_id', p.id, 'provider_name', '${mark}',
				'period_start', '2026-05-12T10:00:00+02:00', 'visit_status', null,
				'fhir', jsonb_build_object('resourceType', 'Encounter', 'id', '${mark}', 'status', 'unknown',
					'period', jsonb_build_object('start', '2026-05-12T10:00:00+02:00'))),
			'src', jsonb_build_object('kind', 'fhir_import', 'profile_id', p.id, 'document_id', d.id,
				'import_ref', 'synthetic/Encounter/${mark}'),
			'checks', '[{"name":"visit_status","ok":false,"reason":"unmapped"}]'::jsonb),
		array['unmapped'], 1 from profile p join document d on d.profile_id = p.id
		where p.slug = 'alex' and d.status = 'active' order by d.created_at limit 1 returning id`);
	expect(id).not.toBe('');
	try {
		await page.goto(`/import-review?profile=alex&item=${id}&lang=en`);
		const row = page.locator(`[data-row="${id}"]`);
		const status = row.getByRole('combobox', { name: 'Did it take place?' });
		const accept = row.getByRole('button', { name: 'Accept', exact: true });
		await expect(status).toBeVisible();
		await expect(row).toContainText(`2026-05-12 · ${mark}`);
		await expect(accept).toBeDisabled();
		await row.screenshot({ path: testInfo.outputPath('held-visit-asks.png') });
		await status.selectOption({ label: 'Took place' });
		await expect(accept).toBeEnabled();
		await page.screenshot({ path: testInfo.outputPath('held-visit-picked.png') });
		await accept.click();
		await expect(row).toHaveCount(0);
		expect(sql(`select status from review_item where id = '${id}'`)).toBe('accepted');
		expect(sql(`select visit_status || '|' || status from encounter where provider_name = '${mark}'`)).toBe('completed|current');
	} finally {
		// the specs share one database: neither the visit nor its review item stays in it
		sql(`delete from encounter where provider_name = '${mark}'`);
		sql(`delete from review_item where id = '${id}'`);
	}
});
