// The add-connection wizard (slice 19) against the fake vendors of fake-vendor.mjs: a person picks a
// SMART vendor, finds the facility in the US provider directory, copies the redirect URI and scopes,
// saves the app's client id and secret (sealed, never shown again), and connects; then Medicare (Blue
// Button) the same way, in Spanish. The directory is seeded with psql as a switched-off source, so
// opening the wizard never downloads a real vendor file. Every row made here is removed after.
import { expect, test, type Browser, type Page } from '@playwright/test';
import { execFileSync } from 'node:child_process';

const db = process.env.OWNHEALTH_E2E_DB ?? '';
const app = `http://127.0.0.1:${process.env.OWNHEALTH_E2E_PORT ?? 8190}`;
const fake = `http://127.0.0.1:${process.env.OWNHEALTH_E2E_FAKE_PORT ?? 9190}`;

function sql(q: string): string {
	return execFileSync('docker', ['exec', 'ownhealth-testpg', 'psql', '-v', 'ON_ERROR_STOP=1', '-U', 'postgres', '-d', db, '-qAtc', q], { encoding: 'utf8' }).trim();
}

function collectPageErrors(page: Page): string[] {
	const errors: string[] = [];
	page.on('pageerror', (e) => errors.push(e.message));
	return errors;
}

/** A fresh client secret per run: no secret literal in the repository. */
const freshSecret = () => Array.from(crypto.getRandomValues(new Uint8Array(24)), (b) => b.toString(16).padStart(2, '0')).join('');

const CLIENT_IDS = ['e2e-healow', 'e2e-medicare', 'e2e-oracle', 'e2e-delete-en', 'e2e-delete-es', 'e2e-bb-prod', 'e2e-bb-sandbox', 'e2e-bb-new'];
const SCOPES_V2 =
	'openid fhirUser launch/patient offline_access patient/Patient.rs patient/AllergyIntolerance.rs patient/Condition.rs patient/DiagnosticReport.rs patient/DocumentReference.rs patient/Encounter.rs patient/Immunization.rs patient/Medication.rs patient/MedicationRequest.rs patient/Observation.rs patient/Procedure.rs';

test.describe.configure({ mode: 'serial' });
test.use({ permissions: ['clipboard-read', 'clipboard-write'] });

let directory: string | null = null;

test.beforeAll(() => {
	expect(db, 'the config names the database').not.toBe('');
	// the household's directory, switched off so no run fetches the vendors' files: two facilities with
	// the same name at two vendors, so the search shows only the picked vendor's one
	const existing = sql("select s.id from source s join profile p on p.household_id = s.household_id where p.slug = 'alex' and s.kind = 'brands'");
	if (existing) return;
	directory = sql(
		"insert into source (household_id, kind, label, enabled) select household_id, 'brands', 'US provider directory', false from profile where slug = 'alex' returning id"
	);
	sql(`insert into fhir_brand_feed (source_id, vendor, fetched_at, entries) values ('${directory}', 'healow', now(), 1), ('${directory}', 'epic', now(), 1)`);
	sql(`insert into fhir_brand (source_id, vendor, name, endpoint, state) values
		('${directory}', 'healow', 'LabNorte Family Clinic', 'https://fhir4.healow.com/fhir/r4/LABNORTE', 'TX'),
		('${directory}', 'epic', 'LabNorte Family Clinic', 'https://fhir.labnorte.example/epic/r4', 'TX')`);
});

// Other specs share this database: remove only what this file made.
test.afterAll(() => {
	const ids = CLIENT_IDS.map((c) => `'${c}'`).join(',');
	sql(`begin;
		create temporary table wizard_e2e_client on commit drop as
			select id, client_secret_id from connector_client where client_id in (${ids});
		create temporary table wizard_e2e_source on commit drop as
			select id, secret_id from source where connector_client_id in (select id from wizard_e2e_client);
		delete from review_item where payload#>>'{source,id}' in (select id::text from wizard_e2e_source);
		delete from document where id in (
			select document_id from document_source where source_id in (select id from wizard_e2e_source)
		);
		delete from source where id in (select id from wizard_e2e_source);
		delete from secret where id in (select secret_id from wizard_e2e_source);
		delete from connector_client where id in (select id from wizard_e2e_client);
		commit`);
	if (directory) sql(`delete from source where id = '${directory}'`);
});

test('a person adds a SMART vendor from the directory, saves the client and connects, in English', async ({ page }) => {
	const errors = collectPageErrors(page);
	const secret = freshSecret();
	const alex = sql("select id from profile where slug = 'alex'");

	await page.goto('/connections?lang=en');
	await page.getByRole('link', { name: 'Add connection' }).click();
	await expect(page).toHaveURL(`${app}/connections/add`);
	await expect(page.getByRole('heading', { name: 'Add a connection', level: 1 })).toBeVisible();
	// every vendor of the file, none tried with a real account yet
	const vendors = page.locator('.vd');
	await expect(vendors).toHaveCount(8);
	await expect(vendors.filter({ hasText: 'not yet tried with a real account' })).toHaveCount(8);

	// a public vendor asks for no secret
	await page.locator('label[data-vendor="oracle"]').click();
	await expect(page.locator('[data-vendor="oracle"]')).toContainText('Public app (client id only)');
	await expect(page.getByText('An access token lasts 570 seconds.')).toBeVisible();

	await page.locator('label[data-vendor="healow"]').click();
	await expect(page.getByText('No real account has connected through this vendor yet.')).toBeVisible();
	// opening a directory vendor kept the household's one directory, switched off
	expect(sql("select count(*) || ' ' || bool_or(enabled) from source s join profile p on p.household_id = s.household_id where p.slug = 'alex' and s.kind = 'brands'")).toBe('1 false');
	await page.getByLabel('Hospital or clinic name').fill('LabNorte');
	await page.getByRole('button', { name: 'Search' }).click();
	const hit = page.locator('.opt').filter({ hasText: 'LabNorte Family Clinic' });
	await expect(hit).toHaveCount(1); // the Epic facility of the same name is not this vendor's
	await expect(hit).toContainText('https://fhir4.healow.com/fhir/r4/LABNORTE');
	await hit.click();
	await expect(page.getByRole('status').filter({ hasText: 'Server: https://fhir4.healow.com/fhir/r4/LABNORTE' })).toBeVisible();

	// the registration steps: the redirect URI and the scopes, each with a copy button
	await expect(page.getByRole('link', { name: 'Registration page ↗' })).toHaveAttribute('href', 'https://connect4.healow.com/');
	await expect(page.getByTestId('cw-redirect')).toHaveText(`${app}/api/connectors/callback`);
	await expect(page.getByTestId('cw-scopes')).toHaveText(SCOPES_V2);
	const steps = page.locator('.steps');
	await steps.locator('li').nth(2).getByRole('button', { name: 'Copy' }).click();
	await expect(steps.locator('li').nth(2).getByRole('button', { name: 'Copied' })).toBeVisible();
	expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(`${app}/api/connectors/callback`);
	await steps.locator('li').nth(3).getByRole('button', { name: 'Copy' }).click();
	expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(SCOPES_V2);
	await expect(page.getByText('Each renewal brings a new refresh token; OwnHealth drops the old one.')).toBeVisible();

	// the facility's real server is not reachable from the test: the fake vendor's address is typed
	await page.getByText('Another server address', { exact: true }).click();
	await page.getByLabel('The FHIR base address the facility gives').fill(fake);
	await expect(page.getByRole('status').filter({ hasText: `Server: ${fake}` })).toBeVisible();

	// a confidential vendor needs the secret before it saves
	const save = page.getByRole('button', { name: 'Save client' });
	await page.getByLabel('Client id', { exact: true }).fill('e2e-healow');
	await expect(save).toBeDisabled();
	await page.getByLabel('Client secret', { exact: true }).fill(secret);
	const answer = page.waitForResponse((r) => r.url().endsWith('/api/connectors/clients') && r.request().method() === 'POST');
	await page.getByLabel('Client secret', { exact: true }).press('Enter');
	const saved = await answer;
	expect(saved.status()).toBe(201);
	expect(await saved.text()).not.toContain(secret);
	// the form the keyboard was in is gone: the focus moves to its answer, not to the page body
	const done = page.getByRole('status').filter({ hasText: 'Client saved. The secret is sealed and not shown again.' });
	await expect(done).toBeVisible();
	await expect(done).toBeFocused();
	await expect(page.getByText('A client is saved for this server: e2e-healow. Its secret is sealed.')).toBeVisible();
	// the secret is nowhere on the page after the save, and sealed in the database
	await expect(page.locator('input[type="password"]')).toHaveCount(0);
	expect(await page.content()).not.toContain(secret);
	expect(sql(`select count(*) from connector_client c join secret s on s.id = c.client_secret_id where c.client_id = 'e2e-healow' and c.issuer = '${fake}' and s.purpose = 'connector_client_secret'`)).toBe('1');
	expect(sql(`select count(*) from connector_client c, secret s where c::text like '%${secret}%' or s::text like '%${secret}%' or encode(s.ciphertext, 'escape') like '%${secret}%'`)).toBe('0');
	expect(sql(`select count(*) from audit_event a where a::text like '%${secret}%'`)).toBe('0');
	expect(sql("select count(*) from audit_event where args_summary like 'vendor=healow replaced=false%'")).toBe('1');

	// connect through the launch route: the fake consents and the callback lands on Connections
	await page.getByLabel('Whose record').selectOption(alex);
	await page.getByLabel('Name of the connection').fill('LabNorte Family Clinic');
	await page.getByRole('button', { name: 'Connect at eClinicalWorks (healow)' }).click();
	await expect(page.getByRole('status').filter({ hasText: 'LabNorte Family Clinic is connected.' })).toBeVisible();
	await expect(page).toHaveURL(`${app}/connections`);
	const card = page.getByRole('article', { name: 'LabNorte Family Clinic' });
	await expect(card).toContainText('Health record (SMART on FHIR)');
	await expect(card).toContainText(fake);
	expect(sql(`select count(*) from source s join connector_client c on c.id = s.connector_client_id where c.client_id = 'e2e-healow' and s.secret_id is not null`)).toBe('1');
	// the fake saw this client's first grant, so the sign-in shows as ending in 3 days
	expect(await (await page.request.get(`${fake}/__book?client=e2e-healow`)).json()).toMatchObject({ grants: 1 });
	await expect(card).toContainText('The sign-in at the vendor ends in 3 days.');
	expect(errors).toEqual([]);
});

test('Medicare through the wizard, in Spanish, with the client saved once and reused', async ({ page }) => {
	const errors = collectPageErrors(page);
	const secret = freshSecret();
	const alex = sql("select id from profile where slug = 'alex'");

	// Spanish for the whole visit, the vendor's return to Connections included
	await page.addInitScript(() => localStorage.setItem('oh.lang', 'es'));
	await page.goto('/connections/add');
	await expect(page.getByRole('heading', { name: 'Añadir una conexión', level: 1 })).toBeVisible();
	await expect(page.locator('.vd').filter({ hasText: 'aún sin probar con una cuenta real' })).toHaveCount(8);

	// the SMART client saved in English is found again for the same server
	await page.locator('label[data-vendor="healow"]').click();
	await page.getByText('Otra dirección de servidor', { exact: true }).click();
	await page.getByLabel('La dirección base FHIR que da el centro').fill(fake);
	await expect(page.getByText('Hay un cliente guardado para este servidor: e2e-healow. Su secreto está sellado.')).toBeVisible();
	await expect(page.getByRole('button', { name: 'Conectar en eClinicalWorks (healow)' })).toBeVisible();

	// Blue Button: the vendor's own servers, production first
	await page.locator('label[data-vendor="bluebutton"]').click();
	await expect(page.getByRole('radio', { name: 'https://api.bluebutton.cms.gov/v3/fhir' })).toBeChecked();
	await expect(page.getByTestId('cw-scopes')).toHaveText('launch/patient patient/Patient.rs patient/Coverage.rs patient/ExplanationOfBenefit.rs');
	await expect(page.getByText('Cada token de renovación sirve una sola vez; OwnHealth guarda el nuevo al momento.')).toBeVisible();
	await expect(page.getByRole('link', { name: 'Página de registro ↗' })).toHaveAttribute('href', 'https://sandbox.bluebutton.cms.gov/');
	await page.getByText('Otra dirección de servidor', { exact: true }).click();
	await page.getByLabel('La dirección base FHIR que da el centro').fill(`${fake}/v3/fhir`);

	// a refusal reads in Spanish: a Blue Button address that is not a v3 base
	await page.getByLabel('La dirección base FHIR que da el centro').fill(`${fake}/v2/fhir`);
	await page.getByLabel('Id de cliente', { exact: true }).fill('e2e-medicare');
	await page.getByLabel('Secreto de cliente', { exact: true }).fill(secret);
	await page.getByRole('button', { name: 'Guardar cliente' }).click();
	await expect(page.getByRole('alert')).toHaveText('Medicare solo se conecta al servidor v3 de producción o de pruebas de CMS Blue Button.');
	// the secret left the page with the refused save
	await expect(page.getByLabel('Secreto de cliente', { exact: true })).toHaveValue('');
	expect(sql("select count(*) from connector_client where client_id = 'e2e-medicare'")).toBe('0');

	await page.getByLabel('La dirección base FHIR que da el centro').fill(`${fake}/v3/fhir`);
	await page.getByLabel('Id de cliente', { exact: true }).fill('e2e-medicare');
	await page.getByLabel('Secreto de cliente', { exact: true }).fill(secret);
	await page.getByRole('button', { name: 'Guardar cliente' }).click();
	await expect(page.getByRole('status').filter({ hasText: 'Cliente guardado. El secreto está sellado y no se vuelve a mostrar.' })).toBeVisible();
	expect(await page.content()).not.toContain(secret);

	await page.getByLabel('De quién es la historia').selectOption(alex);
	await page.getByLabel('Nombre de la conexión').fill('Medicare');
	await page.getByRole('button', { name: 'Conectar en CMS Blue Button 2.0' }).click();
	await expect(page.getByRole('status').filter({ hasText: 'Medicare está conectada.' })).toBeVisible();
	await expect(page).toHaveURL(`${app}/connections`);
	await expect(page.getByRole('article', { name: 'Medicare' })).toContainText('Medicare (Blue Button)');
	expect(errors).toEqual([]);
});

test('a Replace opened on one server never saves over another server\'s client', async ({ page }) => {
	const errors = collectPageErrors(page);
	const PROD = 'https://api.bluebutton.cms.gov/v3/fhir';
	const SANDBOX = 'https://sandbox.bluebutton.cms.gov/v3/fhir';
	const clientOf = (issuer: string) => sql(`select client_id from connector_client where vendor = 'bluebutton' and issuer = '${issuer}'`);
	await page.goto('/connections/add?lang=en');
	await page.locator('label[data-vendor="bluebutton"]').click();
	for (const [server, id] of [
		[PROD, 'e2e-bb-prod'],
		[SANDBOX, 'e2e-bb-sandbox']
	]) {
		await page.getByRole('radio', { name: server }).check();
		await page.getByLabel('Client id', { exact: true }).fill(id);
		await page.getByLabel('Client secret', { exact: true }).fill(freshSecret());
		await page.getByRole('button', { name: 'Save client' }).click();
		await expect(page.getByText(`A client is saved for this server: ${id}.`)).toBeVisible();
	}

	// Replace on the sandbox, then pick production: the draft does not follow, and production's client
	// shows as saved, with its own Replace
	await page.getByRole('button', { name: 'Replace' }).click();
	await page.getByLabel('Client id', { exact: true }).fill('e2e-bb-new');
	await expect(page.getByRole('status').filter({ hasText: `Server: ${SANDBOX}` })).toBeVisible();
	await page.getByRole('radio', { name: PROD }).check();
	await expect(page.getByText('A client is saved for this server: e2e-bb-prod.')).toBeVisible();
	await expect(page.getByLabel('Client id', { exact: true })).toHaveCount(0);
	await page.getByRole('button', { name: 'Replace' }).click();
	await expect(page.getByLabel('Client id', { exact: true })).toHaveValue('');
	await expect(page.locator('form #cw-save-for')).toHaveText(`Server: ${PROD}`);
	await page.getByRole('button', { name: 'Cancel' }).click();

	// a slow save of the sandbox's replacement lands on the sandbox, and its answer does not show on
	// production, picked while it ran
	await page.getByRole('radio', { name: SANDBOX }).check();
	await page.getByRole('button', { name: 'Replace' }).click();
	await page.getByLabel('Client id', { exact: true }).fill('e2e-bb-new');
	await page.getByLabel('Client secret', { exact: true }).fill(freshSecret());
	let release = () => {};
	const held = new Promise<void>((r) => (release = r));
	await page.route('**/api/connectors/clients', async (route) => {
		if (route.request().method() === 'POST') await held;
		await route.continue();
	});
	const answer = page.waitForResponse((r) => r.url().endsWith('/api/connectors/clients') && r.request().method() === 'POST');
	await page.getByRole('button', { name: 'Save client' }).click();
	await page.getByRole('radio', { name: PROD }).check();
	await page.getByRole('button', { name: 'Replace' }).click();
	const nextSecret = freshSecret();
	await page.getByLabel('Client secret', { exact: true }).fill(nextSecret);
	const refreshed = page.waitForResponse((r) => r.url().endsWith('/api/connectors/clients') && r.request().method() === 'GET');
	release();
	await answer;
	await refreshed;
	await page.unroute('**/api/connectors/clients');
	await expect(page.getByLabel('Client secret', { exact: true })).toHaveValue(nextSecret);
	await page.getByRole('button', { name: 'Cancel' }).click();
	await expect(page.getByText('A client is saved for this server: e2e-bb-prod.')).toBeVisible();
	await expect(page.getByText('Client saved. The secret is sealed and not shown again.')).toHaveCount(0);
	expect(clientOf(PROD)).toBe('e2e-bb-prod');
	expect(clientOf(SANDBOX)).toBe('e2e-bb-new');
	expect(errors).toEqual([]);
});

test('a late directory answer does not fill the list of the vendor picked after it', async ({ page }) => {
	const errors = collectPageErrors(page);
	await page.goto('/connections/add?lang=en');
	await page.locator('label[data-vendor="healow"]').click();
	// hold the search answer until the person has moved on to Epic
	let release = () => {};
	const held = new Promise<void>((r) => (release = r));
	await page.route('**/api/brands?*', async (route) => {
		await held;
		await route.continue();
	});
	await page.getByLabel('Hospital or clinic name').fill('LabNorte');
	const answer = page.waitForResponse((r) => r.url().includes('/api/brands?'));
	await page.getByRole('button', { name: 'Search' }).click();
	await page.locator('label[data-vendor="epic"]').click();
	await expect(page.getByLabel('Hospital or clinic name')).toHaveValue('');
	release();
	await answer;
	// the healow search answered after the switch: Epic's list stays empty, not filled from it
	await page.waitForTimeout(500);
	await expect(page.locator('.opt').filter({ hasText: 'LabNorte Family Clinic' })).toHaveCount(0);
	await expect(page.getByText('No facility of this vendor matches that name.')).toHaveCount(0);
	// Epic's own search still finds Epic's facility
	await page.unroute('**/api/brands?*');
	await page.getByLabel('Hospital or clinic name').fill('LabNorte');
	await page.getByRole('button', { name: 'Search' }).click();
	await expect(page.locator('.opt').filter({ hasText: 'LabNorte Family Clinic' })).toContainText('https://fhir.labnorte.example/epic/r4');
	expect(errors).toEqual([]);
});

test('the SMART wizard distinguishes a missing configuration from an outage in both languages', async ({ page }) => {
	const errors = collectPageErrors(page);
	await page.goto('/connections/add?lang=en');
	await page.locator('label[data-vendor="oracle"]').click();
	await page.getByText('Another server address', { exact: true }).click();
	// a page of the right host, but not the FHIR base: no SMART document there
	await page.getByLabel('The FHIR base address the facility gives').fill(`${fake}/es`);
	await page.getByLabel('Client id', { exact: true }).fill('e2e-oracle');
	await page.getByRole('button', { name: 'Save client' }).click();
	await expect(page.getByRole('status').filter({ hasText: 'Client saved.' })).toBeVisible();
	await page.getByRole('button', { name: 'Connect at Oracle Health' }).click();
	await expect(page.getByRole('alert')).toHaveText('This address does not answer as a SMART server. Check the FHIR base address the facility gives.');
	await expect(page).toHaveURL(`${app}/connections/add?lang=en`);
	// The same public client can launch against another address, without another registration.
	for (const [lang, another, address, connect, message] of [
		['en', 'Another server address', 'The FHIR base address the facility gives',
			'Connect at Oracle Health', "The vendor's server could not be reached. Try again later."],
		['es', 'Otra dirección de servidor', 'La dirección base FHIR que da el centro',
			'Conectar en Oracle Health', 'No se pudo contactar con el servidor del proveedor. Inténtalo más tarde.']
	]) {
		await page.goto(`/connections/add?lang=${lang}`);
		await page.locator('label[data-vendor="oracle"]').click();
		await page.getByText(another, { exact: true }).click();
		await page.getByLabel(address).fill(`${fake}/down-${lang}`);
		await page.getByRole('button', { name: connect }).click();
		await expect(page.getByRole('alert')).toHaveText(message);
		await expect(page.getByRole('button', { name: connect })).toBeEnabled();
		await page.screenshot({ path: test.info().outputPath(`smart-outage-${lang}.png`) });
	}
	expect(errors).toEqual([]);
});

/** A new member of the household with one grant on Alex, signed in with a password. */
async function member(browser: Browser, role: 'viewer' | 'guardian') {
	const headers = { Origin: app };
	const owner = await browser.newContext({ baseURL: app, colorScheme: 'dark' });
	const invite = await owner.request.post('/api/household/invites', { headers, data: { display_name: `Pat Rivera ${Date.now()}`, locale: 'en' } });
	expect(invite.status()).toBe(201);
	const { user_id, code } = await invite.json();
	const grant = await owner.request.put('/api/grants', { headers, data: { user_id, profile: 'alex', role } });
	expect(grant.status(), await grant.text()).toBe(200);
	await owner.close();
	const ctx = await browser.newContext({ baseURL: app, colorScheme: 'dark' });
	const enrol = await ctx.request.post('/api/auth/enroll/password', { headers, data: { code, password: 'synthetic-pass-phrase-19' } });
	expect(enrol.status(), await enrol.text()).toBe(200);
	return ctx;
}

test('a person who only views a record gets no Add connection button, and the wizard says who connects', async ({ browser }) => {
	const ctx = await member(browser, 'viewer');
	const page = await ctx.newPage();
	const errors = collectPageErrors(page);
	await page.goto('/connections?lang=en');
	await expect(page.getByRole('heading', { name: 'Connections', level: 1 })).toBeVisible();
	await page.waitForLoadState('networkidle');
	await expect(page.getByRole('link', { name: 'Add connection' })).toHaveCount(0);
	// a typed address reaches the wizard, which says who may connect instead of "not shared"
	await page.goto('/connections/add?lang=en');
	await expect(page.getByText('You can connect records for profiles you manage.')).toBeVisible();
	await expect(page.getByText('Not shared with you')).toHaveCount(0);
	expect(errors).toEqual([]);
	await ctx.close();
});

test('a guardian can set up connections only for unclaimed profiles', async ({ browser }) => {
	const ctx = await member(browser, 'guardian');
	const page = await ctx.newPage();
	try {
		await page.goto('/connections?lang=en');
		await expect(page.getByRole('heading', { name: 'Connections', level: 1 })).toBeVisible();
		await expect(page.getByRole('link', { name: 'Set up a wearable' })).toHaveCount(0);
		await expect(page.getByRole('link', { name: 'Add connection' })).toHaveCount(0);
		await page.goto('/connections/wearables?lang=en');
		await expect(page.getByText('You can set up wearables for profiles you manage.')).toBeVisible();
		await page.goto('/connections/add?lang=en');
		await expect(page.getByText('You can connect records for profiles you manage.')).toBeVisible();

		// Alex has a login. Give this member a second grant on Lucía, who has yet to claim her profile.
		const owner = await browser.newContext({ baseURL: app, colorScheme: 'dark' });
		try {
			const { user } = await (await ctx.request.get('/api/me')).json();
			const grant = await owner.request.put('/api/grants', {
				headers: { Origin: app },
				data: { user_id: user.id, profile: 'lucia', role: 'guardian' }
			});
			expect(grant.status(), await grant.text()).toBe(200);
		} finally {
			await owner.close();
		}
		await page.goto('/connections?lang=en');
		await expect(page.getByRole('link', { name: 'Set up a wearable' })).toBeVisible();
		await page.getByRole('link', { name: 'Add connection' }).click();
		await page.locator('label[data-vendor="healow"]').click();
		await page.getByText('Another server address', { exact: true }).click();
		await page.getByLabel('The FHIR base address the facility gives').fill(fake);
		const whose = page.getByLabel('Whose record');
		await expect(whose.locator('option')).toHaveText(['Lucía Rivera']);
	} finally {
		await ctx.close();
	}
});

for (const language of ['en', 'es'] as const) {
	const words = language === 'en'
		? { list: 'Saved clients', remove: 'Delete client', cancel: 'Cancel', done: 'Client deleted.', busy: 'Disconnect the connections that use this client before deleting it.' }
		: { list: 'Clientes guardados', remove: 'Eliminar cliente', cancel: 'Cancelar', done: 'Cliente eliminado.', busy: 'Desconecta las conexiones que usan este cliente antes de eliminarlo.' };

	test(`the wizard deletes an unused client and keeps a connected one in ${language}`, async ({ page }) => {
		const secret = freshSecret();
		const clientId = `e2e-delete-${language}`;
		const issuer = `https://mistyped-${language}.labnorte.example/fhir`;
		await page.goto(`/connections/add?lang=${language}`);
		const saved = await page.request.post('/api/connectors/clients', {
			headers: { Origin: app },
			data: { vendor: 'healow', issuer, client_id: clientId, client_secret: secret }
		});
		expect(saved.status()).toBe(201);
		const { client } = await saved.json();
		const sealedId = sql(`select client_secret_id from connector_client where id = '${client.id}'`);
		await page.reload();

		const list = page.getByRole('region', { name: words.list });
		const row = list.getByRole('listitem').filter({ hasText: clientId });
		await expect(row).toContainText(issuer);
		await expect(page.locator('body')).not.toContainText(secret);
		await row.getByRole('button', { name: words.remove }).click();
		await row.getByRole('button', { name: words.cancel }).click();
		await expect(row.getByRole('button', { name: words.remove })).toBeFocused();

		const staleTab = await page.context().newPage();
		await staleTab.goto('/connections/add?lang=' + language);
		const staleRow = staleTab.getByRole('listitem').filter({ hasText: clientId });
		await staleRow.getByRole('button', { name: words.remove }).click();

		await row.getByRole('button', { name: words.remove }).click();
		if (process.env.OWNHEALTH_E2E_SHOTS) {
			await list.screenshot({ path: `${process.env.OWNHEALTH_E2E_SHOTS}/saved-client-${language}.png` });
		}
		await row.getByRole('button', { name: words.remove }).click();
		const done = list.getByRole('status').filter({ hasText: words.done });
		await expect(done).toBeFocused();
		await expect(row).toHaveCount(0);
		expect(sql(`select count(*) from secret where id = '${sealedId}'`)).toBe('0');
		const gone = staleTab.waitForResponse((r) =>
			r.url().endsWith('/api/connectors/clients/' + client.id) && r.request().method() === 'DELETE'
		);
		await staleRow.getByRole('button', { name: words.remove }).click();
		expect((await gone).status()).toBe(404);
		await expect(staleTab.getByRole('status').filter({ hasText: words.done })).toBeFocused();
		await expect(staleRow).toHaveCount(0);
		await staleTab.close();


		const connected = list.getByRole('listitem').filter({ hasText: 'e2e-healow' });
		await connected.getByRole('button', { name: words.remove }).click();
		await connected.getByRole('button', { name: words.remove }).click();
		await expect(connected.getByRole('alert')).toHaveText(words.busy);
		await expect(connected).toBeVisible();
	});
}

test('deleting a client lets a person hide its switched-off connection and keeps its imports', async ({ page }) => {
	const issuer = 'https://old.labnorte.example/fhir';
	const label = 'Historic LabNorte Clinic';
	const headers = { Origin: app };
	const saved = await page.request.post('/api/connectors/clients', {
		headers,
		data: { vendor: 'oracle', issuer, client_id: 'e2e-orphan' }
	});
	expect(saved.status()).toBe(201);
	const { client } = await saved.json();
	let source: string | undefined;
	try {
		source = sql(`insert into source (household_id, profile_id, kind, label, enabled, connector_client_id)
			select household_id, id, 'smart', '${label}', false, '${client.id}' from profile where slug = 'alex' returning id`);
		sql(`insert into source_item (source_id, external_id) values ('${source}', 'previous-import')`);
		await page.goto('/connections?lang=en');
		const card = page.getByRole('article', { name: label });
		await expect(card.getByRole('button', { name: 'Reconnect' })).toBeVisible();
		expect((await page.request.delete('/api/connectors/clients/' + client.id, { headers })).status()).toBe(200);
		await page.reload();
		await expect(card).toContainText('This client was deleted. Add a new connection to connect again.');
		await expect(card.getByRole('button', { name: 'Reconnect' })).toHaveCount(0);
		await card.getByRole('button', { name: 'Hide connection' }).click();
		await expect(card).toHaveCount(0);
		// the cards come with the health rows, after the heading: check once the server's rows are shown
		const rows = page.waitForResponse((r) => new URL(r.url()).pathname === '/api/inboxes/health' && r.request().method() === 'GET');
		await page.reload();
		expect((await rows).ok()).toBe(true);
		await expect(page.getByText('Loading…')).toHaveCount(0);
		await expect(card).toHaveCount(0);
		expect(sql(`select count(*) from source_item where source_id = '${source}' and external_id = 'previous-import'`)).toBe('1');
	} finally {
		if (source) sql(`delete from source where id = '${source}'`);
		sql(`delete from connector_client where id = '${client.id}'`);
	}
});

/** A directory as /api/brands answers it, with one feed per vendor file; healow's copy in only when `healow`. */
function dir(healow: boolean, others = 0, healowRanOut = false) {
	const feed = (vendor: string, entries: number, stale = false) => ({ vendor, entries, stale, fetched_at: entries ? '2026-01-02T03:04:05Z' : null });
	const feeds = [feed('epic', others), feed('healow', healow ? 3 : 0, healowRanOut), feed('meditech', others), feed('oracle', others)];
	return { source_id: '00000000-0000-4000-8000-000000000001', enabled: true, last_run_at: null, feeds, stale: healowRanOut, ready: feeds.some((f) => f.entries > 0) };
}

test('a search retries a failed directory open and waits for a ready directory before reporting no match', async ({ page }) => {
	let opens = 0;
	let ready = false;
	const vendors: (string | null)[] = [];
	await page.route('**/api/brands*', (route) => {
		if (route.request().method() === 'POST') {
			if (++opens === 1) return route.fulfill({ status: 503, json: { detail: { code: 'unavailable' } } });
			return route.fulfill({ json: { created: false, directory: dir(ready) } });
		}
		vendors.push(new URL(route.request().url()).searchParams.get('vendor'));
		return route.fulfill({ json: { directory: dir(ready), results: [] } });
	});
	await page.goto('/connections/add?lang=en');
	await page.locator('label[data-vendor="healow"]').click();
	await expect(page.getByRole('alert')).toBeVisible();
	await page.getByLabel('Hospital or clinic name').fill('North');
	const search = page.getByRole('button', { name: 'Search', exact: true });
	const noMatch = page.getByText('No facility of this vendor matches that name.');
	await search.click();
	await expect(search).toBeEnabled();
	expect(opens).toBe(2);
	expect(vendors).toEqual(['healow']);
	await expect(page.getByRole('alert')).toHaveCount(0);
	await expect(page.getByText('The directory is being fetched', { exact: false })).toBeVisible();
	await expect(noMatch).toHaveCount(0);
	ready = true;
	await search.click();
	await expect(noMatch).toBeVisible();
	expect(opens).toBe(2);
});

test("a vendor's search reads its own copy: another vendor's copy in never makes it report no match", async ({ page }) => {
	let state: 'loading' | 'none' | 'ready' = 'loading';
	const answer = () => dir(state === 'ready', 900, state === 'none');
	await page.route('**/api/brands*', (route) =>
		route.request().method() === 'POST'
			? route.fulfill({ json: { created: false, directory: answer() } })
			: route.fulfill({ json: { directory: answer(), results: [] } })
	);
	await page.goto('/connections/add?lang=en');
	await page.locator('label[data-vendor="healow"]').click();
	await page.getByLabel('Hospital or clinic name').fill('North');
	const search = page.getByRole('button', { name: 'Search', exact: true });
	const noMatch = page.getByText('No facility of this vendor matches that name.');
	// epic's copy is in (the directory reads ready), healow's is still loading
	await search.click();
	await expect(search).toBeEnabled();
	await expect(page.getByText('The directory is being fetched', { exact: false })).toBeVisible();
	await expect(noMatch).toHaveCount(0);
	// the run ended without healow's file: say so, and point to typing the address
	state = 'none';
	await search.click();
	await expect(page.getByText("This vendor's directory file could not be fetched.", { exact: false })).toBeVisible();
	await expect(noMatch).toHaveCount(0);
	state = 'ready';
	await search.click();
	await expect(noMatch).toBeVisible();
});

test('overlapping vendor picks share one directory open, so a later failure cannot leave an error', async ({ page }) => {
	let opens = 0;
	let release: () => void = () => {};
	const held = new Promise<void>((r) => (release = r));
	await page.route('**/api/brands*', async (route) => {
		if (route.request().method() !== 'POST') return route.fulfill({ json: { directory: dir(true), results: [] } });
		// the first open answers late and opens the directory; a second open (if one were sent) fails
		if (++opens === 1) {
			await held;
			return route.fulfill({ json: { created: true, directory: dir(true) } });
		}
		return route.fulfill({ status: 503, json: { detail: { code: 'unavailable' } } });
	});
	await page.goto('/connections/add?lang=en');
	await page.locator('label[data-vendor="healow"]').click();
	await page.locator('label[data-vendor="epic"]').click();
	await page.waitForTimeout(300);
	release();
	await expect(page.getByLabel('Hospital or clinic name')).toBeVisible();
	await expect.poll(() => opens).toBe(1);
	await page.waitForTimeout(300);
	expect(opens).toBe(1);
	await expect(page.getByRole('alert')).toHaveCount(0);
});
