// An Apple Health export whose birth date is one day off the profile's (a time-zone shift on the
// phone) is not refused: it waits in Import & review with both dates in plain words. Confirming it
// there imports the same stored file, and its readings reach the wearables screen. Synthetic export,
// built here, for the demo's Alex Rivera; it is retracted again at the end.
import { expect, test, type Page } from '@playwright/test';
import { Buffer } from 'node:buffer';
import { execFileSync } from 'node:child_process';

const db = process.env.OWNHEALTH_E2E_DB ?? '';
const FILE = 'export-e2e-birth-date.zip';
const DEVICE = 'Banda Sintética E2E';

/** One statement in the test database; its answer, trimmed. */
function sql(q: string): string {
	return execFileSync('docker', ['exec', 'ownhealth-testpg', 'psql', '-U', 'postgres', '-d', db, '-qAtc', q], { encoding: 'utf8' }).trim();
}

function crc32(data: Uint8Array): number {
	let crc = 0xffffffff;
	for (const byte of data) {
		crc ^= byte;
		for (let k = 0; k < 8; k++) crc = (crc >>> 1) ^ (0xedb88320 & -(crc & 1));
	}
	return (crc ^ 0xffffffff) >>> 0;
}

/** Little-endian header fields, written in order from offset 0: [bytes, value] pairs. */
function header(size: number, fields: [2 | 4, number][]): Uint8Array {
	const out = new Uint8Array(size);
	const view = new DataView(out.buffer);
	let at = 0;
	for (const [bytes, value] of fields) {
		if (bytes === 2) view.setUint16(at, value, true);
		else view.setUint32(at, value, true);
		at += bytes;
	}
	return out;
}

/** A stored (uncompressed) zip of one member, with a UTF-8 name and a 1980-01-01 date. */
function zipOf(name: string, body: string): Uint8Array {
	const data = new TextEncoder().encode(body);
	const file = new TextEncoder().encode(name);
	const crc = crc32(data);
	// version, UTF-8 flag, stored, time, date, crc, sizes, name length, extra length
	const entry: [2 | 4, number][] = [[2, 0x0800], [2, 0], [2, 0], [2, 0x21], [4, crc], [4, data.length], [4, data.length], [2, file.length], [2, 0]];
	const local = header(30, [[4, 0x04034b50], [2, 20], ...entry]);
	// comment length, disk, internal and external attributes, and the local header's offset are all zero
	const central = header(46, [[4, 0x02014b50], [2, 20], [2, 20], ...entry]);
	const end = header(22, [[4, 0x06054b50], [2, 0], [2, 0], [2, 1], [2, 1], [4, central.length + file.length], [4, local.length + file.length + data.length]]);
	return Buffer.concat([local, file, data, central, file, end]);
}

/** An export for Alex (born 1979-05-14 in the demo) that says 1979-05-13, with one step reading yesterday. */
function exportOneDayOff(): Uint8Array {
	const day = new Date(Date.now() - 86_400_000).toISOString().slice(0, 10);
	const device = `&lt;&lt;HKDevice: 0x1&gt;, name:${DEVICE}, model:${DEVICE}&gt;`;
	const xml =
		'<?xml version="1.0" encoding="UTF-8"?>\n<HealthData locale="es_ES">\n' +
		` <ExportDate value="${day} 20:00:00 +0100"/>\n` +
		' <Me HKCharacteristicTypeIdentifierDateOfBirth="1979-05-13"/>\n' +
		` <Record type="HKQuantityTypeIdentifierStepCount" sourceName="${DEVICE}" unit="count" device="${device}" ` +
		`startDate="${day} 10:00:00 +0100" endDate="${day} 10:05:00 +0100" value="432"/>\n` +
		'</HealthData>\n';
	return zipOf('apple_health_export/export.xml', xml);
}

/** Reload until `check` passes: the worker imports in the background. */
async function eventually(page: Page, check: () => Promise<void>) {
	await expect(async () => {
		await page.reload();
		await check();
	}).toPass({ timeout: 90_000, intervals: [1_000, 2_000, 3_000] });
}

test('an Apple Health export one day off waits for its owner, and imports once confirmed', async ({ page }) => {
	// two background imports, each waited for up to 90 s
	test.setTimeout(240_000);
	const errors: string[] = [];
	page.on('pageerror', (e) => errors.push(e.message));
	expect(db, 'the config names the database').not.toBe('');
	try {
		await page.goto('/import-review?lang=es');
		await page.evaluate(() => localStorage.setItem('oh.profile', 'alex'));
		await page.reload();
		await page.getByRole('button', { name: 'Alex Rivera', exact: true }).click();
		const open = page.getByRole('button', { name: 'Subir', exact: true });
		if ((await open.getAttribute('aria-expanded')) !== 'true') await open.click();
		// wait for the upload itself: a reload while it is in flight would cancel it
		const uploaded = page.waitForResponse((r) => new URL(r.url()).pathname === '/api/imports' && r.request().method() === 'POST');
		await page.locator('section.up input[type=file]').first().setInputFiles({ name: FILE, mimeType: 'application/zip', buffer: exportOneDayOff() });
		expect((await uploaded).ok(), 'the upload is accepted').toBeTruthy();

		// not refused: held as a question, with both dates in words
		const row = page.locator('table.others tr').filter({ hasText: '¿Es tuya esta exportación de Apple Health?' });
		await eventually(page, () => expect(row).toBeVisible({ timeout: 2_000 }));
		await expect(row).toContainText('La exportación indica 13 de mayo de 1979 como fecha de nacimiento y este perfil indica 14 de mayo de 1979.');
		await expect(row.getByRole('button', { name: 'Descartar la exportación' })).toBeVisible();
		expect(sql(`select count(*) from wearable_sample s join wearable_source w on w.id = s.source_id where w.device = '${DEVICE}'`)).toBe('0');

		await row.getByRole('button', { name: 'Sí, es mi exportación' }).click();
		await expect(row).toHaveCount(0);

		// the same stored export imports: its device is a tile on the wearables screen (the name also
		// shows as a chart's source and in its table, so look only at the device tiles)
		await page.goto('/wearables?lang=es');
		const tile = page.locator('div.devs').getByText(DEVICE, { exact: true });
		await eventually(page, () => expect(tile).toBeVisible({ timeout: 2_000 }));
		// and the profile's birth date stays as it was
		expect(sql(`select birth_date from profile where slug = 'alex'`)).toBe('1979-05-14');
		expect(errors).toEqual([]);
	} finally {
		// the export leaves again, so no other check sees its device
		const id = sql(`select id from document where filename = '${FILE}' and status = 'active'`);
		if (id) {
			const res = await page.request.post(`/api/documents/${id}/retract`, { data: { reason: 'e2e cleanup' } });
			expect(res.ok()).toBeTruthy();
		}
	}
});
