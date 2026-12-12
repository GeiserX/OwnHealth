<script lang="ts">
	import { setProfile } from '#lib/state/app.svelte';
	import { personLabel } from '#lib/logic/people';
	import { getMe } from '#lib/api/core';
	import { failure } from '#lib/logic/loader';
	// Honest empty state for a card or page whose data did not arrive: says so, never fills in.
	// A scope denial is a fixed fact, not an outage: it says the view is not shared and offers no retry.
	// An ended session is not an outage either: it offers the sign-in, never a retry that cannot work.
	import { ApiError } from '#lib/api/core';
	import { t } from '#lib/i18n/index.svelte';
	import { app } from '#lib/state/app.svelte';
	import { errCode, tf } from './util.svelte';

	let { error, onretry }: { error: unknown; onretry?: () => void } = $props();
	const failureKind = $derived(error instanceof ApiError ? failure(error.status, error.code) : 'failed');
	let choices = $state<typeof app.me>(null);
	let refreshFailed = $state(false);
	let retries = $state(0);
	$effect(() => {
		void retries;
		if (failureKind !== 'revoked') return;
		let active = true;
		refreshFailed = false;
		getMe().then(me => { if (active) choices = me; }).catch(() => { if (active) refreshFailed = true; });
		return () => { active = false; };
	});
</script>

<div class="empty" role="status">
	{#if failureKind === 'withheld' || failureKind === 'revoked'}
		<b>🔒 {t('h1_noaccess')}</b><br />
		<span class="dim">{t('h1_noaccess_d')}</span>
		{#if failureKind === 'revoked'}
			{#if refreshFailed}<button class="btn" onclick={() => retries++}>{t('retry')}</button>
			{:else if choices}
				{#each choices.profiles as p (p.id)}
					<button class="btn" onclick={() => { setProfile(p.slug); location.assign('/'); }}>{tf('h1_show', {name: personLabel(p, choices.profiles)})}</button>
				{:else}<span class="dim">{t('h1_noprofile')}</span>{/each}
			{/if}
		{/if}
	{:else if failureKind === 'ended'}
		<b>{t('session_t')}</b><br />
		<span class="dim">{t('session_d')}</span><br />
		<button class="btn sm pri" style="margin-top:8px" onclick={() => (app.unauthenticated = true)}>{t('session_btn')}</button>
	{:else}
		<b>{t('h1_na')}</b><br />
		<span class="dim">{tf('h1_na_d', { code: errCode(error) })}</span>
		{#if onretry}<br /><button class="btn sm" style="margin-top:8px" onclick={onretry}>{t('retry')}</button>{/if}
	{/if}
</div>
