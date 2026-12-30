<script lang="ts">
	import { appForm } from '#lib/actions/appForm';
	import BrandMark from '#lib/components/BrandMark.svelte';
	// Log in, or set up the first owner on a fresh install. Passkeys where the address allows them
	// (https or localhost); the password fallback only on a plain-HTTP LAN address; a recovery code
	// when the passkey is lost. After setup the recovery codes are shown once.
	import '#lib/components/pages2/pages2.css';
	import { getAuthState, loginBegin, loginFinish, passwordLogin, recoveryLogin, setupBegin, setupFinish, setupPassword } from '#lib/api';
	import { ApiError } from '#lib/api/core';
	import type { AuthState } from '#lib/api/types';
	import { Loader, errText } from '#lib/components/pages1/util.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import LangPicker from '#lib/components/LangPicker.svelte';
	import RecoveryCodes from './RecoveryCodes.svelte';
	import { todayIso } from '#lib/logic/people';
	import { createPasskey, usePasskey } from './webauthn';
	import CountrySelect from '#lib/components/CountrySelect.svelte';
	import { browserCountry } from '#lib/logic/country';

	let { ondone = () => location.reload() }: { ondone?: () => void | Promise<void> } = $props();

	const st = new Loader<AuthState>();
	$effect(() => {
		st.run(getAuthState);
	});
	let mode = $state<'main' | 'recovery'>('main');
	let busy = $state(false);
	let error = $state<string | null>(null);
	let codes = $state<string[] | null>(null);
	let f = $state({ household_name: '', display_name: '', birth_date: '', sex_at_birth: '', country: browserCountry(navigator.languages), password: '' });
	let login = $state({ name: '', password: '', code: '' });
	const today = todayIso();

	async function run(fn: () => Promise<void>) {
		busy = true;
		error = null;
		try {
			await fn();
		} catch (e) {
			error = e instanceof Error && e.message !== 'cancelled' ? errText(e) : t('i2_cancelled');
		} finally {
			busy = false;
		}
	}
	// The sign-in worked and used up its code. What follows can fail on its own (the page reads who is signed in),
	// so only that is tried again. An answer that there is no session leads back to the form.
	let entered = $state(false);
	async function finish() {
		entered = true;
		try {
			await ondone();
		} catch (e) {
			if (e instanceof ApiError && e.status === 401) entered = false;
			throw e;
		}
	}
	const focusHere = (el: HTMLElement) => el.focus();
	const setupBody = () => ({
		household_name: f.household_name.trim(),
		display_name: f.display_name.trim(),
		locale: i18n.lang,
		birth_date: f.birth_date || null,
		sex_at_birth: f.sex_at_birth || null,
		country: f.country.trim().toUpperCase() || null
	});
	function setup(e: SubmitEvent) {
		e.preventDefault();
		run(async () => {
			const res = st.data?.passkeys_possible
				? await setupFinish(await createPasskey(await setupBegin(setupBody())), navigator.platform || undefined)
				: await setupPassword({ ...setupBody(), password: f.password });
			codes = res.recovery_codes;
		});
	}
	const withPasskey = () => run(async () => {
		await loginFinish(await usePasskey(await loginBegin()));
		await finish();
	});
	function withPassword(e: SubmitEvent) {
		e.preventDefault();
		run(async () => {
			await passwordLogin(login.name, login.password);
			await finish();
		});
	}
	function withCode(e: SubmitEvent) {
		e.preventDefault();
		run(async () => {
			await recoveryLogin(login.code.trim());
			await finish();
		});
	}
	const s = $derived(st.data);
	// Each form starts clean: an error belongs to the form that made it, and a name and password typed
	// before switching to a recovery code are dropped, so the browser has no failed login to offer to save.
	function switchTo(m: 'main' | 'recovery') {
		mode = m;
		error = null;
		login = { name: '', password: '', code: '' };
	}
</script>

<div class="login">
	<div class="brand" style="justify-content:center">
		<div class="logo"><BrandMark /></div>
		<div><span class="own">Own</span>Health<small>{t('selfhosted')} · v{__APP_VERSION__}</small></div>
	</div>
	<div style="align-self:center"><LangPicker /></div>

	{#if st.error}
		<div class="card"><div class="p2err" role="alert" title={st.error.message}>{errText(st.error)}</div></div>
	{:else if !s}
		<div class="empty">{t('loading')}</div>
	{:else if entered}
		<section class="card p2form" aria-labelledby="en-h">
			<h1 id="en-h">{t('login')}</h1>
			{#if error}
				<div class="p2err" role="alert">{t('li_unread')} {error}</div>
				<button class="btn pri" onclick={() => run(finish)} use:focusHere>{t('retry')}</button>
			{:else}
				<div class="muted" role="status">{t('loading')}</div>
			{/if}
		</section>
	{:else if codes}
		<section class="card p2form" aria-labelledby="rc-h">
			<h1 id="rc-h">{t('i2_rc_t')}</h1>
			<div class="muted">{t('i2_rc_setup')}</div>
			<RecoveryCodes {codes} person={f.display_name.trim()} household={f.household_name.trim()} />
			<button class="btn pri" onclick={ondone}>{t('i2_continue')}</button>
		</section>
	{:else if s.setup_needed}
		<form use:appForm class="card p2form" onsubmit={setup} aria-labelledby="su-h">
			<h1 id="su-h">{t('i2_setup_t')}</h1>
			<div class="muted">{t('i2_setup_d')}</div>
			<label>{t('i2_your_name')}<input class="p2in" bind:value={f.display_name} required maxlength="80" autocomplete="username" aria-describedby="su-name-d" /></label>
			<div class="note" id="su-name-d">{t('pid_hint_self')}</div>
			<label>{t('i2_hh_name')}<input autocomplete="off" class="p2in" bind:value={f.household_name} maxlength="80" placeholder={t('i2_hh_ph')} /></label>
			<div class="su-row">
				<label>{t('i2_birth')}<input class="p2in" type="date" min="1900-01-01" max={today} bind:value={f.birth_date} /></label>
				<label>{t('i2_sex')}
					<select class="p2in" bind:value={f.sex_at_birth}>
						<option value="">—</option><option value="female">{t('i2_sex_f')}</option><option value="male">{t('i2_sex_m')}</option><option value="unknown">{t('i2_sex_u')}</option>
					</select>
				</label>
				<label class="su-country">{t('i2_country')}<CountrySelect bind:value={f.country} /></label>
			</div>
			{#if !s.passkeys_possible}
				<label>{t('i2_pw_new')}<input class="p2in" type="password" bind:value={f.password} required minlength="12" autocomplete="new-password" /></label>
				<div class="note">{t('i2_pw_http')}</div>
			{/if}
			{#if error}<div class="p2err" role="alert">{error}</div>{/if}
			<button class="btn pri" type="submit" disabled={busy}>{s.passkeys_possible ? t('i2_setup_pk') : t('i2_setup_pw')}</button>
			<div class="note">{t('i2_setup_note')}</div>
		</form>
	{:else if s.user && s.auth_kind}
		<section class="card p2form">
			<h1>{t('i2_signed_in')} {s.user.display_name}</h1>
			<a class="btn pri" href="/">{t('nav_dash')}</a>
		</section>
	{:else if mode === 'recovery'}
		<form use:appForm class="card p2form" onsubmit={withCode} aria-labelledby="rec-h">
			<h1 id="rec-h">{t('i2_rc_use')}</h1>
			<div class="muted">{t('i2_rc_use_d')}</div>
			<label>{t('i2_rc_code')}<input class="p2in mono" bind:value={login.code} required autocomplete="one-time-code" /></label>
			{#if error}<div class="p2err" role="alert">{error}</div>{/if}
			<button class="btn pri" type="submit" disabled={busy}>{t('login')}</button>
			<button class="btn" type="button" onclick={() => switchTo('main')}>{t('i2_back')}</button>
		</form>
	{:else}
		<section class="card p2form" aria-labelledby="li-h">
			<h1 id="li-h">{t('login')}</h1>
			{#if s.passkeys_possible}
				<button class="btn pri" onclick={withPasskey} disabled={busy}>{t('i2_login_pk')}</button>
			{/if}
			{#if s.password_allowed}
				<form use:appForm class="p2form" onsubmit={withPassword}>
					<label>{t('i2_your_name')}<input class="p2in" bind:value={login.name} required autocomplete="username" /></label>
					<label>{t('i2_pw')}<input class="p2in" type="password" bind:value={login.password} required autocomplete="current-password" /></label>
					<button class="btn pri" type="submit" disabled={busy}>{t('login')}</button>
				</form>
			{/if}
			{#if s.oidc.enabled}<a class="btn" href="/api/auth/oidc/login">{s.oidc.label ?? 'OIDC'}</a>{/if}
			{#if error}<div class="p2err" role="alert">{error}</div>{/if}
			<button class="btn" onclick={() => switchTo('recovery')}>{t('i2_rc_use')}</button>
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
	/* Birth date, sex and country keep their widths whatever is chosen: the row never jumps. */
	.su-row {
		display: grid;
		grid-template-columns: minmax(0, 1fr) minmax(0, 1fr);
		gap: 8px;
		align-items: start;
	}
	.su-row label {
		display: grid;
		gap: 3px;
		min-width: 0;
	}
	/* The country by name needs the whole row. */
	.su-row .su-country {
		grid-column: 1 / -1;
	}
	.su-row :global(.p2in) {
		width: 100%;
		box-sizing: border-box;
	}
</style>
