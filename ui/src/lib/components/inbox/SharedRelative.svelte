<script lang="ts">
	// A review item about a relative shared across the household (#305). A link or a change shows the
	// fields the file would change, each with take or keep; accept sends the choices with the digest the
	// reviewer saw, so a change made meanwhile sends the item back instead of overwriting it. A conflict
	// asks for one value per field, with its digest too. An adopt asks whether a profile's relative is
	// the shared one, with the same preview and digest as a link. Only the newest preview shows, accept
	// waits until the preview of the selected target has arrived, so it never sends another target's
	// digest, and an approval that comes back stale (409) asks for the preview again.
	import { tf } from '#lib/components/pages1/util.svelte';
	import { acceptReview, dismissReview, getFamilyPreview, rejectReview } from '#lib/api/core';
	import type { FamilyPreview, ReviewItem } from '#lib/api/types';
	import { t } from '#lib/i18n/index.svelte';
	import {
		acceptEdits,
		adoptEdits,
		approvable,
		choicesAfterReload,
		conflictEdits,
		fieldKey,
		fieldValue,
		keepLocalEdits,
		latestOnly,
		previewNotices,
		reloadOnStale,
		showsTargetPicker,
		type FieldChoice
	} from '#lib/logic/sharedFamily';

	let {
		item,
		busy = false,
		onact
	}: {
		item: ReviewItem;
		busy?: boolean;
		onact: (fn: () => Promise<unknown>) => void;
	} = $props();

	const word = (k: string, v?: Record<string, string | number>) => (v ? tf(k, v) : t(k));
	const kind = $derived(item.kind);
	let preview = $state<FamilyPreview | null>(null);
	let failed = $state(false);
	let pending = $state(false);
	let target = $state<string | undefined>(undefined);
	let choices = $state<Record<string, FieldChoice>>({});
	const requests = latestOnly();

	async function load(ancestor?: string) {
		const newest = requests.start();
		failed = false;
		pending = true;
		try {
			const next = await getFamilyPreview(item.id, ancestor);
			if (!newest()) return;
			// a reload of the same decision keeps the reviewer's choices
			choices = choicesAfterReload(preview, next, choices, kind === 'family_conflict');
			preview = next;
		} catch {
			if (newest()) failed = true;
		} finally {
			if (newest()) pending = false;
		}
	}
	$effect(() => {
		load(target);
	});
	// a request that failed is not an answer: it offers a retry, never the "not yours to open" notice
	const unavailable = $derived(!failed && !!preview?.unavailable);
	const candidates = $derived(preview?.candidates ?? []);
	// the preview of the selected target, once it has arrived; nothing to approve before that
	const ready = $derived(failed ? null : approvable(preview, target, pending));
	const keep = $derived(pending ? null : keepLocalEdits(preview));
	const notices = $derived(previewNotices(ready));
	// a stale approval leaves the item in place: its preview is asked for again
	const send = (edits: Record<string, unknown>) => onact(reloadOnStale(() => acceptReview(item.id, edits), () => load(target)));
	const accept = () => {
		if (ready) send(acceptEdits(ready, choices));
	};
	const acceptConflict = () => {
		const edits = ready && conflictEdits(ready, choices);
		if (edits) send(edits);
	};
	const acceptAdopt = () => {
		const edits = adoptEdits(ready);
		if (edits) send(edits);
	};
	const keepLocal = () => {
		if (keep) send(keep);
	};
	const sameValue = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);
	const chose = (field: string, v: unknown) => {
		const c = choices[field];
		return typeof c === 'object' && sameValue(c.value, v);
	};
	const warns = (n: string) => n === 'i2_fs_relinks' || n === 'i2_fs_restricts' || n === 'i2_fs_drops_links';
</script>

{#snippet retry()}
	<div class="dim" style="font-size:11.5px;color:var(--watch)">
		{t('i2_fs_failed')}
		<button class="btn sm" disabled={busy || pending} onclick={() => load(target)}>{t('retry')}</button>
	</div>
{/snippet}

<div class="sr">
	<div class="dim" style="font-size:11.5px">{t('i2_fs_' + kind.slice('family_'.length) + '_d')}</div>
	{#if kind === 'family_adopt'}
		{#if failed}
			{@render retry()}
		{:else if unavailable}
			<div class="dim" style="font-size:11.5px;color:var(--watch)">{t('i2_fs_unavailable')}</div>
		{:else if ready}
			{#each notices as n (n)}<div class="dim" style="font-size:11.5px{warns(n) ? ';color:var(--watch)' : ''}">{t(n)}</div>{/each}
			{#if (ready.dropped_edges ?? []).length}
				<ul class="dim" style="font-size:11.5px;margin:4px 0 0;padding-left:16px">
					{#each ready.dropped_edges ?? [] as e (e.id)}
						<li>{e.from_member_id} → {e.to_member_id ?? '—'} ({e.relationship})</li>
					{/each}
				</ul>
			{/if}
			{#if (ready.fields ?? []).length}
				<table class="t fs">
					<thead><tr><th></th><th>{t('i2_fs_current')}</th><th>{t('i2_fs_incoming')}</th></tr></thead>
					<tbody>
						{#each ready.fields ?? [] as f (f.field)}
							<tr>
								<td>{t(fieldKey(f.field))}</td>
								<td class="dim">{fieldValue(f.field, f.current, word)}</td>
								<td>{fieldValue(f.field, f.incoming, word)}</td>
							</tr>
						{/each}
					</tbody>
				</table>
			{/if}
		{/if}
		<div class="acts">
			{#if !failed && !unavailable && preview}<button class="btn sm ok" disabled={busy || !adoptEdits(ready)} onclick={acceptAdopt}>{t('i2_accept')}</button>{/if}
			<button class="btn sm" disabled={busy} onclick={() => onact(() => dismissReview(item.id))}>{t('i2_dismiss')}</button>
		</div>
	{:else if kind === 'family_conflict'}
		{#if failed}
			{@render retry()}
		{:else if unavailable}
			<div class="dim" style="font-size:11.5px;color:var(--watch)">{t('i2_fs_unavailable')}</div>
		{:else if ready}
			<!-- the relative's name, from the preview the reviewer may read; an unavailable one stays anonymous -->
			{#if ready.display_name}<div style="font-size:12px">{ready.display_name}</div>{/if}
			{#each ready.conflicts ?? [] as c (c.field)}
				{@const curIdx = c.values.findIndex((v) => sameValue(v, c.current))}
				{@const curSrc = curIdx >= 0 ? (c.sources?.[curIdx] ?? []).map((s) => s.filename).join(', ') : ''}
				<fieldset>
					<legend>{t(fieldKey(c.field))}</legend>
					<label><input type="radio" name="{item.id}-{c.field}" checked={choices[c.field] === 'keep'} disabled={busy} onchange={() => (choices[c.field] = 'keep')} /> {t('i2_fs_current')} · {fieldValue(c.field, c.current, word)}{#if curSrc} <span class="dim">({curSrc})</span>{/if}</label>
					{#each c.values as v, i (i)}
						{#if !sameValue(v, c.current)}
							{@const src = (c.sources?.[i] ?? []).map((s) => s.filename).join(', ')}
							<label><input type="radio" name="{item.id}-{c.field}" checked={chose(c.field, v)} disabled={busy} onchange={() => (choices[c.field] = { value: v })} /> {fieldValue(c.field, v, word)}{#if src} <span class="dim">({src})</span>{/if}</label>
						{/if}
					{/each}
					{#if c.withheld_by}
						<div class="dim" style="font-size:11.5px">{word('i2_fs_withheld_by', { field: t(fieldKey(c.withheld_by.field)), value: fieldValue(c.withheld_by.field, c.withheld_by.value, word) })}</div>
					{/if}
				</fieldset>
			{/each}
		{/if}
		<div class="acts">
			{#if !failed && !unavailable && preview}<button class="btn sm ok" disabled={busy || !ready} onclick={acceptConflict}>{t('i2_accept')}</button>{/if}
			<button class="btn sm" disabled={busy} onclick={() => onact(() => dismissReview(item.id))}>{t('i2_dismiss')}</button>
		</div>
	{:else}
		{#if showsTargetPicker(preview)}
			<label class="dim" style="font-size:11.5px">
				{t('i2_fs_target')}
				<select bind:value={target} disabled={busy}>
					{#if !preview?.ancestor_id}<option value={undefined} disabled>{t('i2_fs_choose')}</option>{/if}
					{#each candidates as c (c.id)}
						<option value={c.id}>{c.display_name ?? t('i2_fs_unnamed')}</option>
					{/each}
				</select>
			</label>
		{/if}
		{#if failed}
			{@render retry()}
		{:else if unavailable}
			<div class="dim" style="font-size:11.5px;color:var(--watch)">{t('i2_fs_unavailable')}</div>
		{:else if preview && !preview.ancestor_id}
			<div class="dim" style="font-size:11.5px">{t('i2_fs_choose')}</div>
		{:else if !ready}
			<!-- the selected target's preview is on its way -->
		{:else}
			{#each notices as n (n)}<div class="dim" style="font-size:11.5px{warns(n) ? ';color:var(--watch)' : ''}">{t(n)}</div>{/each}
			{#if (ready.fields ?? []).length}
			<table class="t fs">
				<thead><tr><th></th><th>{t('i2_fs_current')}</th><th>{t('i2_fs_incoming')}</th><th></th></tr></thead>
				<tbody>
					{#each ready.fields ?? [] as f (f.field)}
						<tr>
							<td>{t(fieldKey(f.field))}</td>
							<td class="dim">{fieldValue(f.field, f.current, word)}</td>
							<td>{fieldValue(f.field, f.incoming, word)}</td>
							<td style="white-space:nowrap">
								<label><input type="radio" name="{item.id}-{f.field}" checked={choices[f.field] === 'take'} disabled={busy} onchange={() => (choices[f.field] = 'take')} /> {t('i2_fs_take')}</label>
								<label><input type="radio" name="{item.id}-{f.field}" checked={choices[f.field] === 'keep'} disabled={busy} onchange={() => (choices[f.field] = 'keep')} /> {t('i2_fs_keep')}</label>
							</td>
						</tr>
					{/each}
				</tbody>
			</table>
			{/if}
		{/if}
		<div class="acts">
			{#if !failed && !unavailable && preview?.ancestor_id}<button class="btn sm ok" disabled={busy || !ready} onclick={accept}>{t('i2_accept')}</button>{/if}
			<button class="btn sm" disabled={busy || !keep} onclick={keepLocal}>{t('i2_fs_keep_local')}</button>
			<button class="btn sm no" disabled={busy} onclick={() => onact(() => rejectReview(item.id, 'rejected in review'))}>{t('i2_reject')}</button>
		</div>
	{/if}
</div>

<style>
	.sr {
		display: grid;
		gap: 6px;
		margin-top: 4px;
	}
	.acts {
		display: flex;
		gap: 6px;
		flex-wrap: wrap;
	}
	fieldset {
		border: 1px solid var(--line, rgba(255, 255, 255, 0.12));
		padding: 4px 8px;
		display: grid;
		gap: 2px;
		font-size: 12px;
	}
	table.fs {
		font-size: 12px;
	}
	label {
		margin-right: 8px;
	}
</style>
