import { derived, readable } from 'svelte/store';
import { todayIso } from '../logic/people';

// One timer while any relative label or calendar-day query is mounted.
export const clock = readable(new Date(), set => {
	if (typeof document === 'undefined') return;
	let timer: ReturnType<typeof setTimeout>;
	function refresh() {
		clearTimeout(timer);
		set(new Date());
		timer = setTimeout(refresh, 60000 - Date.now() % 60000);
	}
	refresh();
	document.addEventListener('visibilitychange', refresh);
	return () => {
		clearTimeout(timer);
		document.removeEventListener('visibilitychange', refresh);
	};
});
export const localDay = derived(clock, now => todayIso(now));
