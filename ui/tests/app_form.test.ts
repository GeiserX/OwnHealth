// The appForm action on a real DOM (happy-dom): what a reader meets when a form is sent with a wrong
// field. forms.test.ts covers the words and that every form uses the action; this covers the wiring:
// the field takes focus, says it is invalid and points at the message, the message is in the page's
// language and stays on screen, and it leaves when the field is fixed, whatever fixed it.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { Window } from 'happy-dom';
import { attachFormCheck, setFieldError, tipPlace } from '../src/lib/actions/formCheck.ts';
import { dict } from '../src/lib/i18n/dict.ts';
import { pt } from '../src/lib/i18n/pt.ts';

type Tables = Record<string, Record<string, string>>;
const tables: Tables = { en: dict.en, es: dict.es, pt };

function page(html: string) {
	const win = new Window({ width: 1024, height: 768 });
	const doc = win.document as unknown as Document;
	doc.documentElement.lang = 'en';
	doc.body.innerHTML = html;
	const form = doc.querySelector('form') as HTMLFormElement;
	const words = { t: (k: string) => tables[doc.documentElement.lang]?.[k] ?? k, num: (n: number) => String(n) };
	const action = attachFormCheck(form, words);
	const tip = form.querySelector('.fv-tip') as HTMLElement;
	let ownSubmits = 0;
	form.addEventListener('submit', (e) => {
		e.preventDefault();
		ownSubmits++;
	});
	const submit = () => form.dispatchEvent(new win.Event('submit', { cancelable: true }) as unknown as Event);
	const open = () => {
		try {
			if (typeof tip.showPopover === 'function') return tip.matches(':popover-open');
		} catch {
			// no :popover-open in this DOM: the hidden attribute says it
		}
		return !tip.hidden;
	};
	const tick = () => new Promise<void>((r) => setTimeout(r, 5));
	return { win, doc, form, tip, action, submit, open, tick, own: () => ownSubmits, $: (s: string) => doc.querySelector(s) as HTMLInputElement };
}

/** A field whose box sits where the test says, as the browser would measure it. */
function at(el: Element, top: number, height = 30, left = 10, width = 300) {
	(el as HTMLElement).getBoundingClientRect = () => ({ top, bottom: top + height, left, right: left + width, width, height, x: left, y: top, toJSON() {} }) as DOMRect;
}

test('an empty required field stops the form: focus, aria-invalid, describedby, words in the page language', async () => {
	const p = page('<form><input id="a" name="a" required><input id="b" name="b" required><button>Send</button></form>');
	p.doc.documentElement.lang = 'pt';
	p.submit();
	const a = p.$('#a');
	assert.equal(p.own(), 0, "the form's own submit must not run");
	assert.equal(p.doc.activeElement, a, 'the first invalid field takes focus');
	assert.equal(a.getAttribute('aria-invalid'), 'true');
	assert.ok(a.getAttribute('aria-describedby')?.split(' ').includes(p.tip.id), 'the field points at its message');
	assert.ok(p.open(), 'the message shows');
	assert.equal(p.tip.textContent, pt.fv_required);
	assert.equal(p.tip.getAttribute('role'), 'alert');
	assert.equal(p.$('#b').getAttribute('aria-invalid'), null, 'only the first invalid field is marked');
	assert.equal(p.form.noValidate, true, "the browser's own bubbles are off");
});

test('the field takes focus before the message is placed, so it lands where focus scrolled the field', () => {
	const p = page('<form><input id="a" required></form>');
	const a = p.$('#a');
	const order: string[] = [];
	const focus = a.focus.bind(a);
	a.focus = () => {
		order.push('focus');
		focus();
	};
	a.getBoundingClientRect = () => {
		order.push('measure');
		return { top: 100, bottom: 130, left: 10, right: 310, width: 300, height: 30, x: 10, y: 100, toJSON() {} } as DOMRect;
	};
	p.submit();
	assert.ok(order.includes('measure'), 'the message was placed');
	assert.equal(order[0], 'focus', `order was ${order.join(',')}`);
});

test('a message that would cross the bottom of the screen goes above the field, and moves on scroll', () => {
	const p = page('<form><input id="a" required></form>');
	const a = p.$('#a');
	Object.defineProperty(p.tip, 'offsetHeight', { configurable: true, get: () => 40 });
	at(a, 720); // bottom 750 of 768: no room for 40 px below
	p.submit();
	assert.equal(p.tip.style.top, `${720 - 4 - 40}px`);
	assert.equal(p.tip.dataset.side, 'above');
	at(a, 200); // the page scrolled: room below again
	p.win.dispatchEvent(new p.win.Event('scroll'));
	assert.equal(p.tip.style.top, `${200 + 30 + 4}px`);
	assert.equal(p.tip.dataset.side, 'below');
	at(a, 300);
	p.win.dispatchEvent(new p.win.Event('resize'));
	assert.equal(p.tip.style.top, `${300 + 30 + 4}px`);
});

test('tipPlace: below by default, above only when it fits there, never off the left or right edge', () => {
	const view = { width: 400, height: 600 };
	assert.deepEqual(tipPlace({ top: 100, bottom: 130, left: 20, width: 300 }, 40, view), { top: 134, left: 20, width: 300, above: false });
	assert.deepEqual(tipPlace({ top: 560, bottom: 590, left: 20, width: 300 }, 40, view), { top: 516, left: 20, width: 300, above: true });
	// a field taller than the screen: no room above either, so it stays below
	assert.equal(tipPlace({ top: 20, bottom: 590, left: 20, width: 300 }, 40, view).above, false);
	assert.equal(tipPlace({ top: 100, bottom: 130, left: 380, width: 100 }, 40, view).left, 400 - 220 - 8);
});

test('the message leaves when the field is fixed, and the field is as it was', async () => {
	const p = page('<form><input id="a" aria-describedby="a-hint" pattern="[0-9]{4}"><span id="a-hint">x</span></form>');
	const a = p.$('#a');
	a.value = 'ab';
	p.submit();
	assert.ok(p.open(), 'a wrong format stops the form');
	assert.equal(a.getAttribute('aria-describedby'), `${p.tip.id} a-hint`);
	a.value = '123';
	a.dispatchEvent(new p.win.Event('input', { bubbles: true }) as unknown as Event);
	await p.tick();
	assert.ok(p.open(), 'still wrong: the message stays');
	a.value = '1234';
	a.dispatchEvent(new p.win.Event('input', { bubbles: true }) as unknown as Event);
	await p.tick();
	assert.ok(!p.open(), 'fixed: the message leaves');
	assert.equal(a.getAttribute('aria-invalid'), null);
	assert.equal(a.getAttribute('aria-describedby'), 'a-hint');
});

test('typing into an empty required field clears its message', async () => {
	const p = page('<form><input id="a" required></form>');
	const a = p.$('#a');
	p.submit();
	assert.ok(p.open());
	a.value = 'x';
	a.dispatchEvent(new p.win.Event('input', { bubbles: true }) as unknown as Event);
	await p.tick();
	assert.ok(!p.open());
	assert.equal(a.getAttribute('aria-invalid'), null);
	assert.equal(a.getAttribute('aria-describedby'), null);
});

test('a field that said aria-invalid="false" is marked invalid, and says "false" again once fixed', async () => {
	const p = page('<form><input id="a" required aria-invalid="false"></form>');
	const a = p.$('#a');
	p.submit();
	assert.equal(a.getAttribute('aria-invalid'), 'true');
	a.value = 'x';
	a.dispatchEvent(new p.win.Event('input', { bubbles: true }) as unknown as Event);
	await p.tick();
	assert.equal(a.getAttribute('aria-invalid'), 'false');
});

test('a field the page already marked invalid keeps its mark after the message leaves', async () => {
	const p = page('<form><input id="a" required aria-invalid="true"></form>');
	const a = p.$('#a');
	p.submit();
	a.value = 'x';
	a.dispatchEvent(new p.win.Event('input', { bubbles: true }) as unknown as Event);
	await p.tick();
	assert.ok(!p.open());
	assert.equal(a.getAttribute('aria-invalid'), 'true', 'the page owns that mark');
});

test('choosing another radio of a required group clears the message', async () => {
	const p = page('<form><label><input type="radio" name="g" id="r1" value="1" required>One</label><label><input type="radio" name="g" id="r2" value="2">Two</label></form>');
	p.submit();
	assert.ok(p.open(), 'no choice: the group is invalid');
	assert.equal(p.tip.textContent, dict.en.fv_required_choice);
	const r2 = p.$('#r2');
	r2.checked = true;
	r2.dispatchEvent(new p.win.Event('change', { bubbles: true }) as unknown as Event);
	await p.tick();
	assert.ok(!p.open(), 'a choice in the group fixes it');
	assert.equal(p.$('#r1').getAttribute('aria-invalid'), null);
});

test('a button that sets the value without an input event clears the message after its click', async () => {
	const p = page('<form><input id="a" required><button type="button" id="fill">Fill</button></form>');
	const a = p.$('#a');
	p.$('#fill').addEventListener('click', () => {
		a.value = '12';
	});
	p.submit();
	assert.ok(p.open());
	p.$('#fill').click();
	await p.tick();
	assert.ok(!p.open(), 'the value the button set is valid');
});

test('an open message follows a change of the page language', async () => {
	const p = page('<form><input id="a" required></form>');
	p.submit();
	assert.equal(p.tip.textContent, dict.en.fv_required);
	p.doc.documentElement.lang = 'es';
	await p.tick();
	assert.equal(p.tip.textContent, dict.es.fv_required);
	p.doc.documentElement.lang = 'pt';
	await p.tick();
	assert.equal(p.tip.textContent, pt.fv_required);
});

test("the page's own check of a field, run after this one on the same input, is what the message follows", async () => {
	// ManualEntry and ReviewRow set the field's own error in their oninput, which Svelte runs from the
	// app's root, after the form's listener: the message must read the field once that has run.
	const p = page('<form><input id="a"></form>');
	const a = p.$('#a');
	const own = () => setFieldError(a, a.value && !/^\d+$/.test(a.value) ? 'err_decimal' : null, (k) => dict.en[k as keyof typeof dict.en] ?? k);
	p.doc.addEventListener('input', own);
	a.value = 'abc';
	own();
	p.submit();
	assert.ok(p.open(), 'the own error stops the form');
	a.value = '12';
	a.dispatchEvent(new p.win.Event('input', { bubbles: true }) as unknown as Event);
	await p.tick();
	assert.ok(!p.open(), 'the own handler cleared the error: the message leaves');
	assert.equal(a.getAttribute('aria-invalid'), null);
	p.submit();
	assert.equal(p.own(), 1, 'and the form sends');
});

test("an open message of the page's own check follows a change of language", async () => {
	const p = page('<form><input id="a"></form>');
	const a = p.$('#a');
	setFieldError(a, 'err_decimal', (k) => dict.en[k as keyof typeof dict.en] ?? k);
	p.submit();
	assert.equal(p.tip.textContent, dict.en.err_decimal);
	p.doc.documentElement.lang = 'es';
	await p.tick();
	assert.equal(p.tip.textContent, dict.es.err_decimal);
	p.doc.documentElement.lang = 'pt';
	await p.tick();
	assert.equal(p.tip.textContent, pt.err_decimal);
	setFieldError(a, null, (k) => k);
	assert.equal(a.validity.customError, false, 'null clears the error');
	assert.equal(a.dataset.fvError, undefined);
});

test('with a phone keyboard open, the message stays in the part of the page the reader sees', () => {
	// Chrome can shrink only the visual viewport for the keyboard: innerHeight stays 768 here.
	const p = page('<form><input id="a" required></form>');
	const seen = Object.assign(new p.win.EventTarget(), { width: 1024, height: 420, offsetTop: 0, offsetLeft: 0 });
	Object.defineProperty(p.win, 'visualViewport', { configurable: true, value: seen });
	p.action.destroy();
	const action = attachFormCheck(p.form, { t: (k) => dict.en[k as keyof typeof dict.en] ?? k, num: String });
	const tip = p.form.querySelector('.fv-tip') as HTMLElement;
	Object.defineProperty(tip, 'offsetHeight', { configurable: true, get: () => 40 });
	const a = p.$('#a');
	at(a, 380); // bottom 410: on screen, but no room for 40 px under it above the keyboard at 420
	p.submit();
	assert.equal(tip.dataset.side, 'above');
	assert.equal(tip.style.top, `${380 - 4 - 40}px`);
	// the keyboard closes: the seen part grows, and the message goes back below
	seen.height = 768;
	seen.dispatchEvent(new p.win.Event('resize'));
	assert.equal(tip.dataset.side, 'below');
	assert.equal(tip.style.top, `${380 + 30 + 4}px`);
	action.destroy();
});

test('the height that decides below or above is read after the message moved to its new left', () => {
	const p = page('<form><input id="a" required></form>');
	Object.defineProperty(p.tip, 'offsetHeight', {
		configurable: true,
		// a message that starts far right has little room and wraps to more lines
		get: () => (parseInt(p.tip.style.left || '0', 10) > 500 ? 80 : 40)
	});
	const a = p.$('#a');
	at(a, 100, 30, 700, 300);
	p.submit();
	assert.equal(p.tip.style.left, '700px');
	at(a, 680, 30, 10, 300); // moved left and down: 40 px fit under it (714 + 40 <= 760), 80 would not
	p.win.dispatchEvent(new p.win.Event('scroll'));
	assert.equal(p.tip.style.left, '10px');
	assert.equal(p.tip.dataset.side, 'below', 'measured at its old left it would have flipped above');
	assert.equal(p.tip.style.top, `${680 + 30 + 4}px`);
});

test('tipPlace keeps the message inside a seen part that starts lower or further right', () => {
	const view = { width: 400, height: 300, top: 200, left: 50 };
	// bottom of the seen part is 500: a field at 450 has no room below, room above
	assert.equal(tipPlace({ top: 450, bottom: 480, left: 60, width: 300 }, 40, view).above, true);
	// never left of the seen part
	assert.equal(tipPlace({ top: 250, bottom: 280, left: 0, width: 300 }, 40, view).left, 58);
});

test('a valid form passes through to its own submit handler, and a reset clears the message', () => {
	const p = page('<form><input id="a" required><input type="number" id="n" min="1" max="9"></form>');
	p.submit();
	assert.equal(p.own(), 0);
	p.form.dispatchEvent(new p.win.Event('reset') as unknown as Event);
	assert.ok(!p.open(), 'reset clears the message');
	p.$('#a').value = 'x';
	p.$('#n').value = '5';
	p.submit();
	assert.equal(p.own(), 1, "the form's own handler ran");
	assert.ok(!p.open());
	assert.equal(p.$('#a').getAttribute('aria-invalid'), null);
});

test('destroy removes the message and stops checking', () => {
	const p = page('<form><input id="a" required></form>');
	p.submit();
	p.action.destroy();
	assert.equal(p.form.querySelector('.fv-tip'), null);
	assert.equal(p.$('#a').getAttribute('aria-invalid'), null);
	p.submit();
	assert.equal(p.own(), 1, 'without the action the form submits as before');
});

test('control: without the action, an empty required field does not stop the own handler here', () => {
	const win = new Window();
	win.document.body.innerHTML = '<form><input required></form>';
	const form = win.document.querySelector('form')!;
	let ran = 0;
	form.addEventListener('submit', () => ran++);
	form.dispatchEvent(new win.Event('submit', { cancelable: true }));
	assert.equal(ran, 1);
});
