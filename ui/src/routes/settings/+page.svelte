<script lang="ts">
	import { personLabel, RELATIONSHIPS } from '#lib/logic/people';
	import { grantClock } from '#lib/logic/grantClock.svelte';
	import { activeGrant, lockChoices } from '#lib/logic/grants';
	import GrantEditor from './GrantEditor.svelte';
	import { appForm } from '#lib/actions/appForm';
	// Settings: your passkeys and recovery codes, and for each profile you manage its personal details
	// (name, birth date, sex at birth, country), its locks, the two sensitive-genome switches, and who has
	// access (grants). Changes that widen access, and corrections of the personal details, need step-up.
	import { tick } from 'svelte';
	import '#lib/components/pages2/pages2.css';
	import {
		addPasskeyBegin,
		addPasskeyFinish,
		deleteGrant,
		deleteProfile,
		exportProfile,
		getMe,
		getAuthState,
		getHousehold,
		listPasskeys,
		newRecoveryCodes,
		putGrant,
		putLocks,
		putSensitive,
		removePasskey,
		ApiError
	} from '#lib/api';
	import { p as profilePath, put } from '#lib/api/core';
	import type { AuthState, Household, PasskeyOut, Scope } from '#lib/api/types';
	import ConfirmRow from '#lib/components/ConfirmRow.svelte';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { Loader, errRaw, errText, scopeText, tf, tp } from '#lib/components/pages1/util.svelte';
	import Switch from '#lib/components/pages2/Switch.svelte';
	import ConnectedApps from '#lib/components/inbox/ConnectedApps.svelte';
	import ClinvarSwitch from '#lib/components/ClinvarSwitch.svelte';
	import DueAnswers from '#lib/components/DueAnswers.svelte';
	import RecoveryCodes from '#lib/components/pages2/RecoveryCodes.svelte';
	import CalendarFeed from './CalendarFeed.svelte';
	import { ago, day, stamp } from '#lib/components/pages2/fmt';
	import { withStepUp } from '#lib/components/pages2/stepup.svelte';
	import { createPasskey } from '#lib/components/pages2/webauthn';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import { t } from '#lib/i18n/index.svelte';
	import { around, deletedNoteKeys, identityNameProblem, lastSignIn, nameTaken, todayIso } from '#lib/logic/people';
	import { app, setProfile } from '#lib/state/app.svelte';

	const auth = new Loader<AuthState>();
	const keys = new Loader<PasskeyOut[]>();
	const hh = new Loader<Household>();
	const now = grantClock(() => hh.data?.grants ?? []);
	let majority = $state<number | undefined>();
	let ageRequest = $state<number>();
	function changeAge() {
		const age = ageRequest;
		if (!age) return;
		ageRequest = undefined;
		act('age', async () => {
			await put('/household/settings', {age_of_majority:age});
			majority = undefined;
			await refreshMe();
		});
	}
	let codes = $state<string[] | null>(null);
	// The error sits next to what failed: 'pk' passkeys, 'rc' recovery codes, 'grants', or a profile slug.
	let error = $state<{ where: string; text: string; raw: string } | null>(null);
	let busy = $state(false);
	// Which two-step confirm is open: 'rc', 'pk:<id>' or 'g:<user>:<profile>'.
	let confirming = $state<string | null>(null);

	const loadAll = () => {
		auth.run(getAuthState);
		keys.run(async () => (await listPasskeys()).items);
		hh.run(getHousehold);
	};
	$effect(loadAll);

	async function act(where: string, fn: () => Promise<unknown>, reload = true) {
		busy = true;
		error = null;
		try {
			await withStepUp(fn);
			confirming = null;
			if (reload) loadAll();
		} catch (e) {
			error = { where, text: errText(e), raw: errRaw(e) };
			// Reconcile the displayed permissions after a rejected change.
			if (reload) loadAll();
		} finally {
			busy = false;
		}
	}
	const addKey = () => act('pk', async () => addPasskeyFinish(await createPasskey(await addPasskeyBegin()), navigator.platform || undefined));
	const noCodes = $derived(!codes && auth.data?.user?.recovery_codes_left === 0);
	// The new codes are what is left now; focus moves to them, since the button that had it is replaced.
	let codesEl: HTMLElement | undefined = $state();
	const codesLeft = $derived(codes ? codes.length : auth.data?.user?.recovery_codes_left);
	const regen = () =>
		act('rc', async () => {
			codes = (await newRecoveryCodes()).recovery_codes;
			await tick();
			codesEl?.focus();
		}, false);
	function signOut() {
		app.logout = 'pending';
	}
	const managed = $derived(((hh.data?.profiles ?? []) as HhProfile[]).filter((p) => p.can_manage));
	const profileName = (slug: string) => {
		const p = hh.data?.profiles.find(p => p.slug === slug);
		return p && hh.data ? personLabel(p, hh.data.profiles) : slug;
	};
	const mine = $derived(hh.data?.members.find((m) => m.is_me));
	// Removing this passkey leaves only the recovery codes when there is no password and no single sign-on.
	const lastKey = $derived(lastSignIn(keys.data?.length ?? 0, !!mine?.logins?.password, !!auth.data?.user?.oidc_linked));
	const member = (id: string) => hh.data?.members.find((m) => m.user_id === id)?.display_name ?? id.slice(0, 8);
	const me = $derived(hh.data?.members.find((m) => m.is_me)?.user_id);
	const editableGrants = $derived((hh.data?.grants ?? []).filter((g) => g.role !== 'owner' && g.user_id !== me && managed.some((p) => p.slug === g.profile)));
	// A new grant for a member who has none on that profile yet.
	let ng = $state({ user_id: '', profile: '' });
	const others = $derived((hh.data?.members ?? []).filter((m) => !m.is_me));
	const hasGrant = (u: string, slug: string) => (hh.data?.grants ?? []).some((g) => g.user_id === u && g.profile === slug);
	const freeProfiles = $derived(managed.filter((p) => ng.user_id && !hasGrant(ng.user_id, p.slug)));
	function saveGrant(body: Parameters<typeof putGrant>[0]) {
		act('grants', async () => {
			await putGrant(body);
			ng = { user_id: '', profile: '' };
		});
	}
	// Full export, saved through a temporary link so the browser downloads the zip.
	const download = (slug: string) =>
		act(slug, async () => {
			const { blob, filename } = await exportProfile(slug);
			const a = document.createElement('a');
			a.href = URL.createObjectURL(blob);
			a.download = filename;
			document.body.appendChild(a);
			a.click();
			a.remove();
			setTimeout(() => URL.revokeObjectURL(a.href), 1000);
		}, false);
	// Delete a profile: type its short name to confirm, then step-up.
	let deleting = $state<string | null>(null);
	let confirmSlug = $state('');
	// The name of the profile just deleted: its card is gone, so a line above the cards says it went.
	let deletedName = $state<string | null>(null);
	let deletedNotes = $state<ReturnType<typeof deletedNoteKeys>>([]);
	// The notices sit at the top of the column and the deleted card took the focus with it: focus moves
	// to them, which also brings them into view.
	let deletedEl: HTMLElement | undefined = $state();
	function removeProfile(e: SubmitEvent, slug: string) {
		e.preventDefault();
		const name = profileName(slug);
		deletedName = null;
		act(slug, async () => {
			const r = await deleteProfile(slug);
			deletedNotes = deletedNoteKeys(r.blobs_pending ?? 0, r.folders_pending ?? 0, r.keyring_pending ?? false);
			deletedName = name;
			deleting = null;
			confirmSlug = '';
			await tick();
			deletedEl?.focus();
			app.me = await getMe();
			if (app.profile === slug) {
				const own = app.me.profiles.find((p) => p.is_self) ?? app.me.profiles[0];
				if (own) setProfile(own.slug);
			}
		});
	}
	// Correct a profile's name, birth date, sex at birth or country: the values a lab report is matched
	// against. One form open at a time; the slug stays. Its errors show inside the form, next to Save.
	type HhProfile = Household['profiles'][number] & { deceased?: boolean };
	let editing = $state<string | null>(null);
	let idf = $state({ relationship: '', display_name: '', birth_date: '', sex_at_birth: '', country: '', deceased: false });
	let idError = $state<{ slug: string; text: string; raw: string } | null>(null);
	// The profile whose details were just saved: the note under its details says what that does not redo,
	// and takes the focus, since the form that had it is gone. A save that changed nothing shows no note.
	let savedFor = $state<string | null>(null);
	let savedEl: HTMLElement | undefined = $state();
	// The save went through but /me did not reload: the switcher and the headers still show the old values.
	let meStale = $state(false);
	// Two profiles with the same name and birth date stop a lab report from finding its person.
	const idSameName = $derived(
		editing !== null && nameTaken(idf.display_name, (hh.data?.profiles ?? []).filter((x) => x.slug !== editing))
	);
	let reviewed = $state<{slug: string; draft: typeof idf} | null>(null);
	function editIdentity(p: HhProfile) {
		reviewed = null;
		idf = { relationship: p.relationship ?? '', display_name: p.display_name, birth_date: p.birth_date ?? '', sex_at_birth: p.sex_at_birth ?? '', country: p.country ?? '', deceased: !!p.deceased };
		savedFor = null;
		idError = null;
		editing = p.slug;
	}
	async function refreshMe() {
		meStale = false;
		try {
			// the switcher, the page headers and the ages read /me
			app.me = await getMe();
		} catch {
			meStale = true;
		}
	}
	function reviewIdentity(e: SubmitEvent, slug: string) {
		e.preventDefault();
		error = null;
		const problem = identityNameProblem(idf.display_name);
		if (problem) {
			idError = { slug, text: t(problem), raw: '' };
			return;
		}
		const person = managed.find(p => p.slug === slug);
		const draft = { ...idf };
		if (draft.relationship && person && draft.relationship !== person.relationship) {
			reviewed = {slug, draft};
			return;
		}
		saveIdentity(slug, draft);
	}
	async function saveIdentity(slug: string, draft: typeof idf) {
		reviewed = null;
		idError = null;
		busy = true;
		try {
			const r = await withStepUp(() =>
				put<{ ok: true; slug: string; changed: string[] }>(`${profilePath(slug)}/identity`, {
					display_name: draft.display_name.trim(),
					birth_date: draft.birth_date || null,
					sex_at_birth: (draft.sex_at_birth || null) as 'female' | 'male' | 'unknown' | null,
					country: draft.country.trim().toUpperCase() || null,
					deceased: draft.deceased,
					...(draft.relationship && draft.relationship !== 'self' && draft.relationship !== managed.find(p => p.slug === slug)?.relationship ? {relationship:draft.relationship} : {})
				})
			);
			editing = null;
			// the Edit button that takes the focus back is disabled while busy; after a change it stays
			// disabled until both the household and /me reload, so a second save cannot overlap
			if (!r.changed.length) {
				busy = false;
				await tick();
				document.getElementById(`pid-edit-${slug}`)?.focus();
				return;
			}
			savedFor = slug;
			loadAll();
			await tick();
			savedEl?.focus();
			await refreshMe();
		} catch (err) {
			// a minor's birth date cannot lift the minor rule, and a child of age who has not claimed her
			// profile keeps an adult's date: the server's own words are English only
			const code = err instanceof ApiError ? err.code : '';
			const text = code === 'minor' ? t('pid_minor') : code === 'of_age' ? t('pid_of_age') : errText(err);
			idError = { slug, text, raw: errRaw(err) };
		} finally {
			busy = false;
		}
	}
	const sexWord = (s: string | null | undefined) => (s === 'female' ? t('i2_sex_f') : s === 'male' ? t('i2_sex_m') : s === 'unknown' ? t('i2_sex_u') : '—');
	const today = todayIso();
	function toggleLock(slug: string, locks: Scope[], s: Scope, on: boolean) {
		const next = on ? [...locks, s] : locks.filter((x) => x !== s);
		act(slug, () => putLocks(slug, next));
	}
</script>

<div class="ph">
	<div>
		<h1>{t('i2_settings')}</h1>
		<div class="sub">{t('i2_set_sub')}</div>
	</div>
	<div class="right"><a class="btn" href="/mcp-access">{t('nav_mcp')}</a><button class="btn" onclick={signOut}>{t('i2_logout')}</button></div>
</div>

{#snippet fail(where: string)}
	{#if error?.where === where}<div class="p2err" role="alert" title={error.raw}>{error.text}</div>{/if}
{/snippet}

<div class="cols">
	<div class="grid" style="align-content:start">
		<section class="card">
			<h3>{t('i2_passkeys')}</h3>
			{#if keys.error}
				<NotReady error={keys.error} onretry={loadAll} />
			{:else}
				<table class="t stack">
					<tbody>
						{#each keys.data ?? [] as k (k.id)}
							<tr>
								<td><b>{k.label ?? t('i2_pk_unnamed')}</b><div class="dim mono" style="font-size:10.5px">{k.id.slice(0, 12)}…</div></td>
								<td class="muted">{t('i2_added')} <span class="num" style="white-space:nowrap">{day(k.created_at)}</span></td>
								<td class="muted">{t('i2_t_last')}: <span class="num" style="white-space:nowrap">{ago(k.last_used_at)}</span></td>
								<td class="acts-cell" style="text-align:right">
									<button class="btn sm no" disabled={busy} aria-expanded={confirming === 'pk:' + k.id} onclick={() => (confirming = 'pk:' + k.id)}>{t('i2_remove')}</button>
								</td>
							</tr>
							{#if confirming === 'pk:' + k.id}
								<tr>
									<td colspan="4">
										<ConfirmRow
											text={lastKey ? t('i2_pk_remove_last') : tf('i2_pk_remove_d', { label: k.label ?? t('i2_pk_unnamed') })}
											confirmLabel={t('i2_remove')}
											{busy}
											onconfirm={() => act('pk', () => removePasskey(k.id))}
											oncancel={() => (confirming = null)}
										/>
									</td>
								</tr>
							{/if}
						{:else}
							<tr><td colspan="4" style="font-weight:400">{#if keys.loading || !keys.data}<div class="empty">{t('loading')}</div>{:else}<div class="empty">{t('i2_pk_none')}</div>{/if}</td></tr>
						{/each}
					</tbody>
				</table>
			{/if}
			<div class="p2row" style="margin-top:8px">
				<button class="btn" onclick={addKey} disabled={busy || !auth.data?.passkeys_possible} aria-describedby="pk-why">{t('i2_pk_add')}</button>
				<span class="dim" id="pk-why" style="font-size:11.5px">{auth.data && !auth.data.passkeys_possible ? t('i2_pk_need_https') : t('i2_pk_add_d')}</span>
			</div>
			{@render fail('pk')}
		</section>
		<section class="card">
			<h3>{t('i2_rc')}<span class="r">{codesLeft != null ? tp('i2_rc_left', codesLeft) : ''}</span></h3>
			<div class="muted" style="font-size:12px">{t('i2_rc_d')}</div>
			{#if codes}
				<div class="rc"><RecoveryCodes {codes} person={app.me?.user.display_name ?? ''} household={app.me?.household.name} bind:el={codesEl} /></div>
			{/if}
			<div class="p2row" style="margin-top:8px">
				<!-- With no code left there is nothing to replace, so the first set needs no warning. -->
				{#if noCodes}
					<button class="btn" onclick={regen} disabled={busy}>{t('i2_rc_create')}</button>
				{:else}
					<button class="btn" onclick={() => (confirming = 'rc')} disabled={busy} aria-expanded={confirming === 'rc'}>{t('i2_rc_new')}</button>
				{/if}
			</div>
			{#if confirming === 'rc' && !noCodes}
				<div style="margin-top:8px"><ConfirmRow text={t('i2_rc_new_d')} confirmLabel={t('i2_rc_new_yes')} {busy} onconfirm={regen} oncancel={() => (confirming = null)} /></div>
			{/if}
			{@render fail('rc')}
		</section>
		<ConnectedApps profiles={app.me?.profiles ?? []} />
		<ClinvarSwitch canManage={managed.length > 0} />
		<section class="card" style="padding:8px 6px 2px">
			<h3 style="padding:0 8px">{t('i2_grants')}<span class="r">{t('i2_grants_d')}</span></h3>
			{#if hh.error}
				<NotReady error={hh.error} onretry={loadAll} />
			{:else}
				<div class="tscroll">
				<table class="t stack">
					<thead><tr><th>{t('i2_person')}</th><th>{t('profile')}</th><th>{t('i2_role')}</th><th>{t('i2_t_exp')}</th><th></th></tr></thead>
					<tbody>
						{#each editableGrants as g (g.user_id + g.profile)}
							{@const key = 'g:' + g.user_id + ':' + g.profile}
							<tr>
								<td data-label={t('i2_person')}>{member(g.user_id)}</td>
								<td data-label={t('profile')}>{profileName(g.profile)} <span class="dim mono" style="font-size:10.5px">{g.profile}</span></td>
								<td data-label={t('i2_role')}>
									<b>{t(activeGrant(g, now()) ? 'r_' + g.role : 'shl_st_expired')}</b>
									<div class="note">{activeGrant(g, now()) ? g.effective_categories?.map(scopeText).join(', ') : '—'}</div>
									{#if hh.data}
										{#key g.granted_at}
											<GrantEditor household={hh.data} grant={g} user={g.user_id} profile={g.profile} label={member(g.user_id) + ' · ' + profileName(g.profile)} {busy} now={now()} save={saveGrant} />
										{/key}
									{/if}
								</td>
								<td class="muted" data-label={t('i2_t_exp')}><span class="num" style="white-space:nowrap">{g.expires_at ? stamp(g.expires_at) : t('i2_never')}</span></td>
								<td class="acts-cell" style="text-align:right">
									<button class="btn sm no" disabled={busy} aria-expanded={confirming === key} aria-label="{t('i2_revoke')} {member(g.user_id)} · {profileName(g.profile)}" onclick={() => (confirming = key)}>{t('i2_revoke')}</button>
								</td>
							</tr>
							{#if confirming === key}
								<tr>
									<td colspan="5">
										<ConfirmRow
											text={tf('i2_grant_revoke_d', { person: member(g.user_id), profile: profileName(g.profile) })}
											confirmLabel={t('fu_ca_revoke_yes')}
											{busy}
											onconfirm={() => act('grants', () => deleteGrant(g.user_id, g.profile))}
											oncancel={() => (confirming = null)}
										/>
									</td>
								</tr>
							{/if}
						{:else}
							<tr><td colspan="5" style="font-weight:400">{#if !hh.data}<div class="empty">{t('loading')}</div>{:else}<div class="empty">{t('i2_grants_none')}</div>{/if}</td></tr>
						{/each}
					</tbody>
				</table>
				</div>
				{#if managed.length && others.length}
					<div class="p2row" style="padding:8px" role="group" aria-label={t('st_grant_new')}>
						<b style="font-size:12px">{t('st_grant_new')}</b>
						<select class="p2in" bind:value={ng.user_id} required aria-label={t('i2_person')} onchange={() => (ng.profile = '')}>
							<option value="">{t('i2_person')}…</option>
							{#each others as m (m.user_id)}<option value={m.user_id}>{m.display_name}</option>{/each}
						</select>
						<select class="p2in" bind:value={ng.profile} required aria-label={t('profile')} disabled={!ng.user_id}>
							<option value="">{t('profile')}…</option>
							{#each freeProfiles as p (p.slug)}<option value={p.slug}>{profileName(p.slug)}</option>{/each}
						</select>
						 {#if hh.data && ng.user_id && ng.profile}
							{#key ng.user_id + ng.profile}
								<GrantEditor household={hh.data} user={ng.user_id} profile={ng.profile} label={member(ng.user_id) + ' · ' + profileName(ng.profile)} {busy} now={now()} save={saveGrant} />
							{/key}
						{/if}
					</div>
				{/if}
				<div style="padding:0 8px">{@render fail('grants')}</div>
				<div class="note" style="padding:6px 8px">{t('i2_grants_note')} <a href="/family">{t('nav_fam')}</a></div>
			{/if}
		</section>
	</div>

	<div class="grid" style="align-content:start">
		 {#if hh.data}
			<section class="card">
				<h3>{t('grant_age')} · {hh.data.age_of_majority}</h3>
				{#if hh.data.can_set_majority}
					<div class="note">{t('grant_age_note')}</div>
					<form use:appForm class="p2row" onsubmit={e => {e.preventDefault(); ageRequest = majority;}}>
						<label>{t('grant_age')} ({hh.data.majority_min}–{hh.data.majority_max})
							<input autocomplete="off" type="number" class="p2in" required min={hh.data.majority_min} max={hh.data.majority_max} disabled={busy || ageRequest !== undefined} placeholder={String(hh.data.age_of_majority)} bind:value={majority} />
						</label>
						<button class="btn sm" disabled={busy || ageRequest !== undefined || majority === hh.data.age_of_majority}>{t('pid_save')}</button>
					</form>
					{#if ageRequest}
						<ConfirmRow text={t('grant_age_note') + ' · ' + ageRequest} confirmLabel={t('pid_save')} {busy} onconfirm={changeAge} oncancel={() => ageRequest = undefined} />
					{/if}
					{@render fail('age')}
				{/if}
			</section>
			{#each hh.data.profiles.filter(p => p.can_manage_feeds) as p (p.id)}
				<section class="card"><div class="muted">{profileName(p.slug)}</div>
					<CalendarFeed profile={p.slug} name={profileName(p.slug)} locks={p.locks ?? []} />
				</section>
			{/each}
		{/if}
		<div role="status" class="deleted" tabindex="-1" bind:this={deletedEl}>
			{#if deletedName}
				{#each deletedNotes as note (note)}
					<div class="note">{tf(note, { name: deletedName })}</div>
				{/each}
			{/if}
		</div>
		{#each managed as p (p.id)}
			<section class="card">
				<h3>{profileName(p.slug)}<span class="r">{t('r_' + p.role)}{p.is_minor ? ' · ' + t('i2_minor') : ''}</span></h3>
				{@render fail(p.slug)}
				<div class="dim" style="font-size:11px;text-transform:uppercase;letter-spacing:.05em;margin-bottom:2px">{t('pid_title')}</div>
				{#if editing === p.slug}
					<form use:appForm class="p2form" style="margin:4px 0 6px" onsubmit={(e) => reviewIdentity(e, p.slug)} oninput={() => reviewed = null} aria-label="{t('pid_title')} · {profileName(p.slug)}" use:focusOnOpen={{ oncancel: () => (editing = null) }}>
						<label>{t('fm_name')}<input autocomplete="off" class="p2in" bind:value={idf.display_name} required maxlength="80" aria-describedby={idSameName ? `pid-d-${p.slug} pid-same-${p.slug}` : `pid-d-${p.slug}`} /></label>
						<div class="note" id="pid-d-{p.slug}">{t(p.is_self ? 'pid_hint_self' : 'pid_hint_rel')}</div>
						{#if idSameName}<div class="note" id="pid-same-{p.slug}" style="color:var(--watch)">{t('pid_same_name')}</div>{/if}
						<div class="p2row">
							<label>{t('i2_birth')}<input class="p2in" type="date" min="1900-01-01" max={today} bind:value={idf.birth_date} /></label>
							<label>{t('i2_sex')}
								<select class="p2in" bind:value={idf.sex_at_birth}>
									<option value="">—</option><option value="female">{t('i2_sex_f')}</option><option value="male">{t('i2_sex_m')}</option><option value="unknown">{t('i2_sex_u')}</option>
								</select>
							</label>
							<label>{t('i2_country')}<input autocomplete="off" class="p2in" bind:value={idf.country} maxlength="2" pattern={'[A-Za-z]{2}'} title={t('i2_country_t')} style="width:56px" /></label>
						</div>
						{#if p.relationship !== 'self'}
							<label>{tf('grant_relation', { name: hh.data?.founder ?? '—' })}
								<select class="p2in" bind:value={idf.relationship}>
									{#if !p.relationship}<option value="">—</option>{/if}
									{#each RELATIONSHIPS as r (r)}<option value={r}>{t('h1_rel_' + r)}</option>{/each}
								</select>
							</label>
							<div class="note">{t(p.handover_at_majority ? 'grant_pending' : 'grant_retained')}</div>
						{/if}
						<label class="check"><input type="checkbox" bind:checked={idf.deceased} /> {t('fam_deceased')}</label>
						<div class="note">{tf('pid_slug', { slug: p.slug })} {t('pid_not_rechecked')}</div>
						{#if idError?.slug === p.slug}<div class="p2err" role="alert" title={idError.raw}>{idError.text}</div>{/if}
						<div class="p2row">
							<button class="btn sm" type="button" onclick={() => (editing = null)}>{t('i2_cancel')}</button>
							<button class="btn sm pri" type="submit" disabled={busy}>{t('pid_save')}</button>
						</div>
						{#if reviewed?.slug === p.slug}
							{@const request = reviewed}
							<ConfirmRow text={profileName(p.slug) + ' · ' + t('h1_rel_' + request.draft.relationship) + ' · ' + t(p.handover_at_majority ? 'grant_pending' : 'grant_retained')}
								confirmLabel={t('pid_save')} {busy} onconfirm={() => saveIdentity(request.slug, request.draft)} oncancel={() => reviewed = null} />
						{/if}
					</form>
				{:else}
					<div class="set">
						<div style="flex:1;min-width:0">
							<div>{profileName(p.slug)}</div>
							<div class="dim" style="font-size:11px"><span class="num">{day(p.birth_date)}</span> · {sexWord(p.sex_at_birth)} · {p.country ?? '—'}{#if p.deceased} · {t('fam_deceased')}{/if}</div>
						</div>
						<button class="btn sm" id="pid-edit-{p.slug}" disabled={busy || hh.loading} onclick={() => editIdentity(p)} aria-label="{t('pid_edit')} · {profileName(p.slug)}">{t('pid_edit')}</button>
					</div>
					{#if savedFor === p.slug}
						{@const parts = around(t('pid_not_rechecked'), t('nav_imp'))}
						<div class="note" role="status" tabindex="-1" bind:this={savedEl}>
							{t('pid_saved')}
							{#if parts}{parts[0]}<a href="/import-review" onclick={() => setProfile(p.slug)}>{parts[1]}</a>{parts[2]}{:else}{t('pid_not_rechecked')} <a href="/import-review" onclick={() => setProfile(p.slug)}>{t('nav_imp')}</a>{/if}
						</div>
						{#if meStale}<div class="note" style="color:var(--watch)">{t('pid_me_stale')} <button class="btn sm" type="button" onclick={refreshMe}>{t('retry')}</button></div>{/if}
					{/if}
				{/if}
				<div class="dim" style="font-size:11px;text-transform:uppercase;letter-spacing:.05em;margin:10px 0 2px">{t('i2_sensitive')}</div>
				<div class="set">
					<Switch on={p.genome_sensitive_ui} label="{t('i2_sens_ui')} · {profileName(p.slug)}" disabled={busy || (!p.can_enable_sensitive && !p.genome_sensitive_ui)} onchange={(on) => act(p.slug, () => putSensitive(p.slug, { ui: on }))} />
					<div style="flex:1;min-width:0"><div>{t('i2_sens_ui')}</div><div class="dim" style="font-size:11px">{t('i2_sens_ui_d')}</div></div>
				</div>
				<div class="set">
					<Switch on={!!p.genome_sensitive_agents} label="{t('i2_sens_ag')} · {profileName(p.slug)}" disabled={busy || (!p.can_enable_sensitive && !p.genome_sensitive_agents)} onchange={(on) => act(p.slug, () => putSensitive(p.slug, { agents: on }))} />
					<div style="flex:1;min-width:0"><div>{t('i2_sens_ag')}</div><div class="dim" style="font-size:11px">{t('i2_sens_ag_d')}</div></div>
				</div>
				{#if p.is_minor}<div class="note">{t('i2_minor_d')}</div>{/if}
				<div class="dim" style="font-size:11px;text-transform:uppercase;letter-spacing:.05em;margin:10px 0 2px">{t('i2_locks')}</div>
				<div class="note" style="margin-bottom:4px">{t('grant_owner')} <a href="/mcp-access">{t('nav_mcp')}</a>
					{#if p.locks_exempt}<div>{t('r_owner')} · {(p.ordinary_scopes ?? []).map(scopeText).join(', ')}</div>{/if}</div>
				{#each lockChoices(hh.data?.allowed_locks ?? [], p.locks ?? []) as s (s)}
					{@const locked = (p.locks ?? []).includes(s)}
					<div class="set">
						<Switch on={locked} label="{t('i2_lock')} {scopeText(s)} · {profileName(p.slug)}" words={[t('i2_lock_on'), t('i2_lock_off')]} disabled={busy} onchange={(on) => toggleLock(p.slug, p.locks ?? [], s, on)} />
						<div style="flex:1;min-width:0"><div>{scopeText(s)}</div><div class="dim mono" style="font-size:10.5px">{s}</div></div>
					</div>
				{/each}
				<DueAnswers profile={p.slug} canWrite bare />

				<div class="dim" style="font-size:11px;text-transform:uppercase;letter-spacing:.05em;margin:10px 0 2px">{t('st_data')}</div>
				<div class="set">
					<div style="flex:1;min-width:0"><div>{t('st_export')}</div><div class="dim" style="font-size:11px">{t('st_export_d')}</div></div>
					<button class="btn sm" disabled={busy} onclick={() => download(p.slug)} aria-label="{t('st_export')} · {profileName(p.slug)}">{t('st_export_btn')}</button>
				</div>
				<div class="set">
					<div style="flex:1;min-width:0"><div>{t('st_delete')}</div><div class="dim" style="font-size:11px">{t('st_delete_d')}</div></div>
					<button class="btn sm no" disabled={busy} onclick={() => ((deleting = deleting === p.slug ? null : p.slug), (confirmSlug = ''))} aria-expanded={deleting === p.slug}>{t('st_delete_btn')}</button>
				</div>
				{#if deleting === p.slug}
					<form use:appForm class="delrow" onsubmit={(e) => removeProfile(e, p.slug)} use:focusOnOpen={{ oncancel: () => (deleting = null) }}>
						{#if p.is_self}<div class="note" style="color:var(--watch)">{t('st_delete_self')}</div>{/if}
						<!-- what happens, in three lines; the whole story one click away -->
						<ul class="delwhat">
							<li>{t('st_del_b1')}</li>
							<li>{t('st_del_b2')}</li>
							<li>{t('st_del_b3')}</li>
						</ul>
						<details class="dim delmore"><summary>{t('st_del_more_t')}</summary>{t('st_delete_more')}</details>
						<label class="muted" style="font-size:12px" for="del-{p.slug}">{t('st_delete_type')} <b class="mono">{p.slug}</b></label>
						<div class="p2row">
							<input id="del-{p.slug}" class="p2in mono" style="flex:1;min-width:160px" bind:value={confirmSlug} required autocomplete="off" />
							<button class="btn sm" type="button" onclick={() => (deleting = null)}>{t('i2_cancel')}</button>
							<button class="btn sm no" type="submit" disabled={busy || confirmSlug !== p.slug}>{t('st_delete_btn')}</button>
						</div>
					</form>
				{/if}
			</section>
		{:else}
			{#if hh.data}<section class="card"><div class="empty">{t('i2_manage_none')}</div></section>{/if}
		{/each}
	</div>
</div>

<footer class="settings-footer">
	<a href="https://geiserx.github.io/OwnHealth/tools/" target="_blank" rel="noopener noreferrer">{t('st_project_support')}</a>
</footer>

<style>
	.delwhat {
		margin: 0 0 4px;
		padding-left: 18px;
		font-size: 12px;
	}
	.delmore {
		font-size: 11.5px;
		margin-bottom: 6px;
	}
	.delmore summary {
		cursor: pointer;
	}
	.settings-footer {
		margin-block: 16px;
	}
	.settings-footer a {
		color: var(--muted);
		font-size: 12px;
	}
	.rc {
		display: grid;
		gap: 8px;
		margin-top: 8px;
	}
	.cols {
		display: grid;
		grid-template-columns: minmax(0, 1fr) 400px;
		gap: 14px;
	}
	.cols > *,
	.cols > * > :global(*) {
		min-width: 0;
	}
	.delrow {
		display: grid;
		gap: 6px;
		margin-top: 6px;
	}
	.deleted {
		display: grid;
		gap: 8px;
	}
	label.check {
		display: inline-flex;
		align-items: center;
		gap: 6px;
	}
	@media (max-width: 1100px) {
		.cols {
			grid-template-columns: minmax(0, 1fr);
		}
	}
</style>
