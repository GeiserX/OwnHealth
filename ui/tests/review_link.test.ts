// Links into the review page: a failed lookup is not a settled item, the linked row takes focus,
// and a citation link with no page keeps the cited page.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { Window } from 'happy-dom';
import { lookupLinked, openingPage, revealRow } from '../src/lib/logic/review_link.ts';

class HttpError extends Error {
	status: number;
	constructor(status: number) {
		super(`HTTP ${status}`);
		this.status = status;
	}
}
const item = (status: string) => ({ id: 'a1', status });

test('a link to an open item opens it', async () => {
	assert.deepEqual(await lookupLinked('a1', async () => item('open')), { linked: item('open'), linkGone: false, linkError: null });
});

test('a link to a settled item says it is no longer open', async () => {
	assert.deepEqual(await lookupLinked('a1', async () => item('accepted')), { linked: null, linkGone: true, linkError: null });
});

test('a link to an item that is gone or not yours (404, 403) says it is no longer open', async () => {
	for (const status of [404, 403]) {
		const r = await lookupLinked('a1', () => Promise.reject(new HttpError(status)));
		assert.deepEqual([r.linked, r.linkGone, r.linkError], [null, true, null], `HTTP ${status}`);
	}
});

test('a failed lookup (HTTP 500, network) is a failure to retry, never "no longer open"', async () => {
	const boom = new HttpError(500);
	const r = await lookupLinked('a1', () => Promise.reject(boom));
	assert.equal(r.linkGone, false);
	assert.equal(r.linkError, boom);
	const net = new TypeError('Failed to fetch');
	const n = await lookupLinked('a1', () => Promise.reject(net));
	assert.equal(n.linkGone, false);
	assert.equal(n.linkError, net);
});

test('no link, no lookup', async () => {
	assert.deepEqual(await lookupLinked(null, () => Promise.reject(new Error('called'))), { linked: null, linkGone: false, linkError: null });
});

// happy-dom focuses any element, so the test checks the tabindex a browser needs to focus a div.
test('the reveal makes every linked row focusable: an import row (div), a proposal (div), an other item (tr)', () => {
	const win = new Window();
	const doc = win.document as unknown as Document;
	win.document.body.innerHTML = `
		<div class="xr" data-row="row-1"><button>name</button></div>
		<div class="prop" data-row="prop-1" tabindex="-1"></div>
		<table><tbody><tr data-row="other-1" tabindex="-1"><td>x</td></tr></tbody></table>`;
	for (const id of ['row-1', 'prop-1', 'other-1']) {
		const el = doc.querySelector<HTMLElement>(`[data-row="${id}"]`)!;
		el.scrollIntoView = () => {};
		const row = revealRow(doc, id);
		assert.equal(row, el, id);
		assert.equal(el.getAttribute('tabindex'), '-1', `${id} is focusable`);
		assert.equal(doc.activeElement, el, `${id} has focus`);
	}
});

test('the reveal of a row that is not on the page does nothing', () => {
	const win = new Window();
	assert.equal(revealRow(win.document as unknown as Document, 'missing'), null);
});

test('a document opens on the page its link names, else the cited page, else page 1', () => {
	assert.equal(openingPage('2', { page: 3 }), 2);
	assert.equal(openingPage(null, { page: 3 }), 3);
	assert.equal(openingPage('', { page: 3 }), 3);
	assert.equal(openingPage(null, null), 1);
	assert.equal(openingPage('x', null), 1);
});
