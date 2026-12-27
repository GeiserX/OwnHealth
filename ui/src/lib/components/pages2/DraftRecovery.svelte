<script lang="ts">
	// What became of a decision whose request broke off, or that the server refused because the row is another
	// one by now (logic/draft.ts). It looks by itself and only says what it found: the row takes the decision.
	// Until a look has answered it names neither the row nor the correction.
	import { errRaw, errText, tf } from '#lib/components/pages1/util.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import { changes, EDITED, isDraft, runs, type Draft, type Held } from '#lib/logic/draft';
	import { app } from '#lib/state/app.svelte';
	import { drafts } from '#lib/state/draft.svelte';
	import { untrack } from 'svelte';

	let { held, busy, ready, onrow, ondiscard, onlooked }: {
		held: Held;
		busy: boolean;
		/** Whether a report is read, when it is the one on screen: its rows take no decision before. */
		ready: (report: string | null) => boolean;
		/** Leads to the row, with the correction in its own form. */
		onrow: (draft: Draft) => void;
		/** The person gave the correction up: the row's form does not keep it either. */
		ondiscard: (draft: Draft) => void;
		/** The server answered: the list may be older than the answer. */
		onlooked: () => void;
	} = $props();

	const waits = $derived(runs(held));
	/** The draft once a look has answered: only then its row and its correction show. */
	const found = $derived(isDraft(held) && !waits && held.state !== 'unknown' ? held : null);
	const diff = $derived(found?.now ? changes(found.seen, found.now) : null);
	const typed = $derived(EDITED.filter(([field]) => found?.edits && field in found.edits).map(([field, key]) => ({ key, value: String(found?.edits?.[field] ?? '') || '—' })));

	// the pressed button goes away while the look runs, so the panel takes its focus
	let panel: HTMLElement | undefined = $state();
	async function look() {
		if (await drafts.look(held.n)) onlooked();
	}
	// a request that broke off, also one from before a sign-in
	$effect(() => {
		if (held.state === 'check' && !app.unauthenticated) untrack(() => void look());
	});
	// the answer came after the page that sent it was gone, so this page read its list before
	const late = $derived(held.state === 'saved');
	$effect(() => {
		if (late) untrack(onlooked);
	});
	// several panels: each says which row it is about, once a look has answered
	const label = $derived(!waits && held.state !== 'unknown' && held.name ? `${t('rv_title')}: ${held.name}` : t('rv_title'));
	const says = $derived(held.state === 'saved' ? 'i2_row_saved' : 'rv_' + held.state);
	function toRow(d: Draft) {
		// the button goes away when the row is another one by now, and the panel says so
		panel?.focus();
		onrow(d);
	}
	function again() {
		panel?.focus();
		void look();
	}
	function close() {
		if (isDraft(held)) ondiscard(held);
		drafts.close(held.n);
		document.getElementById('main')?.focus({ preventScroll: true });
	}
	// of several panels the first one keeps the focus
	const focusHere = (el: HTMLElement) => {
		if (!document.activeElement?.closest('[data-testid="draft"]')) el.focus();
	};
</script>

{#if held.state !== 'sending'}
	<div class="banner rv" role="group" aria-label={label} tabindex="-1" data-testid="draft" bind:this={panel} use:focusHere>
		<p role="status">
			{#if waits}{t('rv_looking')}
			{:else if held.state === 'gone' || held.state === 'unknown'}{t('rv_' + held.state)}
			{:else}{tf(says, { name: held.name })}{#if held.state === 'accepted' && typed.length}{' '}{t('rv_unconfirmed')}{/if}{/if}
		</p>
		{#if found?.refused}<p class="p2err" title={errRaw(found.refused)}>{errText(found.refused)}</p>{/if}
		{#if diff}
			<ul>
				{#each diff.lines as l (l.key)}<li>{t(l.key)}: {l.before || '—'} → <b>{l.after || '—'}</b></li>{/each}
				{#if diff.other}<li>{t('rv_other')}</li>{/if}
			</ul>
		{/if}
		{#if typed.length}<p class="muted">{t('rv_yours')} {typed.map((f) => `${t(f.key)}: ${f.value}`).join(' · ')}</p>{/if}
		{#if !waits}
			<span class="p2row">
				{#if held.state === 'unknown'}<button class="btn sm" disabled={busy} onclick={again}>{t('rv_check')}</button>{/if}
				{#if found && found.state !== 'accepted'}<button class="btn sm" disabled={busy || !ready((found.now ?? found.seen).document_id)} onclick={() => toRow(found)}>{t('rv_row')}</button>{/if}
				<button class="btn sm" disabled={busy} onclick={close}>{t(isDraft(held) && held.state !== 'accepted' ? 'i2_discard' : 'nt_close')}</button>
			</span>
		{/if}
	</div>
{/if}

<style>
	.rv {
		display: grid;
		gap: 6px;
		font-size: 12px;
	}
	p,
	ul {
		margin: 0;
	}
	ul {
		padding-left: 18px;
	}
</style>
