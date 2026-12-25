// #647: accepting a result whose date reads two ways leads to the question instead of a bare error.
import { expect, test } from '@playwright/test';
import { execFileSync } from 'node:child_process';

const db = process.env.OWNHEALTH_E2E_DB ?? '';
function sql(query: string): string {
	return execFileSync('docker', ['exec', 'ownhealth-testpg', 'psql', '-v', 'ON_ERROR_STOP=1', '-U', 'postgres', '-d', db, '-qAtc', query], { encoding: 'utf8' }).trim();
}

const order = JSON.stringify({
	printed: { birth: null, collected: '11/03/2025', reported: null },
	short_year: false,
	read_as: 'day_first',
	unclear: true,
	chosen: null,
	readings: {
		day_first: { birth: null, collected: '2025-03-11', reported: null },
		month_first: { birth: null, collected: '2025-11-03', reported: null }
	}
});

for (const lang of ['en', 'es'] as const) {
	test(`an accept before the date order is answered leads to the question (${lang})`, async ({ page }) => {
		const doc = sql(`select d.id from document d join profile p on p.id = d.profile_id
			where p.slug = 'alex' and d.status = 'active' and d.mime = 'application/pdf'
			and not d.flags ? 'date_order' and not d.flags ? 'clinical_archive' and not d.flags ? 'archive_source'
			order by d.created_at limit 1`);
		expect(doc).not.toBe('');
		sql(`update document set flags = flags || jsonb_build_object('date_order', '${order}'::jsonb) where id = '${doc}'`);
		const id = sql(`insert into review_item (kind, household_id, profile_id, document_id, payload, reasons, row_conf)
			select 'candidate_row', p.household_id, p.id, d.id,
			jsonb_build_object('page_no', 1, 'observation', jsonb_build_object(
				'profile_id', p.id, 'printed_name', 'Synthetic date E2E', 'printed_value', '83',
				'printed_unit', 'mg/dL', 'value_num', '83', 'alias_group', 'synthetic_date_e2e',
				'effective_at', '2025-03-11T00:00:00+00:00', 'document_id', d.id),
				'src', jsonb_build_object('kind', 'document_region', 'profile_id', p.id, 'document_id', d.id,
				'page_no', 1, 'bbox', '[70, 120, 105, 134]'::jsonb),
				'checks', '[{"name":"dates","ok":false,"reason":"date_invalid"}]'::jsonb),
			array['date_invalid'], 1 from document d join profile p on p.id = d.profile_id
			where d.id = '${doc}' returning id`);
		try {
			await page.goto(`/import-review?profile=alex&item=${id}&lang=${lang}`);
			const row = page.locator(`[data-row="${id}"]`);
			await expect(row).toBeVisible();
			await row.getByRole('button', { name: `${lang === 'en' ? 'Accept' : 'Aceptar'} Synthetic date E2E` }).click();
			await expect(row.getByRole('alert')).toContainText(
				lang === 'en' ? 'Choose the date order of the report first.' : 'Elige primero el orden de las fechas del informe.'
			);
			const question = page.locator('#dorder');
			await expect(question).toBeFocused();
			await expect(question).toBeInViewport();
			expect(sql(`select status from review_item where id = '${id}'`)).toBe('open');
		} finally {
			sql(`delete from review_item where id = '${id}'`);
			sql(`update document set flags = flags - 'date_order' where id = '${doc}'`);
		}
	});
}
