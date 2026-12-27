// #647: the accept and the edit of a result whose date reads two ways lead to the question first.
import { expect, test } from '@playwright/test';
import { Buffer } from 'node:buffer';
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
		const before = sql(`select jsonb_build_object('flags', flags, 'collected', collected_at, 'reported', reported_at) from document where id = '${doc}'`).replaceAll("'", "''");
		sql(`update document set flags = flags || jsonb_build_object('date_order', '${order}'::jsonb) where id = '${doc}'`);
		const id = sql(`insert into review_item (kind, household_id, profile_id, document_id, payload, reasons, row_conf)
			select 'candidate_row', p.household_id, p.id, d.id,
			jsonb_build_object('page_no', 1, 'observation', jsonb_build_object(
				'profile_id', p.id, 'printed_name', 'Synthetic date E2E', 'printed_value', '83',
				'printed_unit', 'mg/dL', 'value_num', '83', 'alias_group', 'synthetic_date_e2e',
				'effective_at', '2025-03-11T00:00:00+00:00', 'document_id', d.id,
				'derivation_version', 'test'),
				'src', jsonb_build_object('kind', 'document_region', 'profile_id', p.id, 'document_id', d.id,
				'page_no', 1, 'bbox', '[70, 120, 105, 134]'::jsonb),
				'checks', '[{"name":"dates","ok":false,"reason":"date_invalid"}]'::jsonb),
			array['date_invalid'], 1 from document d join profile p on p.id = d.profile_id
			where d.id = '${doc}' returning id`);
		try {
			await page.goto(`/import-review?profile=alex&item=${id}&lang=${lang}`);
			const row = page.locator(`[data-row="${id}"]`);
			await expect(row).toBeVisible();
			const question = page.locator('#dorder');
			const accept = row.getByRole('button', { name: `${lang === 'en' ? 'Accept' : 'Aceptar'} Synthetic date E2E` });
			const edit = row.getByRole('button', { name: lang === 'en' ? 'Edit' : 'Editar', exact: true });
			const value = row.getByRole('textbox', { name: lang === 'en' ? 'Value' : 'Valor', exact: true });
			for (const button of [accept, edit]) {
				await button.click();
				await expect(question).toBeFocused();
				await expect(question).toBeInViewport();
				await expect(value).toHaveCount(0);
			}
			expect(sql(`select status from review_item where id = '${id}'`)).toBe('open');

			// the answer dates the row, and it can be corrected then
			const monthFirst = question.getByRole('button', { name: lang === 'en' ? 'Month first' : 'Mes primero' });
			const stored = () => sql(`select status || ' ' || left(payload #>> '{observation,effective_at}', 10) from review_item where id = '${id}'`);
			await monthFirst.click();
			await expect.poll(stored).toBe('open 2025-11-03');
			await expect(async () => {
				await edit.click();
				await expect(value).toBeVisible({ timeout: 500 });
			}).toPass();

			// a row that came back on the other day, after a later page left only one clear date
			const read = `{"birth": null, "collected": "2025-11-03", "reported": null}`;
			sql(`update document set flags = jsonb_set(flags, '{date_order}', flags->'date_order' || '{"unclear": false,
				"printed": ${read}, "readings": {"day_first": ${read}, "month_first": ${read}}}'::jsonb) where id = '${doc}'`);
			sql(`update review_item set payload = jsonb_set(jsonb_set(payload, '{observation,effective_at}',
				'"2025-03-11T00:00:00+00:00"'), '{checks}', '[{"name":"dates","ok":false,"reason":"date_invalid"}]')
				where id = '${id}'`);
			await page.reload();
			await expect(question).toBeVisible();
			await accept.click();
			await expect(question).toBeFocused();
			await monthFirst.click();
			await expect.poll(stored).toBe('open 2025-11-03');
		} finally {
			sql(`delete from review_item where id = '${id}'`);
			sql(`update document d set flags = b.v->'flags', collected_at = (b.v->>'collected')::timestamptz,
				reported_at = (b.v->>'reported')::timestamptz from (select '${before}'::jsonb as v) b where d.id = '${doc}'`);
		}
	});
}

const docId = '19c7430c-bb62-429e-b311-92286a9ca5f1';
const itemId = '19c7430c-bb62-429e-b311-92286a9ca5f2';
const report = {
	id: docId, filename: 'Synthetic date order.pdf', status: 'active', doc_type: 'lab_report', mime: 'application/pdf',
	flags: { date_order: JSON.parse(order) }, pages: 0, pages_info: [], open_review: 1
};
const item = {
	id: itemId, document_id: docId, kind: 'candidate_row', status: 'open', seen: 'v1:card', reasons: ['date_invalid'], row_conf: 1,
	payload: {
		observation: {
			printed_name: 'Synthetic glucose', printed_value: '92', printed_unit: 'mg/dL', value_num: '92',
			unit_ucum: 'mg/dL', alias_group: 'glucose', effective_at: '2025-03-11T00:00:00+00:00'
		},
		checks: [{ name: 'dates', ok: false, reason: 'date_invalid' }]
	}
};

test('a row takes no decision until the page knows whether its date waits', async ({ page }) => {
	let release!: () => void;
	const held = new Promise<void>((resolve) => { release = resolve; });
	await page.route(`**/api/documents/${docId}`, async (route) => {
		await held;
		await route.fulfill({ json: report });
	});
	await page.route('**/api/review?**', (route) => route.fulfill({ json: { items: [item], open: 1 } }));
	await page.goto(`/import-review?profile=alex&lang=en&doc=${docId}`);
	const row = page.locator(`[data-row="${itemId}"]`);
	const accept = row.getByRole('button', { name: 'Accept Synthetic glucose' });
	const edit = row.getByRole('button', { name: 'Edit', exact: true });
	try {
		await expect(accept).toBeDisabled();
		await expect(edit).toBeDisabled();
	} finally {
		release();
	}
	await expect(edit).toBeEnabled();
	await edit.click();
	await expect(page.locator('#dorder')).toBeFocused();
	await expect(row.getByRole('textbox', { name: 'Value', exact: true })).toHaveCount(0);
});

test('a changed value takes no accept until its open report is loaded', async ({ page }) => {
	// its own date check passed, so only the report can say that the date waits
	const amended = {
		...item, kind: 'amended_report', reasons: ['amended_value'],
		payload: { ...item.payload, checks: [{ name: 'dates', ok: true }], old_printed_value: '90', old_effective_date: '2025-03-11' }
	};
	let waiting: object = amended;
	let release!: () => void;
	const held = new Promise<void>((resolve) => { release = resolve; });
	await page.route(`**/api/documents/${docId}`, async (route) => {
		await held;
		await route.fulfill({ json: { ...report, flags: {} } });
	});
	await page.route('**/api/review?**', (route) => route.fulfill({ json: { items: [waiting], open: 1 } }));
	await page.goto(`/import-review?profile=alex&lang=en&doc=${docId}`);
	const accept = page.locator(`[data-row="${itemId}"]`).getByRole('button', { name: 'Accept', exact: true });
	try {
		await expect(accept).toBeDisabled();
	} finally {
		release();
	}
	await expect(accept).toBeEnabled();

	// a value without a report waits for none, also when no report is open
	waiting = { ...amended, document_id: null };
	await page.goto('/import-review?profile=alex&lang=en');
	await expect(accept).toBeEnabled();
});

test('a refusal that the page did not expect stays until the question is answered', async ({ page }) => {
	let release!: () => void;
	const held = new Promise<void>((resolve) => { release = resolve; });
	let refused = false;
	let answered = false;
	const sent: { kind?: string; day?: string }[] = [];
	// the page read the document before its dates were found to read two ways
	await page.route(`**/api/documents/${docId}`, async (route) => {
		if (!refused) return route.fulfill({ json: { ...report, flags: {} } });
		await held;
		const flag = report.flags.date_order;
		return route.fulfill({ json: { ...report, flags: { date_order: answered ? { ...flag, chosen: 'month_first', read_as: 'month_first' } : flag } } });
	});
	const dated = { ...item, payload: { ...item.payload, observation: { ...item.payload.observation, effective_at: '2025-11-03T00:00:00+00:00' } } };
	await page.route('**/api/review?**', (route) => route.fulfill({ json: { items: [answered ? dated : item], open: 1 } }));
	await page.route(`**/api/review/${itemId}/accept`, (route) => {
		refused = true;
		sent.push(route.request().postDataJSON());
		return route.fulfill({ status: 409, json: { detail: { code: 'date_order_unanswered', message: 'refused' } } });
	});
	await page.route('**/api/review/date-order', (route) => {
		answered = true;
		return route.fulfill({ json: {} });
	});
	await page.goto(`/import-review?profile=alex&lang=en&doc=${docId}`);
	const row = page.locator(`[data-row="${itemId}"]`);
	const question = page.locator('#dorder');
	const accept = row.getByRole('button', { name: 'Accept Synthetic glucose' });
	const refusal = row.getByText('Choose the date order of the report first.');
	try {
		// the list is read again after the refusal, and the document is not yet
		const listed = page.waitForResponse((response) => refused && response.url().includes('/api/review?'));
		await accept.click();
		await listed;
		await expect(refusal).toBeVisible();
		await expect(question).toHaveCount(0);
	} finally {
		release();
	}
	await expect(question).toBeVisible();
	await expect(refusal).toBeVisible();
	// the accept says what the page showed
	expect(sent.map((body) => [body.kind, body.day])).toEqual([['candidate_row', '2025-03-11']]);
	await question.getByRole('button', { name: 'Month first' }).click();
	await expect(refusal).toHaveCount(0);
});

test('a row that changed after the page showed it is not stored, and the page says so', async ({ page }) => {
	let changed = false;
	let reads = 0;
	await page.route(`**/api/documents/${docId}`, (route) => {
		if (changed) reads++;
		return route.fulfill({ json: { ...report, flags: {} } });
	});
	// a report that the list names is read again only because of the refusal
	await page.route('**/api/profiles/alex/documents**', (route) => route.fulfill({ json: { items: [{ ...report, flags: {} }] } }));
	// somebody answered the date order again: the row now replaces a stored result, so it leaves the rows of the report
	await page.route('**/api/review?**', (route) => route.fulfill({ json: { items: changed ? [] : [item], open: changed ? 0 : 1 } }));
	await page.route(`**/api/review/${itemId}/accept`, (route) => {
		changed = true;
		return route.fulfill({ status: 409, json: { detail: { code: 'review_item_changed', message: 'refused' } } });
	});
	await page.goto(`/import-review?profile=alex&lang=en&doc=${docId}`);
	const row = page.locator(`[data-row="${itemId}"]`);
	await row.getByRole('button', { name: 'Accept Synthetic glucose' }).click();
	await expect(row).toHaveCount(0);
	await expect(page.getByText('This result changed after the page showed it')).toBeVisible();
	await expect.poll(() => reads).toBe(1);
});

test('a correction stays open when the row changed and is still in the list', async ({ page }) => {
	let reads = 0;
	let refused = false;
	const sent: { edits?: Record<string, unknown> }[] = [];
	await page.route(`**/api/documents/${docId}`, (route) => route.fulfill({ json: { ...report, flags: {} } }));
	await page.route('**/api/profiles/alex/documents**', (route) => route.fulfill({ json: { items: [{ ...report, flags: {} }] } }));
	// the answer only gave the row another day, so it stays a row of the report
	const dated = { ...item, payload: { ...item.payload, observation: { ...item.payload.observation, effective_at: '2025-11-03T00:00:00+00:00' } } };
	await page.route('**/api/review?**', (route) => {
		if (refused) reads++;
		return route.fulfill({ json: { items: [refused ? dated : item], open: 1 } });
	});
	await page.route(`**/api/review/${itemId}/accept`, (route) => {
		refused = true;
		sent.push(route.request().postDataJSON());
		return route.fulfill({ status: 409, json: { detail: { code: 'review_item_changed', message: 'refused' } } });
	});
	await page.goto(`/import-review?profile=alex&lang=en&doc=${docId}`);
	const row = page.locator(`[data-row="${itemId}"]`);
	await row.getByRole('button', { name: 'Edit', exact: true }).click();
	const value = row.getByRole('textbox', { name: 'Value', exact: true });
	await value.fill('87.5');
	await row.getByRole('button', { name: 'Save and accept' }).click();
	const said = page.getByText('This result changed after the page showed it');
	await expect(said).toBeVisible();
	await expect.poll(() => reads).toBeGreaterThan(0);
	await expect(value).toHaveValue('87.5');
	// the page says it once
	await expect(said).toHaveCount(1);
	expect(sent.map((body) => body.edits?.value_num)).toEqual(['87.5']);

	// the same for an accept without the form
	await row.getByRole('button', { name: 'Cancel', exact: true }).click();
	const before = reads;
	await row.getByRole('button', { name: 'Accept Synthetic glucose' }).click();
	await expect.poll(() => reads).toBeGreaterThan(before);
	expect(sent).toHaveLength(2);
	await expect(said).toHaveCount(1);
});

test('an archive row that the page did not load brings up the question until an answer is saved', async ({ page, request }) => {
	const me = await (await request.get('/api/me')).json();
	const profile = me.profiles.find((p: { slug: string }) => p.slug === 'alex');
	// the order was chosen, and a page read later left one clear date: nothing asks unless a row waits
	const read = { birth: null, collected: '2025-11-03', reported: null };
	const flag = { ...report.flags.date_order, unclear: false, read_as: 'month_first', chosen: 'month_first', printed: read, readings: { day_first: read, month_first: read } };
	// the queue is full of older rows of another document, so the row of this one is not in it
	const older = Array.from({ length: 100 }, (_, n) => ({
		...item, id: `19c7430c-bb62-429e-b311-${String(n).padStart(12, '0')}`, document_id: '19c7430c-bb62-429e-b311-92286a9ca5f3'
	}));
	let answers = 0;
	let saved = false;
	await page.route(`**/api/documents/${docId}`, (route) => route.fulfill({ json: { ...report, profile_id: profile.id, flags: { date_order: flag, archive_source: true } } }));
	await page.route('**/api/review?**', (route) => route.fulfill({ json: { items: older, open: 101 } }));
	await page.route('**/api/review/date-order', (route) => {
		answers += 1;
		return answers === 1 ? route.fulfill({ status: 500, json: { detail: 'not saved' } }) : route.fulfill({ json: {} });
	});
	await page.route(`**/api/documents/${docId}/archive`, (route) => {
		if (route.request().method() === 'POST') {
			if (answers < 2) return route.fulfill({ status: 409, json: { detail: { code: 'date_order_unanswered', message: 'refused' } } });
			saved = true;
			return route.fulfill({ json: { accepted: 1 } });
		}
		return route.fulfill({ json: { version: 'v', facts: {}, rows: saved ? [] : [{
			key: itemId, line: null, kind: 'observation', label: 'Synthetic glucose', value: '92', unit: 'mg/dL',
			date: answers < 2 ? '2025-03-11' : '2025-11-03', detail: null, matches: [], reasons: [], page: 1,
			document_id: docId, outcome: 'unmatched', can_edit: false
		}] } });
	});
	await page.goto(`/import-review?profile=alex&lang=en&doc=${docId}`);
	const section = page.getByRole('region', { name: 'Review archive' });
	const question = page.locator('#dorder');
	const save = section.getByRole('button', { name: 'Save as a new reading' });
	await section.getByRole('button', { name: /Synthetic glucose/ }).click();
	await expect(save).toBeEnabled();
	await expect(question).toHaveCount(0);
	await save.click();
	const monthFirst = question.getByRole('button', { name: 'Month first' });
	await expect(monthFirst).toBeEnabled();

	// an answer that is not saved leaves the question, and the next one closes it
	await monthFirst.click();
	await expect.poll(() => answers).toBe(1);
	await expect(monthFirst).toBeEnabled();
	await monthFirst.click();
	await expect(question).toHaveCount(0);
	await expect(section.getByText(/2025-11-03/)).toBeVisible();
	await save.click();
	await expect.poll(() => saved).toBe(true);
	await expect(question).toHaveCount(0);
});

test('an open archive correction stays on screen when the answer changes what the row matches', async ({ page, request }) => {
	const me = await (await request.get('/api/me')).json();
	const profile = me.profiles.find((p: { slug: string }) => p.slug === 'alex');
	// the date check of the row passed, so it does not wait and its correction opens before the answer
	const archived = { ...item, payload: { ...item.payload, archive_pdf: true, checks: [{ name: 'dates', ok: true }] } };
	let answered = false;
	await page.route(`**/api/documents/${docId}`, (route) => route.fulfill({ json: { ...report, profile_id: profile.id, flags: { ...report.flags, archive_source: true } } }));
	await page.route('**/api/review?**', (route) => route.fulfill({ json: { items: [archived], open: 1 } }));
	await page.route(`**/api/review/${itemId}`, (route) => route.fulfill({ json: archived }));
	await page.route('**/api/review/date-order', (route) => {
		expect(route.request().postDataJSON()).toEqual({ document_id: docId, order: 'month_first' });
		answered = true;
		return route.fulfill({ json: {} });
	});
	await page.route(`**/api/documents/${docId}/archive`, (route) =>
		route.fulfill({ json: { version: answered ? 'after' : 'before', facts: {}, rows: [{
			key: itemId, line: null, kind: 'observation', label: 'Synthetic glucose', value: '92', unit: 'mg/dL',
			date: answered ? '2025-11-03' : '2025-03-11', detail: null, matches: [], reasons: [], page: 1,
			document_id: docId, outcome: answered ? 'unmatched' : 'conflict', can_edit: !answered
		}] } }));
	await page.goto(`/import-review?profile=alex&lang=en&doc=${docId}`);
	const section = page.getByRole('region', { name: 'Review archive' });
	await section.getByRole('button', { name: /Synthetic glucose/ }).click();
	await section.getByRole('button', { name: 'Edit', exact: true }).click();
	const value = section.getByRole('textbox', { name: 'Value', exact: true });
	await value.fill('94');
	await page.locator('#dorder').getByRole('button', { name: 'Month first' }).click();
	await expect(section.getByText(/2025-11-03/)).toBeVisible();
	await expect(value).toHaveValue('94');
	await expect(section.getByRole('button', { name: 'Save and accept' })).toBeDisabled();
	await expect(section.getByText(/this correction cannot be saved/)).toBeVisible();
	await section.getByRole('button', { name: 'Cancel', exact: true }).click();
	await expect(section.getByRole('button', { name: 'Save as a new reading' })).toBeEnabled();
});

test('a changed value shows both values and waits for the date order of its report', async ({ page }) => {
	const amended = {
		...item, kind: 'amended_report', reasons: ['amended_value', 'date_invalid'],
		payload: {
			...item.payload, observation: { ...item.payload.observation, printed_value: '99' },
			old_printed_value: '92', old_printed_unit: 'mg/dL', old_effective_date: '2025-03-11'
		}
	};
	// the reading is written in another way, so the page shows when it has the row as the answer left it
	const settled = { ...amended, payload: { ...amended.payload, checks: [{ name: 'dates', ok: true }], observation: { ...amended.payload.observation, printed_value: '99.0' } } };
	const other = { ...item, id: '19c7430c-bb62-429e-b311-92286a9ca5f4', document_id: '19c7430c-bb62-429e-b311-92286a9ca5f3' };
	let answered = false;
	const decisions: string[] = [];
	await page.route('**/api/documents/19c7430c-*', (route) => {
		const id = new URL(route.request().url()).pathname.split('/').pop();
		if (id !== docId) return route.fulfill({ json: { ...report, id, flags: {} } });
		const flag = report.flags.date_order;
		return route.fulfill({ json: { ...report, flags: { date_order: answered ? { ...flag, chosen: 'day_first' } : flag } } });
	});
	await page.route('**/api/review?**', (route) => {
		const waits = decisions.length ? [] : [answered ? settled : amended];
		return route.fulfill({ json: { items: [...waits, other], open: waits.length + 1 } });
	});
	await page.route('**/api/review/date-order', (route) => {
		answered = true;
		return route.fulfill({ json: {} });
	});
	for (const decision of ['accept', 'reject']) {
		await page.route(`**/api/review/${itemId}/${decision}`, (route) => {
			decisions.push(decision);
			return route.fulfill({ json: { id: itemId } });
		});
	}
	const row = page.locator(`[data-row="${itemId}"]`);
	const accept = row.getByRole('button', { name: 'Accept', exact: true });
	const elsewhere = `/import-review?profile=alex&lang=en&doc=${other.document_id}`;

	// from another document: both values, and the way to the question instead of an accept
	await page.goto(elsewhere);
	await expect(row.getByText('Synthetic glucose')).toBeVisible();
	await expect(row.getByText(/^Current · 92 mg\/dL · .*11/)).toBeVisible();
	await expect(row.getByText(/^99 mg\/dL · .*11/)).toBeVisible();
	await expect(accept).toHaveCount(0);
	await expect(row.getByRole('button', { name: 'Dismiss' })).toHaveCount(0);
	await row.getByRole('link', { name: 'Open', exact: true }).click();

	// in its own document the accept leads to the question, and saves after the answer
	const question = page.locator('#dorder');
	await expect(question).toBeVisible();
	await expect(page.getByText('Every row of this document is reviewed')).toHaveCount(0);
	await accept.click();
	await expect(question).toBeFocused();
	expect(decisions).toEqual([]);
	await question.getByRole('button', { name: 'Day first' }).click();
	await expect(row.getByText(/^99\.0 mg\/dL/)).toBeVisible();
	expect(decisions).toEqual([]);
	await accept.click();
	await expect(row).toHaveCount(0);
	expect(decisions).toEqual(['accept']);

	// a reject needs no answer
	decisions.length = 0;
	answered = false;
	await page.goto(elsewhere);
	await row.getByRole('button', { name: 'Reject', exact: true }).click();
	await expect.poll(() => decisions).toEqual(['reject']);
	await expect(row).toHaveCount(0);
});

for (const [lang, value, note] of [
	['en', 'Current · 89.5 mg/dL', 'Corrected by hand: the earlier report prints another value.'],
	['es', 'Actual · 89,5 mg/dL', 'Corregido a mano: el informe anterior muestra otro valor.']
] as const) {
	test(`a changed value shows the stored value and says when a person corrected it, in ${lang}`, async ({ page }) => {
		const card = (id: string, corrected: boolean) => ({
			...item, id, kind: 'amended_report', reasons: ['amended_value'],
			payload: {
				...item.payload, observation: { ...item.payload.observation, printed_value: '99', value_num: '99' },
				checks: [{ name: 'dates', ok: true }], old_printed_value: '92', old_printed_unit: 'mg/dL',
				old_effective_date: '2025-03-11', old_corrected: corrected,
				old_value: { printed_value: '92', printed_unit: 'mg/dL', value_num: corrected ? 89.5 : 92, value_cmp: null, value_text: null, unit_ucum: 'mg/dL' }
			}
		});
		const plain = '19c7430c-bb62-429e-b311-92286a9ca5f4';
		await page.route('**/api/documents/19c7430c-*', (route) => route.fulfill({ json: { ...report, flags: {} } }));
		await page.route('**/api/review?**', (route) => route.fulfill({ json: { items: [card(itemId, true), card(plain, false)], open: 2 } }));
		await page.goto(`/import-review?profile=alex&lang=${lang}&doc=${docId}`);
		const row = page.locator(`[data-row="${itemId}"]`);
		await expect(row.getByText('Synthetic glucose', { exact: true })).toBeVisible();
		await expect(row.getByText(value)).toBeVisible();
		await expect(row.getByText(note)).toBeVisible();
		await expect(row.getByText(/^99 mg\/dL/)).toBeVisible();
		await expect(row.getByText(/92 mg/)).toHaveCount(0);
		const other = page.locator(`[data-row="${plain}"]`);
		await expect(other.getByText(/92 mg\/dL/)).toBeVisible();
		await expect(other.getByText(note)).toHaveCount(0);
	});
}

for (const [lang, accept, why] of [
	['en', 'Accept', 'The saved result has changed since this card was made, so nothing was stored. Look at the saved result first. If the value on this card is right, reject the card and correct the saved result by hand.'],
	['es', 'Aceptar', 'El resultado guardado ha cambiado desde que se creó esta tarjeta, así que no se ha guardado nada. Mira primero el resultado guardado. Si el valor de esta tarjeta es el correcto, rechaza la tarjeta y corrige a mano el resultado guardado.']
] as const) {
	test(`a changed value whose earlier result changed meanwhile says what to do, in ${lang}`, async ({ page }) => {
		const amended = {
			...item, kind: 'amended_report', reasons: ['amended_value'],
			payload: { ...item.payload, checks: [{ name: 'dates', ok: true }], old_printed_value: '90', old_effective_date: '2025-03-11' }
		};
		await page.route('**/api/documents/19c7430c-*', (route) => route.fulfill({ json: { ...report, flags: {} } }));
		await page.route('**/api/review?**', (route) => route.fulfill({ json: { items: [amended], open: 1 } }));
		await page.route(`**/api/review/${itemId}/accept`, (route) =>
			route.fulfill({ status: 409, json: { detail: { code: 'earlier_result_changed', message: 'Raw server words.' } } }));
		await page.goto(`/import-review?profile=alex&lang=${lang}&doc=${docId}`);
		const row = page.locator(`[data-row="${itemId}"]`);
		await row.getByRole('button', { name: accept, exact: true }).click();
		await expect(page.getByText(why)).toBeVisible();
		await expect(row).toBeVisible();
	});
}

for (const [lang, accept, why] of [
	['en', 'Accept', 'A person corrected the saved entry, so nothing was stored. To keep the correction, reject this row. To store this row instead, withdraw the corrected entry first, then accept the row.'],
	['es', 'Aceptar', 'Una persona corrigió la entrada guardada, así que no se ha guardado nada. Para conservar la corrección, rechaza esta fila. Para guardar esta fila en su lugar, retira primero la entrada corregida y después acepta la fila.']
] as const) {
	test(`a row that would replace a correction by a person says what to do, in ${lang}`, async ({ page }) => {
		const plain = { ...item, reasons: [], payload: { ...item.payload, checks: [{ name: 'dates', ok: true }] } };
		await page.route('**/api/documents/19c7430c-*', (route) => route.fulfill({ json: { ...report, flags: {} } }));
		await page.route('**/api/review?**', (route) => route.fulfill({ json: { items: [plain], open: 1 } }));
		await page.route(`**/api/review/${itemId}/accept`, (route) =>
			route.fulfill({ status: 409, json: { detail: { code: 'corrected_by_person', message: 'Raw server words.' } } }));
		await page.goto(`/import-review?profile=alex&lang=${lang}&doc=${docId}`);
		const row = page.locator(`[data-row="${itemId}"]`);
		await row.getByRole('button', { name: `${accept} Synthetic glucose` }).click();
		await expect(page.getByText(why)).toBeVisible();
		await expect(row).toBeVisible();
	});
}

test('a refused accept of a changed value opens the question of its own document', async ({ page }) => {
	// its date check passed, so the page learns from the refusal that the date waits
	const amended = {
		...item, kind: 'amended_report', reasons: ['amended_value'],
		payload: { ...item.payload, checks: [{ name: 'dates', ok: true }], old_printed_value: '90', old_effective_date: '2025-03-11' }
	};
	const otherDoc = '19c7430c-bb62-429e-b311-92286a9ca5f3';
	await page.route('**/api/documents/19c7430c-*', (route) => {
		const id = new URL(route.request().url()).pathname.split('/').pop();
		return route.fulfill({ json: id === docId ? report : { ...report, id, flags: {} } });
	});
	await page.route('**/api/review?**', (route) => route.fulfill({ json: { items: [amended], open: 1 } }));
	await page.route(`**/api/review/${itemId}/accept`, (route) =>
		route.fulfill({ status: 409, json: { detail: { code: 'date_order_unanswered', message: 'Choose the date order first.' } } }));
	await page.goto(`/import-review?profile=alex&lang=en&doc=${otherDoc}`);
	await page.locator(`[data-row="${itemId}"]`).getByRole('button', { name: 'Accept', exact: true }).click();
	await expect(page).toHaveURL(new RegExp(`doc=${docId}`));
	await expect(page.locator('#dorder')).toBeVisible();
});

for (const way of ['another page', 'another page and back', 'another report', 'another report and back'] as const) {
	test(`a refusal that comes late leaves the person where they went: ${way}`, async ({ page }) => {
		const amended = {
			...item, kind: 'amended_report', reasons: ['amended_value'],
			payload: { ...item.payload, checks: [{ name: 'dates', ok: true }], old_printed_value: '90', old_effective_date: '2025-03-11' }
		};
		const [from, third] = ['19c7430c-bb62-429e-b311-92286a9ca5f3', '19c7430c-bb62-429e-b311-92286a9ca5f5'];
		const rows = [from, third].map((document_id, n) => ({ ...item, id: `19c7430c-bb62-429e-b311-92286a9ca5a${n}`, document_id }));
		const reports = [docId, from, third].map((id) => ({ ...report, id, flags: id === docId ? report.flags : {} }));
		await page.route('**/api/documents/19c7430c-*', (route) => {
			const id = new URL(route.request().url()).pathname.split('/').pop();
			return route.fulfill({ json: reports.find((r) => r.id === id) });
		});
		await page.route('**/api/profiles/alex/documents**', (route) => route.fulfill({ json: { items: reports } }));
		await page.route('**/api/review?**', (route) => route.fulfill({ json: { items: [amended, ...rows], open: 3 } }));
		let release!: () => void;
		const held = new Promise<void>((resolve) => { release = resolve; });
		let asked = false;
		await page.route(`**/api/review/${itemId}/accept`, async (route) => {
			asked = true;
			await held;
			await route.fulfill({ status: 409, json: { detail: { code: 'date_order_unanswered', message: 'Choose the date order first.' } } });
		});
		await page.goto(`/import-review?profile=alex&lang=en&doc=${from}`);
		await page.locator(`[data-row="${itemId}"]`).getByRole('button', { name: 'Accept', exact: true }).click();
		await expect.poll(() => asked).toBe(true);
		if (way.startsWith('another report')) {
			await page.getByRole('combobox', { name: 'Document', exact: true }).selectOption(third);
			await expect(page).toHaveURL(new RegExp(`doc=${third}`));
			if (way === 'another report and back') await page.goBack();
		} else {
			await page.locator('a.av[href="/settings"]').click();
			await expect(page).toHaveURL(/\/settings$/);
			if (way === 'another page and back') await page.goBack();
		}
		const there = way === 'another page' ? /\/settings$/ : new RegExp(`doc=${way === 'another report' ? third : from}`);
		await expect(page).toHaveURL(there);
		if (way !== 'another page') await expect(page.locator(`[data-row="${itemId}"]`)).toBeVisible();
		// the page reads the counts again once it has dealt with the refusal
		const dealt = page.waitForRequest('**/api/me');
		release();
		await dealt;
		await page.evaluate(() => new Promise((resolve) => setTimeout(resolve, 500)));
		await expect(page).toHaveURL(there);
		await expect(page.locator('.p2err[role="alert"]')).toHaveCount(0);
	});
}

for (const [document, link] of [[null, 0], [docId, 1]] as const) {
	test(`a changed value ${document ? 'with a report links to it' : 'without a report has no link'}`, async ({ page }) => {
		const amended = {
			...item, document_id: document, kind: 'amended_report', reasons: ['amended_value', 'date_invalid'],
			payload: { ...item.payload, old_printed_value: '90', old_effective_date: '2025-03-11' }
		};
		const otherDoc = '19c7430c-bb62-429e-b311-92286a9ca5f3';
		const sent: unknown[] = [];
		await page.route('**/api/documents/19c7430c-*', (route) => {
			const id = new URL(route.request().url()).pathname.split('/').pop();
			return route.fulfill({ json: id === docId ? report : { ...report, id, flags: {} } });
		});
		await page.route('**/api/review?**', (route) => route.fulfill({ json: { items: sent.length ? [] : [amended], open: sent.length ? 0 : 1 } }));
		await page.route(`**/api/review/${itemId}/accept`, (route) => {
			sent.push(route.request().postDataJSON());
			return route.fulfill({ json: { id: itemId } });
		});
		await page.goto(`/import-review?profile=alex&lang=en&doc=${otherDoc}`);
		const row = page.locator(`[data-row="${itemId}"]`);
		const open = row.getByRole('link', { name: 'Open', exact: true });
		await expect(row.getByText('Synthetic glucose')).toBeVisible();
		await expect(open).toHaveCount(link);
		if (document) {
			await expect(open).toHaveAttribute('href', `?doc=${document}`);
			return;
		}
		// no report asks for a date order, so the value can be decided here
		await row.getByRole('button', { name: 'Accept', exact: true }).click();
		await expect.poll(() => sent).toEqual([{ edits: null, kind: 'amended_report', day: '2025-03-11', seen: 'v1:card' }]);
	});
}

test('a changed value shows what else of the earlier result its accept replaces', async ({ page }) => {
	const old_fields = {
		printed_name: 'Synthetic glucose', effective_at: '2025-03-11T08:15:00+00:00', effective_precision: 'exact', effective_offset_minutes: 60,
		printed_ref_range: '70 - 100', ref_low: '70', ref_high: '100', printed_flag: 'H', loinc: null, alias_group: 'glucose', specimen: null, method: null, value_code: null
	};
	const amended = {
		...item, kind: 'amended_report', reasons: ['amended_value'],
		payload: { ...item.payload, effective_precision: 'date', checks: [{ name: 'dates', ok: true }], old_printed_value: '90', old_effective_date: '2025-03-11', old_fields }
	};
	await page.setViewportSize({ width: 375, height: 800 });
	await page.route(`**/api/documents/${docId}`, (route) => route.fulfill({ json: { ...report, flags: {} } }));
	await page.route('**/api/review?**', (route) => route.fulfill({ json: { items: [amended], open: 1 } }));
	await page.goto(`/import-review?profile=alex&lang=en&doc=${docId}`);
	const fields = page.locator(`[data-row="${itemId}"] .mcp-change-fields`);
	await expect(fields.locator('dt')).toHaveText(['Value and unit', 'range', 'Printed flag', 'Time']);
	await expect(fields.locator('dd').nth(1)).toContainText('Current · 70 - 100 (70–100)');
	await expect(fields.locator('dd').nth(1)).toContainText('no range shown');
	await expect(fields.locator('dd').nth(2)).toContainText('Current · H');
	await expect(fields.locator('dd').nth(3)).toContainText('Current · 09:15');
	await expect(fields.locator('dd').nth(3)).toContainText('none');
	expect(await page.evaluate(() => window.document.documentElement.scrollWidth)).toBeLessThanOrEqual(375);
});

test('each selected row is accepted with the day it shows', async ({ page }) => {
	const dated = (id: string, effective_at: string | undefined, seen?: string) => ({
		...item, id, seen, reasons: [], payload: { observation: { ...item.payload.observation, printed_name: id, effective_at }, checks: [] }
	});
	// late in the evening, and written with an offset: the day is the written one, in every time zone
	const rows = [dated('19c7430c-bb62-429e-b311-92286a9ca5b1', '2025-03-11T23:30:00-05:00', 'v1:first'), dated('19c7430c-bb62-429e-b311-92286a9ca5b2', undefined)];
	const sent: unknown[] = [];
	await page.route(`**/api/documents/${docId}`, (route) => route.fulfill({ json: { ...report, flags: {} } }));
	await page.route('**/api/review?**', (route) => route.fulfill({ json: { items: rows.slice(sent.length), open: rows.length - sent.length } }));
	await page.route('**/api/review/*/accept', (route) => {
		sent.push(route.request().postDataJSON());
		return route.fulfill({ json: {} });
	});
	await page.goto(`/import-review?profile=alex&lang=en&doc=${docId}`);
	await page.getByRole('checkbox', { name: 'Select every row' }).check();
	await page.getByRole('button', { name: 'Accept selected (2)' }).click();
	await expect.poll(() => sent).toEqual([
		{ edits: null, kind: 'candidate_row', day: '2025-03-11', seen: 'v1:first' },
		// a card without a token says so, and the server then refuses the accept
		{ edits: null, kind: 'candidate_row', day: null, seen: null }
	]);
});

test('a mixed report: the selected rows wait for the question, and the rows that pass are accepted without the others', async ({ page }) => {
	const named = (id: string, name: string, more: Record<string, unknown>) => ({
		...item, id, ...more, payload: { ...item.payload, observation: { ...item.payload.observation, printed_name: name }, ...(more.payload as object) }
	});
	const waits = named('19c7430c-bb62-429e-b311-92286a9ca5e6', 'Synthetic ferritin', {});
	const passes = named('19c7430c-bb62-429e-b311-92286a9ca5e7', 'Synthetic sodium', { reasons: [], payload: { checks: [{ name: 'dates', ok: true }], date_read_in: 'clear' } });
	const changed = named(itemId, 'Synthetic glucose', {
		kind: 'amended_report', reasons: ['amended_value', 'date_invalid'], payload: { old_printed_value: '90', old_effective_date: '2025-03-11' }
	});
	const single: string[] = [];
	const bulk: { document_id?: string }[] = [];
	await page.route(`**/api/documents/${docId}`, (route) => route.fulfill({ json: report }));
	await page.route('**/api/review?**', (route) => {
		const items = bulk.length ? [waits, changed] : [waits, passes, changed];
		return route.fulfill({ json: { items, open: items.length } });
	});
	await page.route('**/api/review/*/accept', (route) => {
		single.push(new URL(route.request().url()).pathname);
		return route.fulfill({ json: {} });
	});
	await page.route('**/api/review/bulk-accept', (route) => {
		bulk.push(route.request().postDataJSON());
		return route.fulfill({ json: { accepted: [passes.id] } });
	});
	await page.goto(`/import-review?profile=alex&lang=en&doc=${docId}`);
	// the changed value has its own controls: no selection takes it
	await expect(page.getByText('3 need review', { exact: true })).toBeVisible();
	await page.getByRole('checkbox', { name: 'Select every row' }).check();
	await page.getByRole('button', { name: 'Accept selected (2)' }).click();
	await expect(page.locator('#dorder')).toBeFocused();
	expect([single, bulk]).toEqual([[], []]);

	await page.getByRole('button', { name: 'Accept the rows that pass every check (1)' }).click();
	await expect(page.locator(`[data-row="${passes.id}"]`)).toHaveCount(0);
	expect(single).toEqual([]);
	expect(bulk.map((body) => body.document_id)).toEqual([docId]);
	await expect(page.locator(`[data-row="${waits.id}"]`)).toBeVisible();
	await expect(page.locator(`[data-row="${changed.id}"]`).getByText(/^Current · 90/)).toBeVisible();
	await expect(page.getByText('2 need review', { exact: true })).toBeVisible();
});

test('the upload panel counts a changed value that waits for review', async ({ page }) => {
	const amended = {
		...item, kind: 'amended_report', reasons: ['amended_value'],
		payload: { ...item.payload, checks: [{ name: 'dates', ok: true }], old_printed_value: '90', old_effective_date: '2025-03-11' }
	};
	await page.route(`**/api/documents/${docId}`, (route) => route.fulfill({ json: { ...report, flags: {} } }));
	await page.route('**/api/review?**', (route) => route.fulfill({ json: { items: [amended], open: 1 } }));
	await page.route('**/api/imports', (route) =>
		route.fulfill({ json: { items: [{ filename: 'synthetic.pdf', sha256: 'a'.repeat(64), kind: 'pdf', job_id: 647 }] } }));
	await page.route('**/api/jobs?ids=647*', (route) =>
		route.fulfill({ json: { jobs: [{ id: 647, kind: 'import.pdf', state: 'done', document_id: docId, result: {} }] } }));
	await page.goto('/import-review?profile=alex&lang=en');
	const upload = page.getByRole('button', { name: 'Upload', exact: true });
	await expect(page.locator(`[data-row="${itemId}"]`)).toBeVisible();
	if ((await upload.getAttribute('aria-expanded')) !== 'true') await upload.click();
	const panel = page.locator('section.up');
	await panel.locator('input[type=file]').first().setInputFiles({ name: 'synthetic.pdf', mimeType: 'application/pdf', buffer: Buffer.from('%PDF-1.4', 'utf8') });
	await expect(panel.getByRole('link', { name: '1 row to review', exact: true })).toHaveAttribute('href', `?doc=${docId}`);
});
