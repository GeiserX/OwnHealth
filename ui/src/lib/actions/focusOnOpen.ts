// The one behaviour of every inline form or panel that opens on a click: its first field takes focus and
// is on screen. A field already on screen never moves the page. Otherwise a panel whose top is off
// screen scrolls to its top, and a panel in view moves the page just enough to show that field (a
// warning or a list above it can push it below the screen). Escape closes it through its own cancel handler, and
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
		// A field chosen before this frame already has the next keystroke. Moving focus now
		// can put the correction reason into the name field.
		const active = document.activeElement;
		if (active && node.contains(active) && active.matches(FIELD)) return;
		const target = node.querySelector<HTMLElement>(FIELD) ?? node.querySelector<HTMLElement>('button:not([disabled])');
		// The user may have reached another field before this frame. Moving focus now
		// would send their next keystroke to the first field instead.
		const active = document.activeElement;
		if (active && active !== target && node.contains(active) && active.matches(FIELD)) return;
		// The field that takes focus decides: when it is already on screen the page stays where it is, even
		// if the panel's top is not; otherwise an off-screen panel scrolls to its top and a panel in view
		// moves just enough to show the field.
		if (!target || !onScreen(target)) {
			const top = node.getBoundingClientRect?.().top ?? 0;
			if (top < 0 || top > window.innerHeight - 80) node.scrollIntoView?.({ block: 'start', behavior: 'smooth' });
			else target?.scrollIntoView?.({ block: 'nearest', behavior: 'smooth' });
		}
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
