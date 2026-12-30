<script lang="ts">
	// The language picker: one small button that names the current language and opens a menu with
	// every registry language (langs.ts) under its own name. Keyboard: Enter or Space on the button
	// opens the menu on the current language, ArrowDown/ArrowUp open on the first/last one, the
	// arrows move, Enter or Space picks, Escape closes and the focus returns to the button.
	import { tick } from 'svelte';
	import { i18n, setLang, t } from '#lib/i18n/index.svelte';
	import { LANGS, type Lang } from '#lib/i18n/langs';

	let open = $state(false);
	let failed = $state(false);
	let root = $state<HTMLElement>();
	let btn = $state<HTMLButtonElement>();
	let opts: HTMLButtonElement[] = [];

	const current = $derived(LANGS.find((l) => l.code === i18n.lang) ?? LANGS[0]);

	async function show(at: 'current' | 'first' | 'last' = 'current') {
		open = true;
		failed = false;
		await tick();
		const i = at === 'first' ? 0 : at === 'last' ? opts.length - 1 : LANGS.findIndex((l) => l.code === i18n.lang);
		opts[Math.max(0, i)]?.focus();
	}
	function close(refocus = false) {
		open = failed = false;
		if (refocus) btn?.focus();
	}
	async function pick(code: Lang) {
		close(true);
		const done = await setLang(code);
		// a later pick took over, and says itself how it went
		if (done !== 'replaced') failed = done === 'failed';
	}
	function onBtnKey(e: KeyboardEvent) {
		if (e.key === 'ArrowDown') {
			e.preventDefault();
			show('first');
		} else if (e.key === 'ArrowUp') {
			e.preventDefault();
			show('last');
		} else if (e.key === 'Escape' && (open || failed)) close(true);
	}
	function onMenuKey(e: KeyboardEvent) {
		const i = opts.findIndex((o) => o === document.activeElement);
		if (e.key === 'Escape') {
			e.preventDefault();
			close(true);
		} else if (e.key === 'ArrowDown') {
			e.preventDefault();
			opts[(i + 1) % opts.length]?.focus();
		} else if (e.key === 'ArrowUp') {
			e.preventDefault();
			opts[(i - 1 + opts.length) % opts.length]?.focus();
		} else if (e.key === 'Home') {
			e.preventDefault();
			opts[0]?.focus();
		} else if (e.key === 'End') {
			e.preventDefault();
			opts[opts.length - 1]?.focus();
		} else if (e.key === 'Tab') close();
	}
	function onWindowClick(e: MouseEvent) {
		if ((open || failed) && root && !root.contains(e.target as Node)) close();
	}
</script>

<svelte:window onclick={onWindowClick} />

<div class="lpick" bind:this={root}>
	<button
		bind:this={btn}
		class="lbtn"
		type="button"
		aria-haspopup="menu"
		aria-expanded={open}
		aria-label="{t('lang_label')}: {current.name}"
		title={t('lang_label')}
		onclick={() => (open ? close() : show())}
		onkeydown={onBtnKey}
	>
		<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" aria-hidden="true">
			<circle cx="12" cy="12" r="9" />
			<path d="M3 12h18M12 3c2.7 2.6 4 5.7 4 9s-1.3 6.4-4 9c-2.7-2.6-4-5.7-4-9s1.3-6.4 4-9z" />
		</svg>
		<span>{current.label}</span>
		<svg class="chev" width="9" height="9" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4" aria-hidden="true"><path d="m6 9 6 6 6-6" /></svg>
	</button>
	{#if open}
		<div class="lmenu" role="menu" tabindex="-1" aria-label={t('lang_label')} onkeydown={onMenuKey}>
			{#each LANGS as l, i (l.code)}
				<button
					bind:this={opts[i]}
					type="button"
					role="menuitemradio"
					aria-checked={l.code === i18n.lang}
					lang={l.code}
					class:on={l.code === i18n.lang}
					onclick={() => pick(l.code)}
				>
					<span class="tick" aria-hidden="true">
						{#if l.code === i18n.lang}<svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.6"><path d="m4 12 5 5L20 6" /></svg>{/if}
					</span>{l.name}
				</button>
			{/each}
		</div>
	{:else if failed}
		<div class="lmenu lfail" role="alert">{t('lg_failed')}</div>
	{/if}
</div>

<style>
	.lpick {
		position: relative;
		display: inline-flex;
	}
	.lbtn {
		display: inline-flex;
		align-items: center;
		gap: 5px;
		background: none;
		border: 1px solid var(--line2);
		border-radius: 8px;
		padding: 4px 8px;
		font-size: 12px;
		color: var(--text);
	}
	.lbtn:hover {
		background: var(--hover);
	}
	.lbtn .chev {
		transition: transform 0.12s;
	}
	.lbtn[aria-expanded='true'] .chev {
		transform: rotate(180deg);
	}
	.lmenu {
		position: absolute;
		top: calc(100% + 5px);
		right: 0;
		z-index: 60;
		min-width: 150px;
		background: var(--raised);
		border: 1px solid var(--line2);
		border-radius: 9px;
		padding: 4px;
		box-shadow: 0 8px 24px rgba(0, 0, 0, 0.45);
		display: flex;
		flex-direction: column;
	}
	.lfail {
		width: max-content;
		max-width: 240px;
		padding: 8px 10px;
		font-size: 12px;
	}
	.lmenu button {
		display: flex;
		align-items: center;
		gap: 7px;
		width: 100%;
		background: none;
		border: 0;
		border-radius: 6px;
		padding: 6px 9px;
		font-size: 12.5px;
		color: var(--text);
		text-align: left;
	}
	.lmenu button:hover,
	.lmenu button:focus-visible {
		background: var(--hover);
	}
	.lmenu button.on {
		color: var(--accent);
	}
	.lmenu .tick {
		width: 12px;
		flex: none;
		display: inline-flex;
	}
</style>
