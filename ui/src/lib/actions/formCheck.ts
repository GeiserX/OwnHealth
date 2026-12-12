// The DOM half of the appForm action (src/lib/actions/appForm.ts), apart from the app's language state
// so tests/app_form.test.ts can run it on a test DOM. appForm passes the app's t() and fmtNum().
// The browser's own bubbles ("Please fill out this field.") speak the browser's language, not the
// app's, and say nothing about the format a field wants. This turns them off (`novalidate`) and checks
// the fields itself when the form is sent: the first invalid field takes focus, gets aria-invalid, and
// a message in the reader's language shows under it (above it when there is no room below), placed
// again while the page scrolls or resizes, inside the part of the page the reader sees (an open phone
// keyboard shrinks it). src/lib/logic/validation.ts picks the words. The form's own submit handler runs
// only when every field is valid. The message leaves when the field is fixed (by typing, by another
// radio of its group, or by a button that sets its value), updates while it is still wrong, and follows
// a change of the page's language. A field is read again only after the page's own handlers of that
// input or click have run, so a check of the page's own (setFieldError) is already up to date.
import { fieldMessage, messageText, type FieldFacts } from '../logic/validation.ts';

type Field = HTMLInputElement | HTMLSelectElement | HTMLTextAreaElement;

/** The words of the app: its translator and its number format. */
export interface FormWords {
	t: (key: string) => string;
	num: (n: number) => string;
}

let seq = 0;

function isField(el: Element | null): el is Field {
	const tag = el?.tagName;
	return tag === 'INPUT' || tag === 'SELECT' || tag === 'TEXTAREA';
}
function isInput(el: Field): el is HTMLInputElement {
	return el.tagName === 'INPUT';
}

function facts(el: Field): FieldFacts {
	const input = isInput(el) ? el : null;
	const text = el.tagName === 'SELECT' ? null : (el as HTMLInputElement | HTMLTextAreaElement);
	return {
		validity: el.validity,
		tag: el.tagName.toLowerCase(),
		type: input?.type ?? el.tagName.toLowerCase(),
		value: el.value,
		min: input?.min ?? '',
		max: input?.max ?? '',
		step: input?.step ?? '',
		minLength: text?.minLength ?? -1,
		maxLength: text?.maxLength ?? -1,
		custom: el.validationMessage && el.validity.customError ? el.validationMessage : '',
		customKey: el.validity.customError ? (el.dataset.fvError ?? null) : null,
		hint: el.dataset.hint ?? null,
		title: el.title ?? ''
	};
}

/** The text for an invalid field in the given words, or null when it is valid. */
export function invalidText(el: Field, words: FormWords): string | null {
	const m = fieldMessage(facts(el));
	return m ? messageText(m, words.t, words.num) : null;
}

/**
 * Mark a field wrong with the app's own message, named by its dict key, or clear it with null. The
 * words are looked up each time the message shows, so an open message follows a change of language.
 */
export function setFieldError(el: Field, key: string | null, t: (key: string) => string): void {
	if (key) {
		el.dataset.fvError = key;
		el.setCustomValidity(t(key));
	} else {
		delete el.dataset.fvError;
		el.setCustomValidity('');
	}
}

/** The part of the page the reader sees, in the coordinates of getBoundingClientRect and `position: fixed`. */
export interface View {
	width: number;
	height: number;
	/** Where the seen part starts (visualViewport offsets: a zoomed page, an open phone keyboard). */
	top?: number;
	left?: number;
}

/** Where the tip goes for a field box: under it, or above it when it would cross the bottom of the
 *  seen part of the page and fits above. Pixel values for `position: fixed`. */
export function tipPlace(r: { top: number; bottom: number; left: number; width: number }, tipHeight: number, view: View): { top: number; left: number; width: number; above: boolean } {
	const vTop = view.top ?? 0;
	const vLeft = view.left ?? 0;
	const width = Math.min(Math.max(r.width, 220), view.width - 16);
	const below = r.bottom + 4;
	const aboveTop = r.top - 4 - tipHeight;
	const above = below + tipHeight > vTop + view.height - 8 && aboveTop >= vTop + 8;
	return {
		top: Math.round(above ? aboveTop : below),
		left: Math.round(Math.max(vLeft + 8, Math.min(r.left, vLeft + view.width - width - 8))),
		width,
		above
	};
}

export function attachFormCheck(form: HTMLFormElement, words: FormWords): { destroy(): void } {
	const doc = form.ownerDocument;
	const win = doc.defaultView ?? window;
	form.noValidate = true;
	const tip = doc.createElement('div');
	tip.className = 'fv-tip';
	tip.id = `fv-tip-${++seq}`;
	tip.setAttribute('role', 'alert');
	const popover = typeof tip.showPopover === 'function';
	if (popover) tip.popover = 'manual';
	else tip.hidden = true;
	form.append(tip);

	let field: Field | null = null;
	let open = false;
	/** The field's aria-invalid before the tip set it to "true" (null: it had none); undefined when the tip did not set it. */
	let invalidBefore: string | null | undefined;
	let describedBefore: string | null = null;
	let recheckTimer: ReturnType<typeof setTimeout> | undefined;
	// The page's language changes <html lang> (i18n markPage): an open message follows it.
	const langWatch = typeof win.MutationObserver === 'function' ? new win.MutationObserver(() => recheck()) : null;
	// An open phone keyboard can shrink only the visual viewport (innerHeight stays): the message is
	// placed inside the part the reader sees, and again when that part moves or changes size.
	const seen = win.visualViewport ?? null;

	function view(): View {
		if (seen && seen.width > 0 && seen.height > 0) return { width: seen.width, height: seen.height, top: seen.offsetTop, left: seen.offsetLeft };
		return { width: win.innerWidth, height: win.innerHeight };
	}
	function place() {
		if (!field) return;
		if (!field.isConnected) return hide();
		// A checkbox or radio is small: the message sits under its label.
		const anchor = isInput(field) && (field.type === 'checkbox' || field.type === 'radio') ? (field.closest('label') ?? field) : field;
		const r = anchor.getBoundingClientRect();
		const v = view();
		// The message wraps to its width and to the room right of where it starts, so both are set before
		// its height is read; the height then decides below or above.
		const first = tipPlace(r, 0, v);
		tip.style.maxWidth = `${first.width}px`;
		tip.style.left = `${first.left}px`;
		const p = tipPlace(r, tip.offsetHeight, v);
		tip.style.top = `${p.top}px`;
		tip.style.left = `${p.left}px`;
		tip.dataset.side = p.above ? 'above' : 'below';
	}
	function show(el: Field, text: string) {
		if (field !== el) hide();
		field = el;
		tip.textContent = text;
		if (el.getAttribute('aria-invalid') !== 'true') {
			invalidBefore = el.getAttribute('aria-invalid');
			el.setAttribute('aria-invalid', 'true');
		}
		if (describedBefore === null) {
			describedBefore = el.getAttribute('aria-describedby') ?? '';
			el.setAttribute('aria-describedby', [tip.id, describedBefore].filter(Boolean).join(' '));
		}
		if (!open) {
			if (popover) tip.showPopover();
			else tip.hidden = false;
			open = true;
			win.addEventListener('scroll', place, true);
			win.addEventListener('resize', place);
			seen?.addEventListener('scroll', place);
			seen?.addEventListener('resize', place);
			langWatch?.observe(doc.documentElement, { attributes: true, attributeFilter: ['lang'] });
		}
		place();
	}
	function hide() {
		const el = field;
		field = null;
		clearTimeout(recheckTimer);
		if (open) {
			win.removeEventListener('scroll', place, true);
			win.removeEventListener('resize', place);
			seen?.removeEventListener('scroll', place);
			seen?.removeEventListener('resize', place);
			langWatch?.disconnect();
			if (popover) tip.hidePopover();
			else tip.hidden = true;
			open = false;
		}
		if (!el) return;
		if (invalidBefore !== undefined) {
			if (invalidBefore === null) el.removeAttribute('aria-invalid');
			else el.setAttribute('aria-invalid', invalidBefore);
		}
		if (describedBefore !== null) {
			if (describedBefore) el.setAttribute('aria-describedby', describedBefore);
			else el.removeAttribute('aria-describedby');
		}
		invalidBefore = undefined;
		describedBefore = null;
	}
	/** Read the open field again: gone when it is valid, the new words when it is still wrong. */
	function recheck() {
		if (!field) return;
		const text = invalidText(field, words);
		if (text === null) hide();
		else {
			tip.textContent = text;
			place();
		}
	}

	function onSubmit(e: Event) {
		for (const el of Array.from(form.elements)) {
			if (!isField(el) || !el.willValidate) continue;
			const text = invalidText(el, words);
			if (text === null) continue;
			e.preventDefault();
			e.stopImmediatePropagation();
			// Focus first: it scrolls the field into view, and the message is placed where it ends up.
			el.focus();
			show(el, text);
			return;
		}
		hide();
	}
	// Read the open field again once the event is done. The page's own handlers of the same event run
	// after this listener (Svelte delegates oninput to the app's root) and its effects later still: one
	// sets the field's own error (setFieldError), a button sets a value without an input event (the
	// comparator buttons in ManualEntry). Read now, the message would keep the error they just cleared.
	function later() {
		clearTimeout(recheckTimer);
		recheckTimer = setTimeout(recheck, 0);
	}
	function onEdit(e: Event) {
		if (!field) return;
		const target = e.target as Element | null;
		const sameGroup = isField(target) && isInput(field) && field.type === 'radio' && isInput(target) && target.type === 'radio' && target.name !== '' && target.name === field.name;
		if (target === field || sameGroup) later();
	}
	function onClick() {
		if (field) later();
	}
	// Capture on the form itself runs before the form's own onsubmit, which is a plain listener on it.
	form.addEventListener('submit', onSubmit, true);
	form.addEventListener('input', onEdit);
	form.addEventListener('change', onEdit);
	form.addEventListener('click', onClick);
	form.addEventListener('reset', hide);
	return {
		destroy() {
			hide();
			form.removeEventListener('submit', onSubmit, true);
			form.removeEventListener('input', onEdit);
			form.removeEventListener('change', onEdit);
			form.removeEventListener('click', onClick);
			form.removeEventListener('reset', hide);
			tip.remove();
		}
	};
}
