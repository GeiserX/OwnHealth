// focusOnOpen on a real DOM (happy-dom): an inline form that opens takes focus on its first field and
// that field is on screen, without moving a page that already shows it.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { Window } from 'happy-dom';
import { focusOnOpen } from '../src/lib/actions/focusOnOpen.ts';

function box(el: Element, top: number, height = 30) {
	(el as HTMLElement).getBoundingClientRect = () => ({ top, bottom: top + height, left: 0, right: 300, width: 300, height, x: 0, y: top, toJSON() {} }) as DOMRect;
}

/** Open the form with the panel and its field where the test says; returns which elements were scrolled. */
async function open(panelTop: number, fieldTop: number, chooseId?: 'dose' | 'reason') {
	const win = new Window({ width: 1024, height: 768 });
	const g = globalThis as Record<string, unknown>;
	const before = { document: g.document, window: g.window, requestAnimationFrame: g.requestAnimationFrame, cancelAnimationFrame: g.cancelAnimationFrame, HTMLElement: g.HTMLElement };
	Object.assign(g, {
		document: win.document,
		window: win,
		HTMLElement: win.HTMLElement,
		requestAnimationFrame: (f: () => void) => setTimeout(f, 0),
		cancelAnimationFrame: (h: ReturnType<typeof setTimeout>) => clearTimeout(h)
	});
	try {
		win.document.body.innerHTML = '<form id="f"><p class="warn">warning</p><ul><li>a</li><li>b</li></ul><input id="name"><input id="dose" type="number"><input id="reason"></form>';
		const form = win.document.getElementById('f') as unknown as HTMLElement;
		const field = win.document.getElementById('name') as unknown as HTMLElement;
		box(form, panelTop, 400);
		box(field, fieldTop);
		const scrolled: string[] = [];
		form.scrollIntoView = () => scrolled.push('panel');
		field.scrollIntoView = () => scrolled.push('field');
		const action = (focusOnOpen as unknown as (n: HTMLElement) => { destroy(): void })(form);
		// A correction can already have focus in a later field (a dose, a reason) before the first frame.
		if (chooseId) win.document.getElementById(chooseId)!.focus();
		await new Promise((r) => setTimeout(r, 5));
		const focused = win.document.activeElement === (field as unknown);
		const doseFocused = win.document.activeElement?.id === 'dose';
		const reasonFocused = win.document.activeElement?.id === 'reason';
		action.destroy();
		return { scrolled, focused, doseFocused, reasonFocused };
	} finally {
		Object.assign(g, before);
	}
}

test('a panel in view whose field is below the screen moves the page to that field', async () => {
	// the panel starts at 600 of 768: its top is on screen, but a warning and a list push the field to 820
	const r = await open(600, 820);
	assert.deepEqual(r.scrolled, ['field']);
	assert.ok(r.focused);
});

test('a panel in view whose field is on screen leaves the page where it is', async () => {
	const r = await open(300, 400);
	assert.deepEqual(r.scrolled, []);
	assert.ok(r.focused);
});

test('a panel whose top is off screen scrolls to its top', async () => {
	const r = await open(900, 1100);
	assert.deepEqual(r.scrolled, ['panel']);
	assert.ok(r.focused);
});

test('a field on screen keeps the page still even when the panel top is near the bottom', async () => {
	// panel top at 700 of 768 (inside the bottom 80 px), field at 710-740: fully visible
	const r = await open(700, 710);
	assert.deepEqual(r.scrolled, []);
	assert.ok(r.focused);
});

test('a field on screen keeps the page still even when the panel top is above the screen', async () => {
	const r = await open(-50, 100);
	assert.deepEqual(r.scrolled, []);
	assert.ok(r.focused);
});

test('opening a form leaves focus in a field the user already chose before the first frame', async () => {
	const r = await open(-50, -20, 'dose');
	assert.ok(r.doseFocused);
	assert.deepEqual(r.scrolled, []);
});

test('opening a correction leaves focus on a reason chosen before the first frame', async () => {
	const r = await open(300, 400, 'reason');
	assert.ok(r.reasonFocused);
	assert.deepEqual(r.scrolled, []);
});
