// The one validation of every form in the app: <form use:appForm onsubmit={...}>.
// The browser's own bubbles ("Please fill out this field.") speak the browser's language, not the
// app's, and say nothing about the format a field wants. This action turns them off (`novalidate`)
// and checks the fields itself when the form is sent: the first invalid field takes focus, gets
// aria-invalid, and a message in the reader's language shows under it (src/lib/logic/validation.ts
// picks the words). The form's own submit handler runs only when every field is valid.
// The message leaves when the field is fixed, and updates while it is still wrong. A field can name
// its format with data-hint="<dict key>" (or a title, as the browser would use it).
// tests/forms.test.ts fails when a form in src/ does not use this action.
import type { Action } from 'svelte/action';
import { fmtNum, t } from '#lib/i18n/index.svelte';
import { fieldMessage, messageText, type FieldFacts } from '#lib/logic/validation';

type Field = HTMLInputElement | HTMLSelectElement | HTMLTextAreaElement;

let seq = 0;

function isField(el: Element): el is Field {
	return el instanceof HTMLInputElement || el instanceof HTMLSelectElement || el instanceof HTMLTextAreaElement;
}

function facts(el: Field): FieldFacts {
	const input = el instanceof HTMLInputElement ? el : null;
	const text = el instanceof HTMLSelectElement ? null : (el as HTMLInputElement | HTMLTextAreaElement);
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
		hint: el.dataset.hint ?? null,
		title: el.title ?? ''
	};
}

/** The text for an invalid field in the current language, or null when it is valid. */
export function invalidText(el: Field): string | null {
	const m = fieldMessage(facts(el));
	return m ? messageText(m, t, (n) => fmtNum(n, 0)) : null;
}

export const appForm: Action<HTMLFormElement> = (form) => {
	form.noValidate = true;
	const tip = document.createElement('div');
	tip.className = 'fv-tip';
	tip.id = `fv-tip-${++seq}`;
	tip.setAttribute('role', 'alert');
	const popover = typeof tip.showPopover === 'function';
	if (popover) tip.popover = 'manual';
	else tip.hidden = true;
	form.append(tip);

	let field: Field | null = null;
	let setInvalid = false;
	let describedBefore: string | null = null;

	function place() {
		if (!field) return;
		if (!field.isConnected) return hide();
		// A checkbox or radio is small: the message sits under its label.
		const anchor = field instanceof HTMLInputElement && (field.type === 'checkbox' || field.type === 'radio') ? (field.closest('label') ?? field) : field;
		const r = anchor.getBoundingClientRect();
		const width = Math.min(Math.max(r.width, 220), window.innerWidth - 16);
		tip.style.maxWidth = `${width}px`;
		tip.style.top = `${Math.round(r.bottom + 4)}px`;
		tip.style.left = `${Math.round(Math.max(8, Math.min(r.left, window.innerWidth - width - 8)))}px`;
	}
	function show(el: Field, text: string) {
		if (field !== el) hide();
		field = el;
		tip.textContent = text;
		if (!el.hasAttribute('aria-invalid')) {
			el.setAttribute('aria-invalid', 'true');
			setInvalid = true;
		}
		if (describedBefore === null) {
			describedBefore = el.getAttribute('aria-describedby') ?? '';
			el.setAttribute('aria-describedby', [tip.id, describedBefore].filter(Boolean).join(' '));
		}
		if (popover) {
			if (!tip.matches(':popover-open')) tip.showPopover();
		} else tip.hidden = false;
		place();
		window.addEventListener('scroll', place, true);
		window.addEventListener('resize', place);
	}
	function hide() {
		const el = field;
		field = null;
		window.removeEventListener('scroll', place, true);
		window.removeEventListener('resize', place);
		if (popover) {
			if (tip.matches(':popover-open')) tip.hidePopover();
		} else tip.hidden = true;
		if (!el) return;
		if (setInvalid) el.removeAttribute('aria-invalid');
		if (describedBefore !== null) {
			if (describedBefore) el.setAttribute('aria-describedby', describedBefore);
			else el.removeAttribute('aria-describedby');
		}
		setInvalid = false;
		describedBefore = null;
	}

	function onSubmit(e: Event) {
		for (const el of Array.from(form.elements)) {
			if (!isField(el) || !el.willValidate) continue;
			const text = invalidText(el);
			if (text === null) continue;
			e.preventDefault();
			e.stopImmediatePropagation();
			show(el, text);
			el.focus();
			return;
		}
		hide();
	}
	function onEdit(e: Event) {
		if (!field || e.target !== field) return;
		const text = invalidText(field);
		if (text === null) hide();
		else tip.textContent = text;
	}
	// Capture on the form itself runs before the form's own onsubmit, which is a plain listener on it.
	form.addEventListener('submit', onSubmit, true);
	form.addEventListener('input', onEdit);
	form.addEventListener('change', onEdit);
	form.addEventListener('reset', hide);
	return {
		destroy() {
			hide();
			form.removeEventListener('submit', onSubmit, true);
			form.removeEventListener('input', onEdit);
			form.removeEventListener('change', onEdit);
			form.removeEventListener('reset', hide);
			tip.remove();
		}
	};
};
