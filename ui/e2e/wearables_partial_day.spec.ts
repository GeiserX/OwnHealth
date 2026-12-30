// A day whose source has data in clearly fewer hours than another device of that day: the heart rate card
// says so and the day in the table names both devices with their hours and the gap. Seeded with psql for
// Lucía Rivera, as wearables_hrv_note.spec.ts does.
import { expect, test } from '@playwright/test';
import { execFileSync } from 'node:child_process';

const db = process.env.OWNHEALTH_E2E_DB ?? '';
const pid = `(select id from profile where slug = 'lucia' order by created_at limit 1)`;
const owned = `(select id from wearable_source where profile_id = ${pid} and provider = 'gadgetbridge' and device in ('Test Watch', 'Test Band'))`;

function sql(q: string): void {
	execFileSync('docker', ['exec', 'ownhealth-testpg', 'psql', '-U', 'postgres', '-d', db, '-qAtc', q], { encoding: 'utf8' });
}

function clean() {
	if (!db) return;
	sql(`delete from wearable_rollup where source_id in ${owned}`);
	sql(`delete from wearable_sample where source_id in ${owned}`);
	sql(`delete from wearable_source where id in ${owned}`);
}
test.beforeEach(clean);
test.afterEach(clean);

/** Yesterday's heart rate of one device, read every 5 minutes for `hours` hours from 07:00. */
function pulse(device: string, hours: number, v: number) {
	const day = `(current_date - 1)::timestamp at time zone 'UTC'`;
	const source = `from wearable_source where profile_id = ${pid} and device = '${device}'`;
	sql(`insert into wearable_source (profile_id, provider, device) values (${pid}, 'gadgetbridge', '${device}')`);
	sql(
		`insert into wearable_sample (profile_id, metric, t, v, tz_offset_min, source_id) ` +
			`select ${pid}, 'hr', ${day} + interval '7 hours' + n * interval '5 minutes', ${v}, 0, (select id ${source}) from generate_series(0, ${hours * 12 - 1}) n`
	);
	sql(
		`insert into wearable_rollup (profile_id, metric, source_id, bucket, t, n, v_min, v_max, v_avg, v_sum, v_p10, v_p50, v_p90, coverage) ` +
			`select ${pid}, 'hr', id, 'day', ${day}, ${hours * 12}, ${v}, ${v}, ${v}, ${v * hours * 12}, ${v}, ${v}, ${v}, ${hours} / 24.0 ${source}`
	);
}

for (const [lang, title, note, table, cell] of [
	['en', 'Heart rate', 'On 1 of these days, another device has data in more hours than the one shown.', 'Daily values', 'data in 5 h; Test Band: 14 h, only there: 12:00–21:00'],
	['es', 'Frecuencia cardiaca', 'En 1 de estos días, otro dispositivo tiene datos en más horas que el mostrado.', 'Valores diarios', 'datos en 5 h; Test Band: 14 h, solo ahí: 12:00–21:00']
] as const) {
	test(`a partial day names both devices and their hours in ${lang}`, async ({ page }) => {
		expect(db, 'the config names the database').not.toBe('');
		pulse('Test Watch', 5, 70);
		pulse('Test Band', 14, 80);
		await page.goto(`/wearables?lang=${lang}`);
		await page.getByRole('button', { name: 'Lucía Rivera', exact: true }).click();
		const card = page.locator('.card', { has: page.getByRole('heading', { name: new RegExp(`^\\s*${title}`) }) });
		await expect(card.locator('.note')).toContainText(note, { timeout: 30_000 });
		await card.getByText(table, { exact: true }).click();
		await expect(card.locator('.days')).toContainText(cell);
		await page.screenshot({ path: test.info().outputPath(`wearables-partial-${lang}.png`), fullPage: true });
	});
}
