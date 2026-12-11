// The one behaviour of every inline form or panel that opens on a click: its first field takes focus and
// is on screen. A panel whose top is off screen scrolls to its top; a panel in view does not move the
// page, unless the field that takes focus is below the screen (a warning or a list above it), and then
// the page moves just enough to show that field. Escape closes it through its own cancel handler, and
// focus goes back to the button that opened it. Usage: <form use:focusOnOpen={{ oncancel }}>.
import type { Action } from 'svelte/action';

const FIELD = 'input:not([type=hidden]):not([disabled]), select:not([disabled]), textarea:not([disabled])';

/** Whether the whole box of an element is inside the window. */
function onScreen(el: HTMLElement): boolean {
	const r = el.getBoundingClientRect?.();
	return !r || (r.top >= 0 && r.bottom <= window.innerHeight);
}

export const focusOnOpen: Action<HTMLElement, { oncancel?: () => void } | undefined> = (node, params) => {
	let opts = params;
	const opener = document.activeElement instanceof HTMLElement && document.activeElement !== document.body ? document.activeElement : null;
	// After the browser has laid the panel out, so the scroll lands on its final place.
	const raf = requestAnimationFrame(() => {
		const target = node.querySelector<HTMLElement>(FIELD) ?? node.querySelector<HTMLElement>('button:not([disabled])');
		// Its top already on screen: the page stays where it is (it used to jump the panel to the top).
		const top = node.getBoundingClientRect?.().top ?? 0;
		if (top < 0 || top > window.innerHeight - 80) node.scrollIntoView?.({ block: 'start', behavior: 'smooth' });
		else if (target && !onScreen(target)) target.scrollIntoView?.({ block: 'nearest', behavior: 'smooth' });
		target?.focus({ preventScroll: true });
	});
	function onKey(e: KeyboardEvent) {
		if (e.key !== 'Escape' || !opts?.oncancel) return;
		e.preventDefault();
		e.stopPropagation();
		opts.oncancel();
	}
	node.addEventListener('keydown', onKey);
	return {
		update(p) {
			opts = p;
		},
		destroy() {
			cancelAnimationFrame(raf);
			node.removeEventListener('keydown', onKey);
			// Closed with focus inside (or lost with it): give it back to the opener when it is still there.
			const a = document.activeElement;
			if (opener?.isConnected && (!a || a === document.body || node.contains(a))) opener.focus();
		}
	};
};
