// Settings says before the download that the ZIP export leaves out sensitive genome data while the switch
// is off, and that it is not a complete backup (#562). The note depends on the switch, the person's
// age and the reader's own access, never on what the profile holds.
import { expect, test, type Page } from '@playwright/test';
import { execFileSync } from 'node:child_process';

const db = process.env.OWNHEALTH_E2E_DB ?? '';
function sql(query: string): string {
	return execFileSync('docker', ['exec', 'ownhealth-testpg', 'psql', '-v', 'ON_ERROR_STOP=1', '-U', 'postgres', '-d', db, '-qAtc', query], { encoding: 'utf8' }).trim();
}
const sensitiveFindings = (slug: string) =>
	Number(sql(`select count(*) from genome_finding f join profile p on p.id = f.profile_id where p.slug = '${slug}' and f.sensitive and f.status = 'current'`));

const CASES = [
	{
		lang: 'en',
		btn: 'Export everything',
		sw: 'Show in the app',
		gap: 'This ZIP leaves out sensitive genome findings and original genome files, so it is not a complete backup. This note is the same whether or not the profile has any.',
		files: 'This ZIP leaves out original genome files, so it is not a complete backup. This note is the same whether or not the profile has any.',
		fix: 'To include them, first turn on “Show in the app” under “Sensitive genome findings”, higher up on this card.'
	},
	{
		lang: 'es',
		btn: 'Exportar todo',
		sw: 'Mostrar en la app',
		gap: 'Este ZIP no incluye los hallazgos genómicos sensibles ni los archivos originales del genoma, así que no es una copia de seguridad completa. Este aviso es el mismo los tenga o no el perfil.',
		files: 'Este ZIP no incluye los archivos originales del genoma, así que no es una copia de seguridad completa. Este aviso es el mismo los tenga o no el perfil.',
		fix: 'Para incluirlos, activa antes «Mostrar en la app» en «Hallazgos genómicos sensibles», más arriba en esta tarjeta.'
	}
];

async function relative(page: Page, baseURL: string, data: Record<string, string>): Promise<{ slug: string; name: string }> {
	const name = `${data.first}${Date.now().toString(36)} Rivera`;
	const { first: _, ...rest } = data;
	const r = await page.request.post('/api/household/profiles', {
		headers: { Origin: baseURL },
		data: { display_name: name, role: 'guardian', sex_at_birth: 'female', country: 'ES', ...rest }
	});
	expect(r.status(), await r.text()).toBe(201);
	return { slug: (await r.json()).slug, name };
}

for (const c of CASES) {
	const exportOf = (page: Page, name: string) => page.getByRole('button', { name: `${c.btn} · ${name}`, exact: true });

	test(`the export note is the same for a profile with sensitive findings and one without (${c.lang})`, async ({ page, baseURL }) => {
		const adult = await relative(page, baseURL!, { first: 'Vera', relationship: 'sibling', birth_date: '1984-03-02' });
		expect(sensitiveFindings('alex')).toBeGreaterThan(0);
		expect(sensitiveFindings(adult.slug)).toBe(0);
		await page.goto(`/settings?lang=${c.lang}`);
		for (const [slug, name] of [['alex', 'Alex Rivera'], [adult.slug, adult.name]]) {
			await expect(page.locator(`#export-gap-${slug}`)).toHaveText(`${c.gap} ${c.fix}`);
			await expect(exportOf(page, name)).toHaveAccessibleDescription(`${c.gap} ${c.fix}`);
		}
	});

	test(`the export note goes when the switch is on and returns when it is off (${c.lang})`, async ({ page, baseURL }) => {
		const adult = await relative(page, baseURL!, { first: 'Irene', relationship: 'sibling', birth_date: '1984-03-02' });
		await page.goto(`/settings?lang=${c.lang}`);
		const note = page.locator(`#export-gap-${adult.slug}`);
		const toggle = page.getByRole('switch', { name: `${c.sw} · ${adult.name}`, exact: true });
		await expect(note).toBeVisible();
		await toggle.click();
		await expect(toggle).toHaveAttribute('aria-checked', 'true');
		await expect(note).toHaveCount(0);
		await expect(exportOf(page, adult.name)).toBeVisible();
		await expect(exportOf(page, adult.name)).toHaveAccessibleDescription('');
		await toggle.click();
		await expect(toggle).toHaveAttribute('aria-checked', 'false');
		await expect(note).toHaveText(`${c.gap} ${c.fix}`);
	});

	test(`a guardian whose access to the genome files is locked keeps a note with the switch on (${c.lang})`, async ({ page, baseURL }) => {
		const adult = await relative(page, baseURL!, { first: 'Olga', relationship: 'sibling', birth_date: '1984-03-02' });
		const put = async (path: string, data: object) => {
			const r = await page.request.put(`/api/profiles/${adult.slug}/${path}`, { headers: { Origin: baseURL! }, data });
			expect(r.status(), await r.text()).toBe(200);
		};
		const note = page.locator(`#export-gap-${adult.slug}`);
		await put('locks', { locks: ['read:genome_raw'] });
		await page.goto(`/settings?lang=${c.lang}`);
		await expect(note).toHaveText(c.gap);
		await put('sensitive', { ui: true });
		await page.reload();
		await expect(note).toHaveText(c.files);
		await put('locks', { locks: ['read:sensitive'] });
		await page.reload();
		await expect(note).toHaveText(c.gap);
		await put('locks', { locks: [] });
		await page.reload();
		await expect(exportOf(page, adult.name)).toBeVisible();
		await expect(note).toHaveCount(0);
	});

	test(`emergency access leaves the note, since the ZIP holds only what the own access reads (${c.lang})`, async ({ page, baseURL }) => {
		const adult = await relative(page, baseURL!, { first: 'Alma', relationship: 'sibling', birth_date: '1984-03-02' });
		const on = await page.request.put(`/api/profiles/${adult.slug}/sensitive`, { headers: { Origin: baseURL! }, data: { ui: true } });
		expect(on.status(), await on.text()).toBe(200);
		const note = page.locator(`#export-gap-${adult.slug}`);
		await page.goto(`/settings?lang=${c.lang}`);
		await expect(exportOf(page, adult.name)).toBeVisible();
		await expect(note).toHaveCount(0);
		sql(`update profile_grant g set categories = array_remove(categories, 'read:genome') from profile p where p.id = g.profile_id and p.slug = '${adult.slug}'`);
		// what an open emergency request does to the answer: the scope is back, and the own grant still lacks it
		let opened = 0;
		await page.route(/\/api\/(me|household|profiles)(\?.*)?$/, async (route) => {
			const r = await route.fetch();
			const body = await r.json();
			for (const p of Array.isArray(body) ? body : (body.profiles ?? [])) {
				if (p.slug !== adult.slug) continue;
				expect(p.scopes).not.toContain('read:genome');
				p.scopes = [...p.scopes, 'read:genome'];
				p.break_glass = true;
				opened += 1;
			}
			await route.fulfill({ response: r, json: body });
		});
		await page.reload();
		await expect(note).toHaveText(c.gap);
		expect(opened).toBeGreaterThan(0);
	});

	test(`a minor's guardian reads what the export leaves out, not a switch they cannot turn on (${c.lang})`, async ({ page, baseURL }) => {
		const child = await relative(page, baseURL!, { first: 'Nora', relationship: 'child', birth_date: '2018-04-09' });
		await page.goto(`/settings?lang=${c.lang}`);
		await expect(page.locator(`#export-gap-${child.slug}`)).toHaveText(c.gap);
		await expect(page.getByRole('switch', { name: `${c.sw} · ${child.name}`, exact: true })).toHaveAttribute('aria-disabled', 'true');
	});
}
