<script lang="ts">
	// Host another household: only the person who set up the server sees this card (the list answers 403
	// to anyone else, and then the card is not shown). A link founds a household of its own for the
	// person who opens it first: their own login, profiles, access and agent tokens, which this household
	// never sees, and which never see this one.
	import { cancelHouseholdLink, listHouseholdLinks, makeHouseholdLink, type HouseholdLink } from '#lib/api';
	import { ApiError } from '#lib/api/core';
	import { withStepUp } from '#lib/components/pages2/stepup.svelte';
	import { errRaw, errText, tf } from '#lib/components/pages1/util.svelte';
	import { copyText } from '#lib/logic/inbox';
	import { localDay } from '#lib/logic/transfer';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { LANGS } from '#lib/i18n/langs';

	// null: not the operator (or not known yet), so the card stays hidden
	let links = $state<HouseholdLink[] | null>(null);
	let busy = $state(false);
	let error = $state<{ text: string; raw: string } | null>(null);
	let f = $state({ display_name: '', locale: i18n.lang });
	let made = $state<{ name: string; url: string; days: number } | null>(null);
	let copied = $state<boolean | null>(null);
	let urlEl: HTMLElement | undefined = $state();

	async function load() {
		try {
			links = (await listHouseholdLinks()).enrollments;
		} catch (e) {
			if (!(e instanceof ApiError && e.status === 403)) error = { text: errText(e), raw: errRaw(e) };
			links = null;
		}
	}
	$effect(() => {
		load();
	});

	async function act(fn: () => Promise<void>) {
		busy = true;
		error = null;
		try {
			await withStepUp(fn);
		} catch (e) {
			error = { text: errText(e), raw: errRaw(e) };
		} finally {
			busy = false;
		}
	}
	function make(e: SubmitEvent) {
		e.preventDefault();
		act(async () => {
			const name = f.display_name.trim();
			const r = await makeHouseholdLink({ display_name: name, locale: f.locale });
			made = { name, url: r.url, days: r.expires_in_days };
			copied = null;
			f = { ...f, display_name: '' };
			await load();
		});
	}
	const cancel = (id: string) =>
		act(async () => {
			await cancelHouseholdLink(id);
			await load();
		});
	async function copy(text: string) {
		copied = await copyText(typeof navigator === 'undefined' ? null : navigator.clipboard, text, urlEl);
	}
</script>

{#if links}
	<section class="card p2form" style="margin-bottom:12px" aria-labelledby="hx-h">
		<h3 id="hx-h">{t('hx_t')}<span class="r">{t('hx_r')}</span></h3>
		<div class="note">{t('hx_d')}</div>
		<form class="p2row" onsubmit={make}>
			<label style="flex:1;min-width:180px">{t('hx_name')}<input class="p2in" bind:value={f.display_name} required maxlength="80" /></label>
			<label>{t('fm_lang')}
				<select class="p2in" bind:value={f.locale}>{#each LANGS as l (l.code)}<option value={l.code}>{l.name}</option>{/each}</select>
			</label>
			<button class="btn pri" type="submit" disabled={busy} style="align-self:flex-end">{t('hx_make')}</button>
		</form>
		{#if made}
			<div aria-live="polite" class="p2form">
				<div><b>{tf('hx_done', { name: made.name })}</b> <span class="muted">{tf('hx_exp', { n: made.days })}</span></div>
				<div class="p2secret" data-testid="household-link-url" bind:this={urlEl}>{made.url}</div>
				<div class="note" style="color:var(--watch)">{t('hx_once')}</div>
				{#if copied === false}<div class="note" role="alert" style="color:var(--watch)">{t('fm_copy_hand')}</div>{/if}
				<div class="p2row"><button class="btn" onclick={() => made && copy(made.url)}>{copied ? t('fm_copied') : t('fm_copy')}</button><button class="btn" onclick={() => (made = null)}>{t('fm_inv_close')}</button></div>
			</div>
		{/if}
		<div class="note">{t('hx_trust')}</div>
		<h4 style="margin:4px 0 0;font-size:12.5px">{t('hx_open')}</h4>
		{#if links.length === 0}
			<div class="muted" style="font-size:12px">{t('hx_none')}</div>
		{:else}
			<ul class="hx-list">
				{#each links as l (l.id)}
					<li>
						<span>{l.display_name} <span class="muted">{tf('hx_until', { date: localDay(l.expires_at) })}</span></span>
						<button class="btn" onclick={() => cancel(l.id)} disabled={busy} aria-label={tf('hx_cancel_for', { name: l.display_name })}>{t('hx_cancel')}</button>
					</li>
				{/each}
			</ul>
		{/if}
		{#if error}<div class="p2err" role="alert" title={error.raw}>{error.text}</div>{/if}
	</section>
{:else if error}
	<div class="p2err" role="alert" title={error.raw}>{error.text}</div>
{/if}

<style>
	.hx-list {
		list-style: none;
		margin: 0;
		padding: 0;
		display: grid;
		gap: 6px;
	}
	.hx-list li {
		display: flex;
		flex-wrap: wrap;
		gap: 8px;
		align-items: center;
		justify-content: space-between;
		font-size: 12.5px;
	}
</style>
