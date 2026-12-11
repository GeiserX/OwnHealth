<script lang="ts">
	// Host another household: only the person who runs the server (the instance operator) sees this card;
	// /instance answers 403 to anyone else, and then the card is not shown. A link founds a household of
	// its own for the first person who completes it: their own login, profiles, access and agent tokens,
	// which this household never sees, and which never see this one. The operator also says what each
	// hosted household may use of the server, and can hand the role to another login of their household.
	import {
		cancelHouseholdLink,
		getHousehold,
		getInstance,
		listHouseholdLinks,
		makeHouseholdLink,
		putHostAccess,
		putOperator,
		type HostAccess,
		type HouseholdLink,
		type InstanceOut
	} from '#lib/api';
	import { ApiError } from '#lib/api/core';
	import { withStepUp } from '#lib/components/pages2/stepup.svelte';
	import { errRaw, errText, tf } from '#lib/components/pages1/util.svelte';
	import { copyText } from '#lib/logic/inbox';
	import { localDay } from '#lib/logic/transfer';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { LANGS } from '#lib/i18n/langs';

	// null: not the operator (or not known yet), so the card stays hidden
	let links = $state<HouseholdLink[] | null>(null);
	let inst = $state<InstanceOut | null>(null);
	let access = $state<Record<string, HostAccess>>({});
	let others = $state<{ user_id: string; display_name: string }[]>([]);
	let heir = $state('');
	let handed = $state(false);
	let busy = $state(false);
	let error = $state<{ text: string; raw: string } | null>(null);
	let f = $state({ display_name: '', locale: i18n.lang });
	let made = $state<{ name: string; url: string; days: number } | null>(null);
	let copied = $state<boolean | null>(null);
	let urlEl: HTMLElement | undefined = $state();

	async function load() {
		try {
			links = (await listHouseholdLinks()).enrollments;
			inst = await getInstance();
			access = Object.fromEntries(inst.households.map((h) => [h.id, { ...h.host_access }]));
			others = (await getHousehold()).members.filter((m) => !m.is_me && m.enrolled !== false);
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
	const saveAccess = (id: string) =>
		act(async () => {
			const a = access[id];
			await putHostAccess(id, { ...a, drop_dir: a.drop_dir?.trim() || null });
			await load();
		});
	const hand = () =>
		act(async () => {
			await putOperator(heir);
			handed = true;
			links = null;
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
		{#if inst}
			<h4 style="margin:4px 0 0;font-size:12.5px">{t('hx_hosted')}</h4>
			{#if !inst.hosts_households}<div class="note">{t('hx_single')}</div>{/if}
			<ul class="hx-list">
				{#each inst.households as h (h.id)}
					<li class="hx-house">
						<span><b>{h.name}</b>{#if h.yours} <span class="muted">{t('hx_you')}</span>{/if} <span class="muted">{tf('hx_logins', { n: h.open_logins })}</span></span>
						{#if inst.hosts_households && !h.yours && access[h.id]}
							<span class="hx-access">
								<label><input type="checkbox" bind:checked={access[h.id].private_network} /> {t('hx_net')}</label>
								<label><input type="checkbox" bind:checked={access[h.id].local_files} /> {t('hx_files')}</label>
								{#if inst.imaging_on}<label><input type="checkbox" bind:checked={access[h.id].imaging} /> {t('hx_imaging')}</label>{/if}
								{#if inst.inbox_dir_set}<label>{t('hx_drop')}<input class="p2in" bind:value={access[h.id].drop_dir} maxlength="200" placeholder="household-b" /></label>{/if}
								<button class="btn" onclick={() => saveAccess(h.id)} disabled={busy}>{t('hx_save')}</button>
							</span>
						{/if}
					</li>
				{/each}
			</ul>
		{/if}
		{#if others.length}
			<h4 style="margin:4px 0 0;font-size:12.5px">{t('hx_op_t')}</h4>
			<div class="note">{t('hx_op_d')}</div>
			<div class="p2row">
				<select class="p2in" bind:value={heir} aria-label={t('hx_op_t')}>
					<option value="">—</option>
					{#each others as m (m.user_id)}<option value={m.user_id}>{m.display_name}</option>{/each}
				</select>
				<button class="btn" onclick={hand} disabled={busy || !heir}>{t('hx_op_give')}</button>
			</div>
		{/if}
		{#if error}<div class="p2err" role="alert" title={error.raw}>{error.text}</div>{/if}
	</section>
{:else if handed}
	<div class="note" role="status">{t('hx_op_done')}</div>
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
	.hx-access {
		display: flex;
		flex-wrap: wrap;
		gap: 10px;
		align-items: center;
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
