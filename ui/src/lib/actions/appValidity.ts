// The browser's validation bubbles in the app's language (#lib/logic/validity): on a field that fails,
// the bubble says our sentence. A message a component set itself (setCustomValidity) is left alone, and
// ours is cleared as soon as the field changes, so the browser checks it again.
// Usage: <form use:appValidity>.
import type { Action } from 'svelte/action';
import { tf } from '#lib/components/pages1/util.svelte';
import { validityKey } from '#lib/logic/validity';

type Field = HTMLInputElement | HTMLSelectElement | HTMLTextAreaElement;

export const appValidity: Action<HTMLElement> = (node) => {
	const ours = new WeakMap<Field, string>();
	function onInvalid(e: Event) {
		const el = e.target as Field;
		if (!('validity' in el)) return;
		// a component's own message stays (an unreadable value, a time that does not exist)
		if (el.validity.customError && ours.get(el) !== el.validationMessage) return;
		const input = el instanceof HTMLInputElement ? el : null;
		// ValidityState's flags are getters on its prototype: a spread would copy none of them
		const v = el.validity;
		const flags = {
			valueMissing: v.valueMissing,
			rangeUnderflow: v.rangeUnderflow,
			rangeOverflow: v.rangeOverflow,
			typeMismatch: v.typeMismatch,
			badInput: v.badInput,
			patternMismatch: v.patternMismatch,
			stepMismatch: v.stepMismatch,
			tooLong: v.tooLong,
			tooShort: v.tooShort
		};
		const hit = validityKey(flags, { type: input?.type ?? '', min: input?.min || undefined, max: input?.max || undefined });
		if (!hit) return;
		const text = tf(hit.key, hit.vars ?? {});
		ours.set(el, text);
		el.setCustomValidity(text);
	}
	function onInput(e: Event) {
		const el = e.target as Field;
		if (ours.has(el) && el.validationMessage === ours.get(el)) {
			el.setCustomValidity('');
			ours.delete(el);
		}
	}
	node.addEventListener('invalid', onInvalid, true);
	node.addEventListener('input', onInput, true);
	node.addEventListener('change', onInput, true);
	return {
		destroy() {
			node.removeEventListener('invalid', onInvalid, true);
			node.removeEventListener('input', onInput, true);
			node.removeEventListener('change', onInput, true);
		}
	};
};
