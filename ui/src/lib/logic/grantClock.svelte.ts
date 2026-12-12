// Re-evaluate at the nearest deadline, including after the browser suspends a tab.
export function grantClock(grants: () => readonly {expires_at: string | null}[]) {
	let now = $state(Date.now());
	$effect(() => {
		const tick = () => { now = Date.now(); };
		const next = Math.min(...grants().map(g => Date.parse(g.expires_at ?? '')).filter(end => end > now));
		const timer = setTimeout(tick, Math.min(60_000, Math.max(1, next - Date.now())));
		document.addEventListener('visibilitychange', tick);
		return () => {
			clearTimeout(timer);
			document.removeEventListener('visibilitychange', tick);
		};
	});
	return () => now;
}
