<script lang="ts">
	import { draftScope } from '#lib/logic/draft_scope';
	import { appForm } from '#lib/actions/appForm';
	// The allowlist of one mailbox: who may send, into which profile, and the PDF passwords tried on
	// that sender's locked PDFs (only that sender's, never a global list). Adding a sender widens what
	// flows in, so it needs step-up; removing narrows and does not.
	import { addPdfPassword, addSender, deletePdfPassword, deleteSender, listSenders, type SenderRuleOut } from '#lib/api/inbox';
	import type { ProfileSummary } from '#lib/api/types';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { Loader, errRaw, errText } from '#lib/components/pages1/util.svelte';
	import { withStepUp } from '#lib/components/pages2/stepup.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import { senderPattern } from '#lib/logic/inbox';

	let {
		sourceId,
		profiles,
		onchange,
		authChecked = true
	}: { sourceId: string; profiles: ProfileSummary[]; onchange?: () => void; authChecked?: boolean } = $props();

	const rules = new Loader<SenderRuleOut[]>();
	const load = () => rules.run(async () => (await listSenders(sourceId)).items, sourceId);
	$effect(() => {
		void sourceId;
		load();
	});

	let busy = $state(false);
	let error = $state<{ text: string; raw: string } | null>(null);
	let nr = $state({ pattern: '', profile_id: '', trust_unauthenticated: false });
	let pwFor = $state<string | null>(null);
	const passwords = draftScope();
	function openPassword(id: string | null) {
		passwords.close();
		pwFor = id;
		pw = { password: '', label: '' };
	}
	$effect(() => {
		void sourceId;
		openPassword(null);
	});
	let pw = $state({ password: '', label: '' });
	// A sender or a PDF password waiting for its second click: neither can be read back once gone.
	let removing = $state<string | null>(null);

	async function act(fn: () => Promise<unknown>) {
		busy = true;
		error = null;
		try {
			await withStepUp(fn);
			load();
			onchange?.();
		} catch (e) {
			error = { text: errText(e), raw: errRaw(e) };
		} finally {
			busy = false;
		}
	}
	function add(e: SubmitEvent) {
		e.preventDefault();
		const pattern = senderPattern(nr.pattern);
		if (!pattern) {
			error = { text: t('fu_err_pattern'), raw: '' };
			return;
		}
		const body = { pattern, profile_id: nr.profile_id, trust_unauthenticated: nr.trust_unauthenticated };
		act(async () => {
			await addSender(sourceId, body);
			nr = { pattern: '', profile_id: '', trust_unauthenticated: false };
		});
	}
	function savePw(e: SubmitEvent, ruleId: string) {
		e.preventDefault();
		if (busy || pwFor !== ruleId) return;
		const draft = passwords.open(sourceId, ruleId);
		const body = { password: pw.password, label: pw.label.trim() || null };
		act(async () => {
			await addPdfPassword(ruleId, body);
			if (passwords.current(draft)) openPassword(null);
		});
	}
	const profileName = (id: string) => profiles.find((p) => p.id === id)?.display_name ?? id.slice(0, 8);
</script>

<div class="sr">
	<div class="hd"><b>{t('fu_senders')}</b><span class="dim">{t('fu_senders_d')}</span></div>
	{#if error}<div class="p2err" role="alert" title={error.raw || undefined}>{error.text}</div>{/if}
	{#if !authChecked && (rules.data ?? []).some((r) => !r.trust_unauthenticated)}<div class="note" style="color:var(--watch)" role="note">{t('fu_sr_no_auth_d')}</div>{/if}
	{#if rules.error}
		<NotReady error={rules.error} onretry={load} />
	{:else}
		<div style="overflow-x:auto">
			<table class="t">
				<tbody>
					{#each rules.data ?? [] as r (r.id)}
						<tr>
							<td class="mono">{r.pattern}</td>
							<td>→ {profileName(r.profile_id)}</td>
							<td>
								{#if r.trust_unauthenticated}<span class="pill p-watch" title={t('fu_unauth_d')}><i aria-hidden="true"></i>{t('fu_unauth')}</span>{:else if authChecked}<span class="pill p-ok"><i aria-hidden="true"></i>DKIM/SPF</span>{:else}<span class="pill p-watch" title={t('fu_sr_no_auth_d')}><i aria-hidden="true"></i>{t('fu_sr_no_auth')}</span>{/if}
							</td>
							<td>
								{#each r.pdf_passwords as p (p.id)}
									<span class="chip pw"
										>🔑 {p.label ?? t('fu_pw_unnamed')}
										{#if removing === p.id}
											<button class="x on" title={t('fu_pw_remove_d')} disabled={busy} onclick={() => act(async () => { removing = null; await deletePdfPassword(p.id); })}>{t('fu_remove_yes')}</button>
											<button class="x" onclick={() => (removing = null)}>{t('i2_cancel')}</button>
										{:else}
											<button class="x" aria-label="{t('i2_remove')} {p.label ?? ''}" disabled={busy} onclick={() => (removing = p.id)}>×</button>
										{/if}</span
									>
								{/each}
								<button class="btn sm" onclick={() => openPassword(pwFor === r.id ? null : r.id)} aria-expanded={pwFor === r.id}>{t('fu_pw_add')}</button>
							</td>
							<td style="text-align:right;white-space:nowrap">
								{#if removing === r.id}
									<button class="btn sm no" disabled={busy} onclick={() => act(async () => { removing = null; await deleteSender(r.id); })}>{t('fu_remove_yes')}</button>
									<button class="btn sm" onclick={() => (removing = null)}>{t('i2_cancel')}</button>
								{:else}
									<button class="btn sm no" disabled={busy} onclick={() => (removing = r.id)}>{t('i2_remove')}</button>
								{/if}
							</td>
						</tr>
						{#if removing === r.id && r.pdf_passwords.length}
							<tr><td colspan="5"><div class="note" style="color:var(--watch)">{t('fu_sender_remove_d')}</div></td></tr>
						{/if}
						{#if r.pdf_passwords.some((p) => p.id === removing)}
							<tr><td colspan="5"><div class="note" style="color:var(--watch)">{t('fu_pw_remove_d')}</div></td></tr>
						{/if}
						{#if pwFor === r.id}
							<tr>
								<td colspan="5">
									<form use:appForm class="p2row" onsubmit={(e) => savePw(e, r.id)}>
										<input class="p2in mono" type="password" disabled={busy} bind:value={pw.password} required autocomplete="off" data-1p-ignore data-lpignore="true" data-bwignore data-form-type="other" placeholder={t('fu_pw')} aria-label={t('fu_pw')} />
										<input autocomplete="off" class="p2in" disabled={busy} bind:value={pw.label} maxlength="60" placeholder={t('fu_pw_label')} aria-label={t('fu_pw_label')} />
										<button class="btn sm pri" type="submit" disabled={busy}>{t('fu_pw_save')}</button>
										<span class="dim" style="font-size:11px">🔒 {t('fu_pw_d')}</span>
									</form>
								</td>
							</tr>
						{/if}
					{:else}
						<tr><td><div class="empty" style="padding:8px">{t('fu_senders_none')}</div></td></tr>
					{/each}
				</tbody>
			</table>
		</div>
	{/if}
	<form use:appForm class="p2row add" onsubmit={add}>
		<input autocomplete="off" class="p2in mono" style="flex:1;min-width:200px" bind:value={nr.pattern} required placeholder="resultados@labnorte.example" aria-label={t('fu_sender')} />
		<select class="p2in" bind:value={nr.profile_id} required aria-label={t('fu_f_profile')}>
			<option value="" disabled>{t('fu_f_profile_pick')}</option>
			{#each profiles as p (p.id)}<option value={p.id}>{p.display_name}</option>{/each}
		</select>
		<label class="ck" title={t('fu_unauth_d')}><input type="checkbox" bind:checked={nr.trust_unauthenticated} /> {t('fu_unauth')}</label>
		<button class="btn sm pri" type="submit" disabled={busy}>{t('fu_sender_add')}</button>
	</form>
	{#if nr.trust_unauthenticated}<div class="note" style="color:var(--watch)">{t('fu_unauth_d')}</div>{/if}
</div>

<style>
	.sr {
		border-top: 1px solid var(--line);
		margin-top: 8px;
		padding-top: 8px;
		display: grid;
		gap: 6px;
	}
	.hd {
		display: flex;
		gap: 8px;
		align-items: baseline;
		flex-wrap: wrap;
		font-size: 12px;
	}
	.pw {
		margin-right: 4px;
	}
	.x {
		background: none;
		border: 0;
		padding: 0 0 0 2px;
		color: var(--dim);
	}
	.x:hover,
	.x.on {
		color: var(--out);
	}
	.ck {
		display: inline-flex;
		align-items: center;
		gap: 5px;
		font-size: 12px;
	}
	.add {
		margin-top: 2px;
	}
</style>
