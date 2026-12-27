// A decision on a review row whose request broke off: the page looks at the server first, says what it
// found and leads back to the row, which takes the decision. Synthetic rows; every answer about them is routed.
import { expect, test, type Page, type Route } from '@playwright/test';

const docId = '7a0c1d52-3b1e-4c58-9a55-0f6f3e6b7a01';
const itemId = '7a0c1d52-3b1e-4c58-9a55-0f6f3e6b7a02';
const name = 'Synthetic glucose';
const typed = '94.137';

const day = '2025-11-03';
interface Row {
	id: string;
	kind: string;
	status: string;
	decided_by: string | null;
	payload: Record<string, unknown> & { observation: Record<string, unknown> };
	[key: string]: unknown;
}

/** The review page with one row, or with `more`. `accepts` holds the body of every accept; `item` is what the server has now. */
async function open(page: Page, onAccept: (route: Route, n: number) => Promise<void>, more: Row[] = []) {
	const me = await (await page.request.get('/api/me')).json();
	const profile = me.profiles.find((p: { slug: string }) => p.slug === 'alex');
	const t = {
		me,
		accepts: [] as unknown[],
		item: {
			id: itemId, document_id: docId, profile_id: profile.id, kind: 'candidate_row', status: 'open', seen: 'v1:card', reasons: [] as string[], row_conf: 1,
			decided_by: null,
			payload: {
				page_no: 1, checks: [],
				observation: { printed_name: name, printed_value: '92', printed_unit: 'mg/dL', value_num: '92', unit_ucum: 'mg/dL', alias_group: 'glucose', effective_at: `${day}T00:00:00+00:00` }
			}
		} as Row,
		more: more.map((r) => ({ document_id: docId, ...r, profile_id: profile.id })) as Row[],
		panel: page.getByTestId('draft'),
		saved: page.getByText('Saved:'),
		toRow: page.getByTestId('draft').getByRole('button', { name: 'Go to the row' }),
		row: page.locator(`[data-row="${itemId}"]`),
		/** The session ended: the list answers 401. */
		ended: false
	};
	await page.route(`**/api/documents/${docId}`, (route) =>
		route.fulfill({ json: { id: docId, profile_id: profile.id, filename: 'Synthetic report.pdf', status: 'active', doc_type: 'lab_report', mime: 'application/pdf', flags: {}, pages: 0, pages_info: [], open_review: 1 } }));
	await page.route('**/api/review?**', (route) => {
		if (t.ended) return route.fulfill(noSession);
		const items = [t.item, ...t.more].filter((i) => i.status === 'open');
		return route.fulfill({ json: { items, open: items.length } });
	});
	await page.route(`**/api/review/${itemId}`, (route) => route.fulfill({ json: t.item }));
	await page.route('**/api/review/*/accept', (route) => {
		t.accepts.push(route.request().postDataJSON());
		return onAccept(route, t.accepts.length);
	});
	await page.goto(`/import-review?profile=alex&lang=en&doc=${docId}`);
	return t;
}
const noSession = { status: 401, json: { detail: { code: 'unauthenticated', message: 'Log in first.' } } };
/** The same row as a value that replaces a stored result of its day. */
const replacing = (item: Row): Row => ({
	...item, kind: 'amended_report',
	payload: { ...item.payload, old_observation_id: '7a0c1d52-3b1e-4c58-9a55-0f6f3e6b7a03', old_printed_value: '88', old_printed_unit: 'mg/dL', old_effective_date: day }
});
type Opened = Awaited<ReturnType<typeof open>>;
async function correct(t: Opened) {
	await t.row.getByRole('button', { name: 'Edit', exact: true }).click();
	await t.row.getByRole('textbox', { name: 'Value', exact: true }).fill(typed);
	await t.row.getByRole('button', { name: 'Save and accept' }).click();
}
/** The server takes the accept of an open row, and refuses a later one. `stored` holds the edits of what it took. */
function done(t: Opened, route: Route, stored: unknown[] = []) {
	const id = route.request().url().split('/').at(-2);
	if ([t.item, ...t.more].some((i) => i.id === id && i.status !== 'open')) return route.fulfill({ status: 409, json: { detail: { code: 'conflict', message: 'refused' } } });
	stored.push(route.request().postDataJSON().edits);
	const taken = (i: Row) => (i.id === id ? { ...i, status: 'accepted', decided_by: t.me.user.id } : i);
	t.item = taken(t.item);
	t.more = t.more.map(taken);
	return route.fulfill({ json: { id, status: 'accepted', result_ids: [] } });
}
const sodium: Row = {
	id: '7a0c1d52-3b1e-4c58-9a55-0f6f3e6b7a04', kind: 'candidate_row', status: 'open', seen: 'v1:sodium', reasons: [], row_conf: 1, decided_by: null,
	payload: { page_no: 1, checks: [], observation: { printed_name: 'Synthetic sodium', printed_value: '140', printed_unit: 'mmol/L', value_num: '140', effective_at: '2025-11-04T00:00:00+00:00' } }
};
const changedRow = { status: 409, json: { detail: { code: 'review_item_changed', message: 'refused' } } };
const body = (kind: string, edits: unknown = { value_num: typed }) => ({ edits, kind, day, seen: 'v1:card' });

test('a row found accepted keeps the correction on screen to compare', async ({ page }) => {
	const t: Opened = await open(page, async (route) => {
		t.item = { ...t.item, status: 'accepted', decided_by: t.me.user.id };
		await route.abort('connectionreset');
	});
	await correct(t);
	await expect(t.panel).toContainText(`“${name}” was accepted from your account.`);
	await expect(t.panel).toContainText('It is not confirmed that your correction was saved with it.');
	await expect(t.panel).toContainText(typed);
	await expect(t.saved).toHaveCount(0);
	await expect(t.panel.getByRole('button')).toHaveText(['Close']);
	await expect(t.row).toHaveCount(0);
	expect(t.accepts).toHaveLength(1);
	await t.panel.getByRole('button', { name: 'Close' }).click();
	await expect(t.panel).toHaveCount(0);
});

test('a correction that was not saved goes back to its row, is stored once, and is kept only in memory', async ({ page }) => {
	const stored: unknown[] = [];
	const t: Opened = await open(page, (route, n) => (n === 1 ? route.abort('connectionreset') : done(t, route, stored)));
	await correct(t);
	await expect(t.panel).toContainText(`Your decision on “${name}” is not saved yet.`);
	await expect(t.panel).toContainText(typed);
	await expect(t.panel.getByRole('button')).toHaveText(['Go to the row', 'Discard']);
	await expect(t.row.getByRole('textbox', { name: 'Value', exact: true })).toHaveCount(0);
	await expect(t.row.getByRole('alert')).toHaveCount(0);
	const kept = await page.evaluate(() => JSON.stringify([{ ...localStorage }, { ...sessionStorage }, history.state, location.href]));
	expect(kept).not.toContain(typed);
	await t.toRow.click();
	await expect(t.row.getByRole('textbox', { name: 'Value', exact: true })).toHaveValue(typed);
	expect(t.accepts).toHaveLength(1);
	await t.row.getByRole('button', { name: 'Save and accept' }).evaluate((b: HTMLElement) => {
		b.click();
		b.click();
	});
	await expect(t.saved).toBeVisible();
	await expect(t.row).toHaveCount(0);
	await expect(t.panel).toHaveCount(0);
	expect(stored).toEqual([{ value_num: typed }]);
	expect(t.accepts).toEqual([body('candidate_row'), body('candidate_row')]);
});

test('the form of a row takes no more input while its request runs', async ({ page }) => {
	let release!: () => void;
	const held = new Promise<void>((resolve) => { release = resolve; });
	const t = await open(page, async (route) => {
		await held;
		await route.abort('connectionreset');
	});
	const value = t.row.getByRole('textbox', { name: 'Value', exact: true });
	await t.row.getByRole('button', { name: 'Edit', exact: true }).click();
	await value.fill(typed);
	await value.press('Enter');
	try {
		await expect.poll(() => t.accepts.length).toBe(1);
		await expect(value).toBeFocused();
		await page.keyboard.type('5');
		await expect(value).toHaveValue(typed);
	} finally {
		release();
	}
	await expect(t.panel).toContainText(`Value: ${typed}`);
});

test('a discarded correction leaves the row as the server has it', async ({ page }) => {
	const t = await open(page, (route) => route.abort('connectionreset'));
	await correct(t);
	await t.panel.getByRole('button', { name: 'Discard' }).click();
	await expect(t.panel).toHaveCount(0);
	await expect(t.row.getByRole('alert')).toHaveCount(0);
	await t.row.getByRole('button', { name: 'Edit', exact: true }).click();
	await expect(t.row.getByRole('textbox', { name: 'Value', exact: true })).toHaveValue('92');
	expect(t.accepts).toHaveLength(1);
});

test('a row that replaces a result by now is decided in Other items, and that ends the draft', async ({ page }) => {
	const t: Opened = await open(page, (route, n) => {
		if (n > 1) return done(t, route);
		t.item = replacing(t.item);
		return route.fulfill(changedRow);
	});
	await correct(t);
	await expect(t.panel).toContainText('This result changed after the page showed it');
	await expect(page.getByText('This result changed after the page showed it')).toHaveCount(1);
	await t.toRow.click();
	await expect(t.row).toBeFocused();
	await expect(t.row).toContainText('Current · 88 mg/dL');
	// it has no form there, so the correction stays to read
	await expect(t.panel).toContainText(`Value: ${typed}`);
	await t.row.getByRole('button', { name: 'Accept', exact: true }).click();
	await expect(t.row).toHaveCount(0);
	await expect(t.panel).toHaveCount(0);
	expect(t.accepts).toEqual([body('candidate_row'), body('amended_report', null)]);
});

test('the accept of a changed value whose request breaks off is looked up too, and a reject ends the draft', async ({ page }) => {
	const t: Opened = await open(page, (route) => route.abort('connectionreset'));
	await page.route('**/api/review/*/reject', (route) => {
		t.item = { ...t.item, status: 'rejected' };
		return route.fulfill({ json: { id: itemId, status: 'rejected' } });
	});
	t.item = replacing(t.item);
	await page.reload();
	await t.row.getByRole('button', { name: 'Accept', exact: true }).click();
	await expect(t.panel).toContainText(`Your decision on “${name}” is not saved yet.`);
	expect(t.accepts).toEqual([body('amended_report', null)]);
	await t.row.getByRole('button', { name: 'Reject', exact: true }).click();
	await expect(t.row).toHaveCount(0);
	await expect(t.panel).toHaveCount(0);
});

test('other rows wait only while the look runs, and their decisions leave the draft', async ({ page }) => {
	const t: Opened = await open(page, (route, n) => (n === 1 ? route.abort('connectionreset') : done(t, route)), [sodium]);
	let release!: () => void;
	const held = new Promise<void>((resolve) => { release = resolve; });
	await page.route(`**/api/review/${itemId}`, async (route) => {
		await held;
		await route.fulfill({ json: t.item });
	});
	await page.getByRole('checkbox', { name: 'Select Synthetic sodium' }).check();
	const selected = page.getByRole('button', { name: 'Accept selected (1)' });
	const waits = [selected, page.getByRole('button', { name: /^Accept the rows that pass every check/ }), page.getByRole('button', { name: 'Accept Synthetic sodium' })];
	try {
		await correct(t);
		await expect(t.panel).toContainText('Checking whether your decision was saved');
		for (const button of waits) await expect(button).toBeDisabled();
	} finally {
		release();
	}
	for (const button of waits) await expect(button).toBeEnabled();
	await selected.click();
	await expect(page.getByRole('button', { name: 'Accept Synthetic sodium' })).toHaveCount(0);
	await expect(t.panel).toContainText(typed);
	expect(t.accepts.slice(1)).toEqual([{ ...body('candidate_row', null), day: '2025-11-04', seen: 'v1:sodium' }]);
});

test('an answer about the dates has the panel look again', async ({ page }) => {
	const t = await open(page, (route) => route.abort('connectionreset'));
	const other = '2025-03-11';
	const dates = (collected: string) => ({ birth: null, collected, reported: null });
	await page.route(`**/api/documents/${docId}`, (route) =>
		route.fulfill({ json: { id: docId, profile_id: t.item.profile_id, filename: 'Synthetic report.pdf', status: 'active', doc_type: 'lab_report', mime: 'application/pdf', pages: 0, pages_info: [], open_review: 1,
			flags: { date_order: { printed: dates('11/03/2025'), short_year: false, read_as: 'month_first', unclear: true, chosen: null, readings: { day_first: dates(other), month_first: dates(day) } } } } }));
	await page.route('**/api/review/date-order', (route) => {
		t.item = { ...t.item, payload: { ...t.item.payload, observation: { ...t.item.payload.observation, effective_at: `${other}T00:00:00+00:00` } } };
		return route.fulfill({ json: {} });
	});
	await page.reload();
	await correct(t);
	await expect(t.panel).toContainText('is not saved yet');
	await page.locator('#dorder').getByRole('button', { name: 'Day first' }).click();
	await expect(t.panel.getByRole('listitem')).toHaveText([`Date: ${day} → ${other}`]);
	expect(t.accepts).toHaveLength(1);
});

test('a row of another report opens its own report', async ({ page }) => {
	const otherDoc = '7a0c1d52-3b1e-4c58-9a55-0f6f3e6b7a05';
	const t: Opened = await open(page, (route) => route.abort('connectionreset'), [{ ...replacing(sodium), document_id: otherDoc }]);
	await page.route(`**/api/documents/${otherDoc}`, (route) =>
		route.fulfill({ json: { id: otherDoc, profile_id: t.item.profile_id, filename: 'Synthetic second report.pdf', status: 'active', doc_type: 'lab_report', mime: 'application/pdf', flags: {}, pages: 0, pages_info: [], open_review: 1 } }));
	await correct(t);
	await expect(t.panel).toContainText('is not saved yet');
	await page.locator(`[data-row="${sodium.id}"]`).getByRole('link', { name: 'Open', exact: true }).click();
	await expect(page).toHaveURL(new RegExp(`doc=${otherDoc}`));
	await t.toRow.click();
	await expect(page).toHaveURL(new RegExp(`doc=${docId}&item=${itemId}`));
	await expect(page.getByRole('button', { name: `Accept ${name}` })).toBeVisible();
	await expect(t.panel).toContainText(typed);
});

test('a return to the page looks the row up again before it shows the correction', async ({ page }) => {
	const t = await open(page, (route) => route.abort('connectionreset'));
	await correct(t);
	await expect(t.panel).toContainText(typed);
	await page.locator('nav.menu a[href="/biomarkers"]').click();
	await expect(t.panel).toHaveCount(0);
	let release!: () => void;
	const held = new Promise<void>((resolve) => { release = resolve; });
	await page.route(`**/api/review/${itemId}`, async (route) => {
		await held;
		await route.fulfill({ json: t.item });
	});
	try {
		await page.goBack();
		await expect(t.panel).toContainText('Checking whether your decision was saved');
		await expect(t.panel).not.toContainText(typed);
		await expect(t.panel).not.toContainText(name);
		await expect(t.panel.getByRole('button')).toHaveCount(0);
	} finally {
		release();
	}
	await expect(t.panel).toContainText(typed);
	expect(t.accepts).toHaveLength(1);
});

test('a look that fails names neither the row nor the correction', async ({ page }) => {
	const t = await open(page, (route) => route.abort('connectionreset'));
	await page.route(`**/api/review/${itemId}`, (route) => route.fulfill({ status: 500, json: { detail: 'synthetic' } }));
	await correct(t);
	await expect(t.panel).toContainText('It is not known whether your decision was saved.');
	await expect(t.panel).not.toContainText(typed);
	await expect(t.panel).not.toContainText(name);
	await expect(t.panel.getByRole('button')).toHaveText(['Check again', 'Discard']);
});

test('an older count that arrives late does not replace a newer one, also after a return to the page', async ({ page }) => {
	const t: Opened = await open(page, (route) => done(t, route), [sodium]);
	await expect(t.row).toBeVisible();
	let release!: () => void;
	const held = new Promise<void>((resolve) => { release = resolve; });
	let asked = 0;
	let old: ReturnType<Route['request']> | undefined;
	let late: ReturnType<Page['waitForResponse']>;
	await page.route('**/api/me', async (route) => {
		const n = ++asked;
		if (n === 1) {
			old = route.request();
			await held;
		}
		await route.fulfill({ json: { ...t.me, review_open: n === 1 ? 71 : 70 } });
	});
	const count = page.locator('a.iconbtn[href="/import-review"] b');
	try {
		await t.row.getByRole('button', { name: `Accept ${name}` }).click();
		await expect.poll(() => asked).toBe(1);
		await page.locator('nav.menu a[href="/biomarkers"]').click();
		// The accepted row also goes when the list is read again. Only the row that still waits shows that the page was
		// left, and a step back before that would leave the app.
		await expect(page.locator(`[data-row="${sodium.id}"]`)).toHaveCount(0);
		await page.goBack();
		await page.getByRole('button', { name: 'Accept Synthetic sodium' }).click();
		await expect(count).toHaveText('70');
		late = page.waitForResponse((r) => r.request() === old);
	} finally {
		release();
	}
	// after the `finally`: a failure above is not hidden by a wait for an answer that no longer comes
	await (await late).finished();
	// one turn of the page after the answer, so that it had its chance to be written
	await page.evaluate(() => new Promise((resolve) => setTimeout(resolve, 50)));
	await expect(count).toHaveText('70');
});

test('the form over a row that changed meanwhile has its values now and the correction', async ({ page }) => {
	const t: Opened = await open(page, async (route, n) => {
		if (n > 1) return done(t, route);
		const observation = { ...t.item.payload.observation, printed_value: '95', value_num: '95', alias_group: 'glucose_fasting', effective_at: '2025-11-05T00:00:00+00:00' };
		t.item = { ...t.item, payload: { ...t.item.payload, observation } };
		await route.abort('connectionreset');
	});
	await correct(t);
	await expect(t.panel).toContainText('the row has changed since you saw it');
	await expect(t.panel.getByRole('listitem')).toHaveText(['Value: 92 → 95', `Date: ${day} → 2025-11-05`, 'Analyte key: glucose → glucose_fasting']);
	await t.toRow.click();
	await expect(t.row.getByRole('textbox', { name: 'Value', exact: true })).toHaveValue(typed);
	await expect(t.row.getByRole('textbox', { name: 'Analyte key', exact: true })).toHaveValue('glucose_fasting');
	expect(t.accepts).toHaveLength(1);
	await t.row.getByRole('button', { name: 'Save and accept' }).click();
	await expect(t.saved).toBeVisible();
	expect(t.accepts.slice(1)).toEqual([{ ...body('candidate_row'), day: '2025-11-05' }]);
});

/** The row with another day and analyte key. */
const moved = (item: Row): Row => ({
	...item, payload: { ...item.payload, observation: { ...item.payload.observation, alias_group: 'glucose_fasting', effective_at: '2025-11-05T00:00:00+00:00' } }
});
const movedLines = [`Date: ${day} → 2025-11-05`, 'Analyte key: glucose → glucose_fasting'];
const valueOf = (t: Opened) => t.row.getByRole('textbox', { name: 'Value', exact: true });

test('a row that changed after the look shows the change before its form opens', async ({ page }) => {
	const t: Opened = await open(page, (route, n) => (n === 1 ? route.abort('connectionreset') : done(t, route)));
	await correct(t);
	await expect(t.panel).toContainText('is not saved yet');
	t.item = moved(t.item);
	await t.toRow.click();
	await expect(t.panel.getByRole('listitem')).toHaveText(movedLines);
	await expect(valueOf(t)).toHaveCount(0);
	await t.toRow.click();
	await expect(valueOf(t)).toHaveValue(typed);
	await t.row.getByRole('button', { name: 'Save and accept' }).click();
	await expect(t.saved).toBeVisible();
	expect(t.accepts.slice(1)).toEqual([{ ...body('candidate_row'), day: '2025-11-05' }]);
});

test('a row that changes under its open form is not sent before the change is shown', async ({ page }) => {
	const t: Opened = await open(page, (route) => done(t, route), [sodium]);
	await t.row.getByRole('button', { name: 'Edit', exact: true }).click();
	await valueOf(t).fill(typed);
	t.item = moved(t.item);
	await page.getByRole('button', { name: 'Accept Synthetic sodium' }).click();
	await expect(t.row).toContainText('glucose_fasting');
	await expect(valueOf(t)).toHaveValue(typed);
	expect(t.accepts).toHaveLength(1);
	await t.row.getByRole('button', { name: 'Save and accept' }).click();
	await expect(t.panel.getByRole('listitem')).toHaveText(movedLines);
	expect(t.accepts).toHaveLength(1);
	await t.toRow.click();
	await t.row.getByRole('button', { name: 'Save and accept' }).click();
	await expect(t.row).toHaveCount(0);
	// only what the person typed is an edit
	expect(t.accepts.slice(1)).toEqual([{ ...body('candidate_row'), day: '2025-11-05' }]);
});

test('the way to the row keeps newer text in an open form', async ({ page }) => {
	const t = await open(page, (route) => route.abort('connectionreset'));
	await correct(t);
	await expect(t.panel).toContainText('is not saved yet');
	await t.row.getByRole('button', { name: 'Edit', exact: true }).click();
	await valueOf(t).fill('95.5');
	await t.toRow.click();
	await expect(valueOf(t)).toBeFocused();
	await expect(valueOf(t)).toHaveValue('95.5');
	// the form is not the panel's: discarding the correction leaves it
	await t.panel.getByRole('button', { name: 'Discard' }).click();
	await expect(t.panel).toHaveCount(0);
	await expect(valueOf(t)).toHaveValue('95.5');
});

test('a discarded correction does not come back in the form, during the way to the row or after it', async ({ page }) => {
	const t = await open(page, (route) => route.abort('connectionreset'));
	await correct(t);
	await t.toRow.click();
	await expect(valueOf(t)).toHaveValue(typed);
	await t.panel.getByRole('button', { name: 'Discard' }).click();
	await expect(valueOf(t)).toHaveCount(0);

	await correct(t);
	await expect(t.panel).toContainText('is not saved yet');
	let release!: () => void;
	const held = new Promise<void>((resolve) => { release = resolve; });
	let asked = 0;
	let late: ReturnType<Page['waitForResponse']>;
	await page.route('**/api/review?**', async (route) => {
		asked++;
		await held;
		await route.fulfill({ json: { items: [t.item], open: 1 } });
	});
	try {
		await t.toRow.click();
		await expect.poll(() => asked).toBe(1);
		await t.panel.getByRole('button', { name: 'Discard' }).click();
		await expect(t.panel).toHaveCount(0);
		late = page.waitForResponse('**/api/review?**');
	} finally {
		release();
	}
	await (await late).finished();
	// one turn of the page after the answer, so that a form had its chance to open
	await page.evaluate(() => new Promise((resolve) => setTimeout(resolve, 50)));
	await expect(valueOf(t)).toHaveCount(0);
	expect(t.accepts).toHaveLength(2);
});

test('a row takes no decision while its new check runs', async ({ page }) => {
	const t: Opened = await open(page, (route) => done(t, route));
	t.item = { ...t.item, payload: { ...t.item.payload, src: { kind: 'fhir_import' } } };
	let release!: () => void;
	const held = new Promise<void>((resolve) => { release = resolve; });
	await page.route(`**/api/review/${itemId}/recheck`, async (route) => {
		await held;
		await route.fulfill({ json: { checks: [], reasons: [], effective_at: day, effective_precision: 'date' } });
	});
	await page.reload();
	await t.row.getByRole('button', { name: 'Edit', exact: true }).click();
	const save = t.row.getByRole('button', { name: 'Save and accept' });
	try {
		await t.row.getByRole('button', { name: 'New check', exact: true }).click();
		await expect(save).toBeDisabled();
		await expect(t.row.getByRole('button', { name: `Accept ${name}` })).toBeDisabled();
	} finally {
		release();
	}
	await expect(save).toBeEnabled();
	expect(t.accepts).toHaveLength(0);
});

test('a reject that is refused because the first request arrived late ends the offer', async ({ page }) => {
	const t: Opened = await open(page, (route) => route.abort('connectionreset'));
	await page.route('**/api/review/*/reject', (route) => {
		t.item = { ...t.item, status: 'accepted', decided_by: t.me.user.id };
		return route.fulfill({ status: 409, json: { detail: { code: 'conflict', message: 'refused' } } });
	});
	await correct(t);
	await expect(t.panel).toContainText('is not saved yet');
	await t.row.getByRole('button', { name: `Reject ${name}` }).click();
	await t.row.getByRole('textbox').fill('synthetic reason');
	await t.row.getByRole('button', { name: 'Reject', exact: true }).click();
	await expect(t.panel).toContainText(`“${name}” was accepted from your account.`);
	await expect(t.panel.getByRole('button')).toHaveText(['Close']);
	await expect(t.row).toHaveCount(0);
});

test('a decision saved after a return to the page is said there, and its row goes', async ({ page }) => {
	let release!: () => void;
	const held = new Promise<void>((resolve) => { release = resolve; });
	const t: Opened = await open(page, async (route) => {
		await held;
		await done(t, route);
	});
	try {
		await correct(t);
		await expect.poll(() => t.accepts.length).toBe(1);
		await page.locator('nav.menu a[href="/biomarkers"]').click();
		await expect(t.row).toHaveCount(0);
		await page.goBack();
		await expect(t.row).toBeVisible();
		await expect(page.getByRole('button', { name: `Accept ${name}` })).toBeDisabled();
	} finally {
		release();
	}
	await expect(t.panel).toContainText(`Saved: “${name}”`);
	await expect(t.row).toHaveCount(0);
	expect(t.accepts).toHaveLength(1);
});

test('the way to the row waits until the report is read, and each panel names its row', async ({ page }) => {
	const t: Opened = await open(page, (route) => route.abort('connectionreset'), [sodium]);
	await page.route(`**/api/review/${sodium.id}`, (route) => route.fulfill({ json: t.more[0] }));
	await correct(t);
	await expect(t.panel).toContainText('is not saved yet');
	await page.getByRole('button', { name: 'Accept Synthetic sodium' }).click();
	const first = page.getByRole('group', { name: `Interrupted decision: ${name}`, exact: true });
	await expect(first).toBeVisible();
	await expect(page.getByRole('group', { name: 'Interrupted decision: Synthetic sodium', exact: true })).toBeVisible();
	await page.locator('nav.menu a[href="/biomarkers"]').click();
	await expect(t.panel).toHaveCount(0);
	let release!: () => void;
	const held = new Promise<void>((resolve) => { release = resolve; });
	await page.route(`**/api/documents/${docId}`, async (route) => {
		await held;
		await route.fallback();
	});
	const go = first.getByRole('button', { name: 'Go to the row' });
	try {
		await page.goBack();
		await expect(go).toBeVisible();
		await expect(go).toBeDisabled();
	} finally {
		release();
	}
	await go.click();
	await expect(valueOf(t)).toHaveValue(typed);
});

test('an item the person may no longer see is only called no longer available', async ({ page }) => {
	const t = await open(page, (route) => route.abort('connectionreset'));
	await page.route(`**/api/review/${itemId}`, (route) => route.fulfill({ status: 404, json: { detail: { code: 'not_found', message: 'No such review item.' } } }));
	await correct(t);
	await expect(t.panel).toContainText('This item is no longer available.');
	await expect(t.panel).not.toContainText(name);
	await expect(t.panel).not.toContainText(typed);
	expect(t.accepts).toHaveLength(1);
});

test('another profile drops the draft, also after the way back', async ({ page }) => {
	const t = await open(page, (route) => route.abort('connectionreset'));
	await correct(t);
	await expect(t.panel).toContainText('is not saved yet');
	await page.getByRole('button', { name: 'Lucía Rivera', exact: true }).click();
	await expect(t.panel).toHaveCount(0);
	await page.getByRole('button', { name: 'Alex Rivera', exact: true }).click();
	await expect(t.row).toBeVisible();
	await expect(t.panel).toHaveCount(0);
	expect(t.accepts).toHaveLength(1);
});

test('a clear refusal stays in the row, with the form open and no draft', async ({ page }) => {
	const t = await open(page, (route) => route.fulfill({ status: 422, json: { detail: { code: 'invalid', message: 'Synthetic refusal' } } }));
	await correct(t);
	await expect(t.row.getByRole('alert')).toBeVisible();
	await expect(t.row.getByRole('textbox', { name: 'Value', exact: true })).toHaveValue(typed);
	await expect(t.row.getByRole('button', { name: 'Save and accept' })).toBeEnabled();
	await expect(t.panel).toHaveCount(0);
});

/** The sign-in screen with a password and a recovery code. Gives how often each was used. */
async function signIn(page: Page) {
	const used = { password: 0, recovery: 0 };
	await page.route('**/api/auth/state', (route) =>
		route.fulfill({ json: { setup_needed: false, passkeys_possible: false, password_allowed: true, oidc: { enabled: false, label: null }, user: null, method: null, auth_kind: null } }));
	await page.route('**/api/auth/password/login', (route) => {
		used.password++;
		return route.fulfill({ json: { user_id: 'synthetic' } });
	});
	await page.route('**/api/auth/recovery', (route) => {
		used.recovery++;
		return route.fulfill({ json: { user_id: 'synthetic', recovery_codes_left: 7 } });
	});
	const form = page.locator('.login form');
	return {
		used, form,
		async submit() {
			await form.locator('input[autocomplete="username"]').fill('Synthetic person');
			await form.locator('input[type="password"]').fill('synthetic-password');
			await form.locator('button[type="submit"]').click();
		}
	};
}
/** Counts each time the panel draws the correction. */
async function watchPanel(page: Page) {
	const seen = { drawn: 0 };
	await page.exposeFunction('draftDrawn', () => void seen.drawn++);
	await page.addInitScript((secret) => {
		new MutationObserver(() => {
			const text = document.querySelector('[data-testid="draft"]')?.textContent ?? '';
			if (text.includes(secret)) (window as unknown as { draftDrawn: () => void }).draftDrawn();
		}).observe(document, { childList: true, subtree: true, characterData: true });
	}, typed);
	return seen;
}
/** A mark that a new page does not have. */
const mark = (page: Page) => page.evaluate(() => void ((window as unknown as { samePage?: boolean }).samePage = true));
const marked = (page: Page) => page.evaluate(() => (window as unknown as { samePage?: boolean }).samePage === true);

for (const who of ['the same person', 'somebody else'] as const) {
	test(`a session that ended, then a sign-in of ${who}`, async ({ page }) => {
		const seen = await watchPanel(page);
		const t: Opened = await open(page, (route, n) => (n === 1 ? route.fulfill(noSession) : done(t, route)));
		const login = await signIn(page);
		await correct(t);
		await expect(login.form).toBeVisible();
		await expect(t.panel).toHaveCount(0);
		if (who === 'somebody else') {
			// the same profiles, so only the person differs
			const other = { ...t.me, user: { ...t.me.user, id: '7a0c1d52-3b1e-4c58-9a55-0f6f3e6b7a09', display_name: 'Carmen Ortega' } };
			await page.route('**/api/me', (route) => route.fulfill({ json: other }));
		}
		await mark(page);
		seen.drawn = 0;
		await login.submit();
		await expect(t.row).toBeVisible();
		if (who === 'the same person') {
			await expect(t.panel).toContainText(`Your decision on “${name}” is not saved yet.`);
			await expect(t.panel).toContainText(typed);
			await expect.poll(() => seen.drawn).toBeGreaterThan(0);
			expect(await marked(page)).toBe(true);
			expect(t.accepts).toHaveLength(1);
			await t.toRow.click();
			await t.row.getByRole('button', { name: 'Save and accept' }).click();
			await expect(t.saved).toBeVisible();
			await expect(t.row).toHaveCount(0);
			expect(t.accepts).toEqual([body('candidate_row'), body('candidate_row')]);
		} else {
			await expect(page.getByRole('link', { name: /Carmen Ortega/ })).toBeVisible();
			await expect(t.panel).toHaveCount(0);
			expect(await marked(page)).toBe(false);
			expect(seen.drawn).toBe(0);
			expect(t.accepts).toHaveLength(1);
		}
	});
}

test('an answer from before the sign-in does not ask to sign in again', async ({ page }) => {
	const t = await open(page, (route) => route.abort('connectionreset'));
	// the first list has answered: one that arrives after `ended` would wait for the look, which needs the row
	await expect(t.row).toBeVisible();
	const login = await signIn(page);
	let release!: () => void;
	const held = new Promise<void>((resolve) => { release = resolve; });
	let looked!: () => void;
	const look = new Promise<void>((resolve) => { looked = resolve; });
	let asked = 0;
	let late: ReturnType<Page['waitForResponse']>;
	await page.route(`**/api/review/${itemId}`, async (route) => {
		looked();
		if (++asked > 1) return route.fulfill({ json: t.item });
		await held;
		await route.fulfill(noSession);
	});
	// the look waits, and the list that is read after the failed accept finds no session. That answer comes after the
	// look was sent: a page that already asks for the sign-in sends none.
	await page.route('**/api/review?**', async (route) => {
		if (t.ended) await look;
		await route.fallback();
	});
	t.ended = true;
	try {
		await correct(t);
		await expect(login.form).toBeVisible();
		await expect.poll(() => asked).toBe(1);
		t.ended = false;
		await login.submit();
		await expect(t.panel).toContainText(typed);
		late = page.waitForResponse((r) => r.url().endsWith(`/api/review/${itemId}`) && r.status() === 401);
	} finally {
		release();
	}
	await (await late).finished();
	// one turn of the page after the answer, so that it had its chance to act
	await page.evaluate(() => new Promise((resolve) => setTimeout(resolve, 50)));
	await expect(login.form).toHaveCount(0);
	await expect(t.panel).toContainText(typed);
});

test('what a look found before the session ended is looked up again after the sign-in', async ({ page }) => {
	const seen = await watchPanel(page);
	const t = await open(page, (route) => route.abort('connectionreset'));
	const login = await signIn(page);
	// the look answers, and the list that is read after it finds no session
	await page.route(`**/api/review/${itemId}`, (route) => {
		t.ended = true;
		return route.fulfill({ json: t.item });
	});
	await correct(t);
	await expect(login.form).toBeVisible();
	t.ended = false;
	t.item = { ...t.item, status: 'rejected', decided_by: '7a0c1d52-3b1e-4c58-9a55-0f6f3e6b7a09' };
	await page.route(`**/api/review/${itemId}`, (route) => route.fulfill({ json: t.item }));
	seen.drawn = 0;
	await login.submit();
	await expect(t.panel).toContainText(`“${name}” was decided in the meantime.`);
	await expect(t.panel.getByRole('button')).toHaveText(['Close']);
	expect(seen.drawn).toBe(0);
	expect(t.accepts).toHaveLength(1);
});

test('a sign-in that worked is not asked again when the page cannot read who it is', async ({ page }) => {
	const t = await open(page, (route) => route.fulfill(noSession));
	const login = await signIn(page);
	await correct(t);
	await expect(login.form).toBeVisible();
	let fails = true;
	await page.route('**/api/me', (route) => (fails ? route.fulfill({ status: 500, json: { detail: 'synthetic' } }) : route.fulfill({ json: t.me })));
	await page.getByRole('button', { name: 'Use a recovery code' }).click();
	await login.form.locator('input[autocomplete="one-time-code"]').fill('synthetic-code');
	await login.form.locator('button[type="submit"]').click();
	await expect(page.getByRole('alert')).toContainText('You are signed in, but the page could not read your account.');
	await expect(login.form).toHaveCount(0);
	fails = false;
	await page.getByRole('button', { name: 'Retry', exact: true }).click();
	await expect(t.panel).toContainText(typed);
	expect(login.used).toEqual({ password: 0, recovery: 1 });
});

test('a sign-in with no decision waiting loads the page again', async ({ page }) => {
	const t = await open(page, (route) => route.abort('connectionreset'));
	await expect(t.row).toBeVisible();
	const login = await signIn(page);
	t.ended = true;
	await page.reload();
	await expect(login.form).toBeVisible();
	t.ended = false;
	await mark(page);
	await login.submit();
	await expect(t.row).toBeVisible();
	expect(await marked(page)).toBe(false);
});

test('the sign-in page of its own leads to the dashboard', async ({ page }) => {
	const login = await signIn(page);
	await page.goto('/login?lang=en');
	await login.submit();
	await expect(page).toHaveURL((url) => url.pathname === '/');
});
