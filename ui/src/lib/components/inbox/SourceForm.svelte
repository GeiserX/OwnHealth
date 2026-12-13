<script lang="ts">
	import DraftFields from '#lib/components/DraftFields.svelte';
	import { draftScope } from '#lib/logic/draft_scope';
	import { appForm } from '#lib/actions/appForm';
	// Add or edit one inbox: mailbox (IMAP), watched folder, Paperless-ngx, Health Auto Export, iOS
	// Shortcut, Nightscout. Secrets go to the server once and are sealed there; they never come back,
	// so editing leaves the field empty and an empty field keeps the stored one.
	import { onDestroy, untrack } from 'svelte';
	import { createInbox, updateInbox, type InboxSource, type SourceKind } from '#lib/api/inbox';
	import type { ProfileSummary } from '#lib/api/types';
	import { errRaw, errText, tf } from '#lib/components/pages1/util.svelte';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import { withStepUp } from '#lib/components/pages2/stepup.svelte';
	import FeatureOff from '#lib/components/FeatureOff.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import { offAttrs } from '#lib/logic/features';
	import { isOn } from '#lib/state/app.svelte';
	import { ADDABLE, POLL_KINDS, PROFILE_KINDS, RECIPE, RECIPES_URL, SECRET_OF, TLS_MODES, emptyForm, formOf, manageable, portForTls, sourceBody, type SourceForm, type TlsMode } from '#lib/logic/inbox';

	let {
		profiles,
		source = null,
		onsaved,
		oncancel
	}: { profiles: ProfileSummary[]; source?: InboxSource | null; onsaved: (s: InboxSource) => void; oncancel: () => void } = $props();

	// Only profiles the person manages can own a source (the server refuses the others); with one, it is preselected.
	const own = untrack(() => manageable(profiles));
	const choices = $derived(manageable(profiles));
	// Captured once: the form edits its own copy.
	const initial = () => (source ? formOf(source) : { ...emptyForm('email'), profile_id: own.length === 1 ? own[0].id : '' });
	let f = $state<SourceForm>(initial());
	let error = $state<{ text: string; raw: string } | null>(null);
	let busy = $state(false);
	const editing = $derived(source != null);

	const session = draftScope();
	onDestroy(() => session.close());
	const drafts = new Map<SourceKind, SourceForm>();
	function pick(kind: SourceKind) {
		if (busy || kind === f.kind) return;
		drafts.set(f.kind, f);
		const keep = { label: f.label, profile_id: f.profile_id };
		f = drafts.get(kind) ?? { ...emptyForm(kind), ...keep };
		error = null;
	}

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (busy) return;
		const form = session.open(f.profile_id, source?.id ?? f.kind);
		// An edit starts from the stored config, so keys set through the API (tag routing, backfill) stay.
		const r = sourceBody(f, editing, source?.config);
		if ('error' in r) {
			error = { text: t(r.error), raw: '' };
			return;
		}
		busy = true;
		error = null;
		try {
			const { kind, ...patch } = r.body;
			const saved = source ? await withStepUp(() => updateInbox(source.id, patch)) : await withStepUp(() => createInbox({ kind, ...patch }));
			if (session.current(form)) onsaved(saved);
		} catch (err) {
			error = { text: errText(err), raw: errRaw(err) };
		} finally {
			busy = false;
		}
	}
	const secretKey = $derived(SECRET_OF[f.kind]);
	const profileRequired = $derived(PROFILE_KINDS.includes(f.kind));
	// a watched folder on an install with no inbox folder: said before the form is filled, and a new one
	// is not added (the server refuses it too); an existing one still saves, so it can be renamed or turned off
	const folderOff = $derived(f.kind === 'folder' && !isOn('inbox_folder'));
	const addBlocked = $derived(folderOff && !editing);
</script>

<form use:appForm class="card p2form sf" onsubmit={submit} aria-labelledby="sf-h" use:focusOnOpen={{ oncancel: busy ? undefined : oncancel }}>
	<DraftFields locked={busy}>
	<h3 id="sf-h">{editing ? tf('fu_edit_t', { label: source?.label ?? '' }) : t('fu_add_t')}<span class="r">{t('fu_add_r')}</span></h3>
	{#if !editing}
		<div class="kinds" role="radiogroup" aria-label={t('fu_kind')}>
			{#each ADDABLE as k (k)}
				<label class="chip" class:on={f.kind === k}>
					<input type="radio" name="source-kind" value={k} checked={f.kind === k} onchange={() => pick(k)} />
					{t('fu_k_' + k)}
				</label>
			{/each}
		</div>
	{/if}
	<div class="note">
		{t('fu_kd_' + f.kind)}
		{#if RECIPE[f.kind]}<a href={RECIPES_URL + RECIPE[f.kind]} target="_blank" rel="noopener noreferrer">{t('fu_recipe')} ↗</a>{/if}
	</div>
	{#if folderOff}<FeatureOff feature="inbox_folder" compact />{/if}

	<div class="two">
		<label>{t('fu_f_label')}<input autocomplete="off" class="p2in" bind:value={f.label} required maxlength="80" placeholder={t('fu_ph_' + f.kind)} /></label>
		<label
			>{t('fu_f_profile')}
			<select class="p2in" bind:value={f.profile_id} required={profileRequired}>
				{#if !profileRequired}<option value="">{t(f.kind === 'folder' ? 'fu_f_profile_folder' : 'fu_f_profile_rule')}</option>{:else}<option value="" disabled>{t('fu_f_profile_pick')}</option>{/if}
				{#each choices as p (p.id)}<option value={p.id}>{p.display_name}</option>{/each}
				<!-- A source already pointing at a profile the person does not manage keeps showing it. -->
				{#if f.profile_id && !choices.some((p) => p.id === f.profile_id)}<option value={f.profile_id}>{profiles.find((p) => p.id === f.profile_id)?.display_name ?? '—'}</option>{/if}
			</select>
		</label>
	</div>

	{#if f.kind === 'email'}
		<div class="two">
			<label>{t('fu_f_host')}<input class="p2in mono" bind:value={f.host} required placeholder="imap.rivera.example" autocomplete="off" /></label>
			<label>{t('fu_f_port')}<input autocomplete="off" class="p2in num" bind:value={f.port} inputmode="numeric" required style="max-width:100px" /></label>
			<label
				>{t('fu_f_tls')}
				<select
					class="p2in"
					value={f.tls}
					onchange={(e) => {
						const to = e.currentTarget.value as TlsMode;
						f.port = portForTls(f.tls, to, f.port);
						f.tls = to;
					}}
				>
					{#each TLS_MODES as m (m)}<option value={m}>{t('fu_tls_' + m)}</option>{/each}
				</select>
			</label>
		</div>
		<div class="two">
			<label>{t('fu_f_user')}<input class="p2in mono" bind:value={f.username} required autocomplete="off" placeholder="salud@rivera.example" /></label>
			<label>{t('fu_f_folder')}<input autocomplete="off" class="p2in mono" bind:value={f.folder} placeholder="INBOX" /></label>
		</div>
		<div class="two">
			<label>{t('fu_f_done')}<input autocomplete="off" class="p2in mono" bind:value={f.done_folder} placeholder="OwnHealth/Done" /></label>
			<label>{t('fu_f_authserv')}<input autocomplete="off" class="p2in mono" bind:value={f.trusted_authserv_id} placeholder="mx.rivera.example" /></label>
		</div>
		<div class="note">{t('fu_f_authserv_d')}</div>
	{:else if f.kind === 'folder'}
		<label>{t('fu_f_path')}<input autocomplete="off" class="p2in mono" bind:value={f.path} placeholder="scans" /></label>
		<!-- in words, as SourceCard shows it: the folder's env var name means nothing to most readers -->
		<div class="note">{[t('fu_inbox_dir'), f.path.replace(/^\/+|\/+$/g, ''), f.profile_id ? '' : t('fu_f_profile')].filter(Boolean).join(' › ')} · {t('fu_f_path_d')}</div>
	{:else if f.kind === 'paperless' || f.kind === 'nightscout'}
		<label>{t('fu_f_url')}<input autocomplete="off" class="p2in mono" type="url" bind:value={f.url} required placeholder={f.kind === 'paperless' ? 'https://paperless.rivera.example' : 'https://ns.rivera.example'} /></label>
		{#if f.kind === 'paperless'}
			<label>{t('fu_f_tag')}<input autocomplete="off" class="p2in mono" bind:value={f.tag} placeholder="health" style="max-width:200px" /></label>
		{/if}
		<label class="ck"><input type="checkbox" bind:checked={f.allow_private} /> {t('fu_f_lan')}</label>
		<div class="note">{t('fu_f_lan_d')}</div>
	{/if}

	{#if secretKey}
		<label
			>{t('fu_s_' + secretKey)}
			<input class="p2in mono" type="password" bind:value={f.secret} autocomplete="off" data-1p-ignore data-lpignore="true" data-bwignore data-form-type="other" required={!editing} placeholder={editing && source?.has_secret !== false ? t('fu_f_secret_keep') : ''} />
		</label>
		<div class="note">🔒 {t('fu_f_secret_d')}</div>
	{/if}

	{#if POLL_KINDS.includes(f.kind)}
		<label>{t('fu_f_poll')}<input autocomplete="off" class="p2in num" type="number" min="1" max="1440" bind:value={f.poll_minutes} style="max-width:100px" /></label>
	{:else}
		<div class="note">{t('fu_f_push_d')}</div>
	{/if}

	{#if error}<div class="p2err" role="alert" title={error.raw || undefined}>{error.text}</div>{/if}
	<div class="p2row" style="justify-content:flex-end">
		<button type="button" class="btn" onclick={oncancel}>{t('i2_cancel')}</button>
		<button type="submit" class="btn pri" disabled={busy || addBlocked} {...offAttrs(!addBlocked, 'inbox_folder', t('feat_off_inbox_folder_t'))}>{editing ? t('fu_save') : t('fu_add')}</button>
	</div>
	</DraftFields>
</form>

<style>
	.sf {
		max-width: 760px;
		margin-bottom: 12px;
	}
	.kinds {
		display: flex;
		flex-wrap: wrap;
		gap: 6px;
	}
	.kinds .chip {
		padding: 4px 10px;
		font-size: 12px;
	}
	.two {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(220px, 1fr));
		gap: 8px;
	}
	.ck {
		display: inline-flex !important;
		align-items: center;
		gap: 6px;
		font-size: 12.5px !important;
		color: var(--text) !important;
	}
</style>
