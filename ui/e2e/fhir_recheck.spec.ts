// A legacy FHIR conflict can be checked again without changing its original review record.
import { expect, test } from '@playwright/test';
import { execFileSync } from 'node:child_process';

const db = process.env.OWNHEALTH_E2E_DB ?? '';
function sql(query: string): string {
	return execFileSync('docker', ['exec', 'ownhealth-testpg', 'psql', '-v', 'ON_ERROR_STOP=1', '-U', 'postgres', '-d', db, '-qAtc', query], { encoding: 'utf8' }).trim();
}

for (const lang of ['en', 'es'] as const) {
	test(`checking a legacy FHIR conflict keeps approval manual (${lang})`, async ({ page }) => {
		const id = sql(`insert into review_item (kind, household_id, profile_id, document_id, payload, reasons, row_conf)
			select 'candidate_row', p.household_id, p.id, d.id,
			jsonb_build_object('page_no', 1, 'observation', jsonb_build_object(
				'profile_id', p.id, 'printed_name', 'Synthetic diastolic E2E', 'printed_value', '83',
				'printed_unit', 'mm[Hg]', 'value_num', '83', 'alias_group', 'synthetic_pressure',
				'effective_at', '2026-02-01T09:00:53Z', 'document_id', d.id,
				'fhir', '{"resourceType":"Observation","id":"synthetic-pressure-e2e-${lang}","status":"final",
				"code":{"coding":[{"system":"http://loinc.org","code":"8462-4","display":"Synthetic diastolic E2E"}]},
				"effectiveDateTime":"2026-02-01T09:00:53Z",
				"valueQuantity":{"value":83,"code":"mm[Hg]","unit":"mmHg","system":"http://unitsofmeasure.org"}}'::jsonb),
				'src', jsonb_build_object('kind', 'fhir_import', 'profile_id', p.id, 'document_id', d.id,
				'import_ref', 'synthetic/Observation/synthetic-pressure-e2e-${lang}'),
				'checks', '[{"name":"conflict","ok":false,"reason":"conflict"}]'::jsonb),
			array['conflict'], 1 from profile p join document d on d.profile_id = p.id
			where p.slug = 'alex' and d.status = 'active' order by d.created_at limit 1 returning id`);
		expect(id).not.toBe('');
		try {
			await page.goto(`/import-review?profile=alex&item=${id}&lang=${lang}`);
			const row = page.locator(`[data-row="${id}"]`);
			await expect(row).toBeVisible();
			const before = sql(`select payload::text || reasons::text || status from review_item where id = '${id}'`);
			const button = row.getByRole('button', { name: lang === 'en' ? 'New check' : 'Nueva comprobación', exact: true });
			await button.click();
			await expect(row.getByRole('status')).toContainText(lang === 'en' ? 'No failed checks.' : 'Ninguna comprobación fallida.');
			await expect(row.getByRole('status')).toContainText(lang === 'en' ? 'Approval is manual.' : 'La aprobación es manual.');
			expect(sql(`select payload::text || reasons::text || status from review_item where id = '${id}'`)).toBe(before);
			// A failed repeat clears the old preview and shows the error; it cannot approve the item.
			await page.route(`**/api/review/${id}/recheck`, (route) => route.fulfill({ status: 409,
				json: { detail: { code: 'recheck_unavailable', message: 'Saved content unavailable.' } } }));
			await button.click();
			await expect(row.getByRole('status')).toHaveCount(0);
			await expect(row.getByRole('alert')).toBeVisible();
			expect(sql(`select status from review_item where id = '${id}'`)).toBe('open');
		} finally {
			sql(`delete from review_item where id = '${id}'`);
		}
	});
}
