<script lang="ts">
	import BrandMark from '#lib/components/BrandMark.svelte';
	// The page a household link opens (/join#code=…): who runs this server and what that means for the
	// person's records, then the person's own details and a passkey (or the password fallback on a
	// plain-HTTP LAN address), which found a household of their own. The recovery codes show once.
	// The code rides in the fragment: read once, then taken out of the address bar and history.
	import '#lib/components/pages2/pages2.css';
	import { onMount } from 'svelte';
	import { getHouseholdLink, joinBegin, joinFinish, joinPassword, type HouseholdLinkInfo } from '#lib/api';
	import { Loader, errText, tf } from '#lib/components/pages1/util.svelte';
	import { createPasskey } from '#lib/components/pages2/webauthn';
	import { i18n, setLang, t } from '#lib/i18n/index.svelte';
	import { codeFromHash, joinLang } from '#lib/logic/join';
	import LangPicker from '#lib/components/LangPicker.svelte';
	import RecoveryCodes from '#lib/components/pages2/RecoveryCodes.svelte';
	import { todayIso } from '#lib/logic/people';

	let code = $state('');
	let read = $state(false);
	const startLang = i18n.lang;
	const link = new Loader<HouseholdLinkInfo>();
	onMount(() => {
		code = codeFromHash(location.hash);
		read = true;
		if (location.hash) history.replaceState(history.state, '', location.pathname);
		if (code) link.run(() => getHouseholdLink(code));
	});
	let f = $state({ display_name: '', household_name: '', birth_date: '', sex_at_birth: '', country: 'ES', password: '' });
	let agreed = $state(false);
	let busy = $state(false);
	let error = $state<string | null>(null);
	let codes = $state<string[] | null>(null);
	let loginName = $state<string | null>(null);
	const today = todayIso();
	// the name and language the link suggests fill the form once; a language the visitor picks stays
	let named = false;
	$effect(() => {
		if (link.data && !named) {
			named = true;
			f.display_name = link.data.display_name;
			const lang = joinLang(link.data.locale, startLang, i18n.lang);
			if (lang !== i18n.lang) setLang(lang);
		}
	});

	const body = () => ({
		household_name: f.household_name.trim(),
		display_name: f.display_name.trim(),
		locale: i18n.lang,
		birth_date: f.birth_date || null,
		sex_at_birth: f.sex_at_birth || null,
		country: f.country.trim().toUpperCase() || null
	});
	function join(e: SubmitEvent) {
		e.preventDefault();
		busy = true;
		error = null;
		(async () => {
			try {
				const res = link.data?.passkeys_possible
					? await joinFinish(code, await createPasskey(await joinBegin(code, body())), navigator.platform || undefined)
					: await joinPassword(code, { ...body(), password: f.password });
				codes = res.recovery_codes;
				loginName = res.login_name;
			} catch (e) {
				error = e instanceof Error && e.message !== 'cancelled' ? errText(e) : t('i2_cancelled');
			} finally {
				busy = false;
			}
		})();
	}
	const s = $derived(link.data);
</script>

<div class="login">
	<div class="brand" style="justify-content:center">
		<div class="logo"><BrandMark /></div>
		<div><span class="own">Own</span>Health<small>{t('selfhosted')} · v{__APP_VERSION__}</small></div>
	</div>
	<div style="align-self:center"><LangPicker /></div>

	{#if !read}
		<div class="empty">{t('loading')}</div>
	{:else if !code}
		<div class="card"><div class="p2err" role="alert">{t('hj_nocode')}</div></div>
	{:else if link.error}
		<div class="card"><div class="p2err" role="alert">{t('hj_invalid')}</div></div>
	{:else if !s}
		<div class="empty">{t('loading')}</div>
	{:else if codes}
		<section class="card p2form" aria-labelledby="rc-h">
			<h1 id="rc-h">{t('i2_rc_t')}</h1>
			<div class="muted">{t('i2_rc_setup')}</div>
			{#if loginName}<div class="note" data-testid="join-login-name">{tf('hj_signin', { name: loginName })}</div>{/if}
			<RecoveryCodes {codes} person={f.display_name.trim()} household={f.household_name.trim() || f.display_name.trim()} />
			<!-- a full load: the app around it reads the new session, never the visit's signed-out state -->
			<a class="btn pri" href="/" data-sveltekit-reload>{t('i2_continue')}</a>
		</section>
	{:else}
		<form class="card p2form" onsubmit={join} aria-labelledby="hj-h">
			<h1 id="hj-h">{t('hj_t')}</h1>
			<div class="muted">{tf('hj_d', { operator: s.operator })}</div>
			<ul class="hj-terms">
				<li>{t('hj_own')}</li>
				<li>{tf('hj_not', { operator: s.operator })}</li>
				<li>{tf('hj_server', { operator: s.operator })}</li>
				<li>{t('hj_leave')}</li>
			</ul>
			<label>{t('i2_your_name')}<input class="p2in" bind:value={f.display_name} required maxlength="80" autocomplete="name" aria-describedby="hj-name-d" /></label>
			<div class="note" id="hj-name-d">{t('pid_hint_self')}</div>
			<label>{t('i2_hh_name')}<input class="p2in" bind:value={f.household_name} maxlength="80" placeholder={t('i2_hh_ph')} /></label>
			<div class="p2row">
				<label style="flex:1">{t('i2_birth')}<input class="p2in" type="date" min="1900-01-01" max={today} bind:value={f.birth_date} /></label>
				<label>{t('i2_sex')}
					<select class="p2in" bind:value={f.sex_at_birth}>
						<option value="">—</option><option value="female">{t('i2_sex_f')}</option><option value="male">{t('i2_sex_m')}</option><option value="unknown">{t('i2_sex_u')}</option>
					</select>
				</label>
				<label>{t('i2_country')}<input class="p2in" bind:value={f.country} maxlength="2" pattern={'[A-Za-z]{2}'} title={t('i2_country_t')} style="width:56px" /></label>
			</div>
			{#if !s.passkeys_possible}
				<label>{t('i2_pw_new')}<input class="p2in" type="password" bind:value={f.password} required minlength="12" autocomplete="new-password" /></label>
				<div class="note">{t('i2_pw_http')}</div>
			{/if}
			<label class="hj-agree"><input type="checkbox" bind:checked={agreed} required /> {t('hj_agree')}</label>
			{#if error}<div class="p2err" role="alert">{error}</div>{/if}
			<button class="btn pri" type="submit" disabled={busy || !agreed}>{s.passkeys_possible ? t('hj_make_pk') : t('hj_make_pw')}</button>
			<div class="note">{t('i2_setup_note')}</div>
		</form>
	{/if}
	<div class="dim" style="font-size:11px;text-align:center">{t('nodx')} · <span class="mono">{t('agpl')}</span></div>
</div>

<style>
	.login {
		max-width: 460px;
		margin: 6vh auto 0;
		padding: 0 12px;
		display: flex;
		flex-direction: column;
		gap: 14px;
	}
	.login .card {
		padding: 16px 18px;
	}
	.login h1 {
		margin: 0;
		font-size: 15px;
		font-weight: 620;
	}
	.login .btn {
		justify-content: center;
		padding: 7px 12px;
	}
	.hj-terms {
		margin: 0;
		padding-left: 18px;
		display: grid;
		gap: 6px;
		font-size: 12.5px;
	}
	.hj-agree {
		display: flex;
		gap: 8px;
		align-items: flex-start;
		font-size: 12.5px;
	}
</style>
