// An Apple Health export whose birth date is one day off the profile's (a time-zone shift on the
// phone) is not refused: it waits in Import & review with both dates in plain words. Confirming it
// there imports the same stored file, and its readings reach the wearables screen. Synthetic export,
// built here, for the demo's Alex Rivera; it is retracted again at the end.
import { expect, test, type Page } from '@playwright/test';
import { execFileSync } from 'node:child_process';

const db = process.env.OWNHEALTH_E2E_DB ?? '';
const FILE = 'export-e2e-birth-date.zip';
const DEVICE = 'Banda Sintética E2E';

/** One statement in the test database; its answer, trimmed. */
function sql(q: string): string {
	return execFileSync('docker', ['exec', 'ownhealth-testpg', 'psql', '-U', 'postgres', '-d', db, '-qAtc', q], { encoding: 'utf8' }).trim();
}

function crc32(data: Buffer): number {
	let crc = 0xffffffff;
	for (const byte of data) {
		crc ^= byte;
		for (let k = 0; k < 8; k++) crc = (crc >>> 1) ^ (0xedb88320 & -(crc & 1));
	}
	return (crc ^ 0xffffffff) >>> 0;
}

/** A stored (uncompressed) zip of one member. */
function zipOf(name: string, body: string): Buffer {
	const data = Buffer.from(body, 'utf8');
	const file = Buffer.from(name, 'utf8');
	const crc = crc32(data);
	const local = Buffer.alloc(30);
	local.writeUInt32LE(0x04034b50, 0);
	local.writeUInt16LE(20, 4);
	local.writeUInt16LE(0x0800, 6); // UTF-8 names
	local.writeUInt16LE(0, 8); // stored
	local.writeUInt16LE(0, 10);
	local.writeUInt16LE(0x21, 12); // 1980-01-01
	local.writeUInt32LE(crc, 14);
	local.writeUInt32LE(data.length, 18);
	local.writeUInt32LE(data.length, 22);
	local.writeUInt16LE(file.length, 26);
	local.writeUInt16LE(0, 28);
	const central = Buffer.alloc(46);
	central.writeUInt32LE(0x02014b50, 0);
	central.writeUInt16LE(20, 4);
	central.writeUInt16LE(20, 6);
	central.writeUInt16LE(0x0800, 8);
	central.writeUInt16LE(0, 10);
	central.writeUInt16LE(0, 12);
	central.writeUInt16LE(0x21, 14);
	central.writeUInt32LE(crc, 16);
	central.writeUInt32LE(data.length, 20);
	central.writeUInt32LE(data.length, 24);
	central.writeUInt16LE(file.length, 28);
	// extra, comment, disk, internal and external attributes, offset: all zero
	const end = Buffer.alloc(22);
	end.writeUInt32LE(0x06054b50, 0);
	end.writeUInt16LE(1, 8);
	end.writeUInt16LE(1, 10);
	end.writeUInt32LE(central.length + file.length, 12);
	end.writeUInt32LE(local.length + file.length + data.length, 16);
	return Buffer.concat([local, file, data, central, file, end]);
}

/** An export for Alex (born 1979-05-14 in the demo) that says 1979-05-13, with one step reading yesterday. */
function exportOneDayOff(): Buffer {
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
		await page.locator('section.up input[type=file]').first().setInputFiles({ name: FILE, mimeType: 'application/zip', buffer: exportOneDayOff() });

		// not refused: held as a question, with both dates in words
		const row = page.locator('table.others tr').filter({ hasText: '¿Es tuya esta exportación de Apple Health?' });
		await eventually(page, () => expect(row).toBeVisible({ timeout: 2_000 }));
		await expect(row).toContainText('La exportación indica 13 de mayo de 1979 como fecha de nacimiento y este perfil indica 14 de mayo de 1979.');
		await expect(row.getByRole('button', { name: 'Descartar la exportación' })).toBeVisible();
		expect(sql(`select count(*) from wearable_sample s join wearable_source w on w.id = s.source_id where w.device = '${DEVICE}'`)).toBe('0');

		await row.getByRole('button', { name: 'Sí, es mi exportación' }).click();
		await expect(row).toHaveCount(0);

		// the same stored export imports: its reading is on the wearables screen, under its device
		await page.goto('/wearables?lang=es');
		await eventually(page, () => expect(page.getByText(DEVICE, { exact: true })).toBeVisible({ timeout: 2_000 }));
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
