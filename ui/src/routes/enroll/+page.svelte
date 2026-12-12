<script lang="ts">
	import { appForm } from '#lib/actions/appForm';
	import { app, clearSession, refreshSession } from '#lib/state/app.svelte';
	import { getMe } from '#lib/api/core';
	import BrandMark from '#lib/components/BrandMark.svelte';
	// The page an invite link opens (/enroll?code=…): who the invite is for, then a passkey (or the
	// password fallback on a plain-HTTP LAN address, or OIDC), then the recovery codes once.
	import '#lib/components/pages2/pages2.css';
	import { page } from '$app/state';
	import { enrollBegin, enrollFinish, enrollPassword, getInvite, type InviteInfo } from '#lib/api';
	import { Loader, errText, tf } from '#lib/components/pages1/util.svelte';
	import { createPasskey } from '#lib/components/pages2/webauthn';
	import { t } from '#lib/i18n/index.svelte';
	import LangPicker from '#lib/components/LangPicker.svelte';
	import RecoveryCodes from '#lib/components/pages2/RecoveryCodes.svelte';

	const code = $derived(page.url.searchParams.get('code') ?? '');
	const inv = new Loader<InviteInfo>();
	$effect(() => {
		const c = code;
		if (c) inv.run(() => getInvite(c));
	});
	let pw = $state('');
	let busy = $state(false);
	let error = $state<string | null>(null);
	let codes = $state<string[] | null>(null);

	async function run(fn: () => Promise<{ recovery_codes: string[] }>) {
		busy = true;
		error = null;
		try {
			codes = (await fn()).recovery_codes;
			clearSession();
			app.unauthenticated = false;
			app.loading = true;
			try {
				await refreshSession(getMe);
			} catch (e) {
				app.error = errText(e);
			} finally {
				app.loading = false;
			}
		} catch (e) {
			error = e instanceof Error && e.message !== 'cancelled' ? errText(e) : t('i2_cancelled');
		} finally {
			busy = false;
		}
	}
	const withPasskey = () => run(async () => enrollFinish(code, await createPasskey(await enrollBegin(code)), navigator.platform || undefined));
	function withPassword(e: SubmitEvent) {
		e.preventDefault();
		run(() => enrollPassword(code, pw));
	}
	const s = $derived(inv.data);
</script>

<div class="login">
	<div class="brand" style="justify-content:center">
		<div class="logo"><BrandMark /></div>
		<div><span class="own">Own</span>Health<small>{t('selfhosted')} · v{__APP_VERSION__}</small></div>
	</div>
	<div style="align-self:center"><LangPicker /></div>

	{#if !code}
		<div class="card"><div class="p2err" role="alert">{t('en_nocode')}</div></div>
	{:else if inv.error}
		<div class="card"><div class="p2err" role="alert">{t('en_invalid')}</div></div>
	{:else if !s}
		<div class="empty">{t('loading')}</div>
	{:else if codes}
		<section class="card p2form" aria-labelledby="rc-h">
			<h1 id="rc-h">{t('i2_rc_t')}</h1>
			<div class="muted">{t('i2_rc_setup')}</div>
			<RecoveryCodes {codes} person={s.display_name} household={s.household} />
			<a class="btn pri" href="/">{t('i2_continue')}</a>
		</section>
	{:else}
		<section class="card p2form" aria-labelledby="en-h">
			<h1 id="en-h">{tf('en_t', { name: s.display_name })}</h1>
			<div class="muted">{tf('en_d', { hh: s.household })}{s.claims_profile ? ' ' + t('en_claims') : ''}</div>
			{#if s.passkeys_possible}
				<button class="btn pri" onclick={withPasskey} disabled={busy}>{t('en_pk')}</button>
			{/if}
			{#if s.password_allowed}
				<form use:appForm class="p2form" onsubmit={withPassword}>
					<!-- the login this password belongs to, for the browser's password manager -->
					<input type="text" autocomplete="username" value={s.display_name} readonly hidden />
					<label>{t('i2_pw_new')}<input class="p2in" type="password" bind:value={pw} required minlength="12" autocomplete="new-password" /></label>
					<div class="note">{t('i2_pw_http')}</div>
					<button class="btn pri" type="submit" disabled={busy}>{t('en_pw')}</button>
				</form>
			{/if}
			{#if s.oidc}<a class="btn" href="/api/auth/oidc/login?mode=enroll&invite={encodeURIComponent(code)}">OIDC</a>{/if}
			{#if error}<div class="p2err" role="alert">{error}</div>{/if}
		</section>
	{/if}
	<div class="dim" style="font-size:11px;text-align:center">{t('nodx')} · <span class="mono">{t('agpl')}</span></div>
</div>

<style>
	.login {
		max-width: 420px;
		margin: 6vh auto 0;
		display: flex;
		flex-direction: column;
		gap: 14px;
	}
	.login .card {
		padding: 16px 18px;
	}
	/* Each state of the card is the page itself, so its title is the page's h1, at the card-title size. */
	.login h1 {
		margin: 0;
		font-size: 15px;
		font-weight: 620;
	}
	.login .btn {
		justify-content: center;
		padding: 7px 12px;
	}
</style>
