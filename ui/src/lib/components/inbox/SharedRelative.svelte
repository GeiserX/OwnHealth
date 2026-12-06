<script lang="ts">
	// A review item about a relative shared across the household (#305). A link or a change shows the
	// fields the file would change, each with take or keep; accept sends the choices with the digest the
	// reviewer saw, so a change made meanwhile sends the item back instead of overwriting it. A conflict
	// asks for one value per field. An adopt asks whether a profile's relative is the shared one.
	import { tf } from '#lib/components/pages1/util.svelte';
	import { acceptReview, dismissReview, getFamilyPreview, rejectReview } from '#lib/api/core';
	import type { FamilyPreview, ReviewItem } from '#lib/api/types';
	import { t } from '#lib/i18n/index.svelte';
	import {
		acceptEdits,
		defaultChoices,
		defaultConflictChoices,
		fieldKey,
		fieldValue,
		keepLocalEdits,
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
	let target = $state<string | undefined>(undefined);
	let choices = $state<Record<string, FieldChoice>>({});

	async function load(ancestor?: string) {
		failed = false;
		try {
			preview = await getFamilyPreview(item.id, ancestor);
			choices = kind === 'family_conflict' ? defaultConflictChoices(preview) : defaultChoices(preview);
		} catch {
			failed = true;
		}
	}
	$effect(() => {
		if (kind !== 'family_adopt') load(target);
	});
	const unavailable = $derived(failed || !!preview?.unavailable);
	const candidates = $derived(preview?.candidates ?? []);
	const accept = () => onact(() => acceptReview(item.id, preview ? acceptEdits(preview, choices) : undefined));
	const acceptConflict = () => onact(() => acceptReview(item.id, { choices }));
	const sameValue = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);
</script>

<div class="sr">
	<div class="dim" style="font-size:11.5px">{t('i2_fs_' + kind.slice('family_'.length) + '_d')}</div>
	{#if kind === 'family_adopt'}
		<div class="acts">
			<button class="btn sm ok" disabled={busy} onclick={() => onact(() => acceptReview(item.id))}>{t('i2_accept')}</button>
			<button class="btn sm" disabled={busy} onclick={() => onact(() => dismissReview(item.id))}>{t('i2_dismiss')}</button>
		</div>
	{:else if kind === 'family_conflict'}
		{#if unavailable}
			<div class="dim" style="font-size:11.5px;color:var(--watch)">{t('i2_fs_unavailable')}</div>
		{:else if preview}
			{#each preview.conflicts ?? [] as c (c.field)}
				<fieldset>
					<legend>{t(fieldKey(c.field))}</legend>
					<label><input type="radio" name="{item.id}-{c.field}" checked={choices[c.field] === 'keep'} disabled={busy} onchange={() => (choices[c.field] = 'keep')} /> {t('i2_fs_current')} · {fieldValue(c.field, c.current, word)}</label>
					{#each c.values.filter((v) => !sameValue(v, c.current)) as v, i (i)}
						<label><input type="radio" name="{item.id}-{c.field}" disabled={busy} onchange={() => (choices[c.field] = { value: v })} /> {fieldValue(c.field, v, word)}</label>
					{/each}
				</fieldset>
			{/each}
		{/if}
		<div class="acts">
			{#if !unavailable && preview}<button class="btn sm ok" disabled={busy} onclick={acceptConflict}>{t('i2_accept')}</button>{/if}
			<button class="btn sm" disabled={busy} onclick={() => onact(() => dismissReview(item.id))}>{t('i2_dismiss')}</button>
		</div>
	{:else}
		{#if candidates.length > 1}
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
		{#if unavailable}
			<div class="dim" style="font-size:11.5px;color:var(--watch)">{t('i2_fs_unavailable')}</div>
		{:else if preview && !preview.ancestor_id}
			<div class="dim" style="font-size:11.5px">{t('i2_fs_choose')}</div>
		{:else if preview && !(preview.fields ?? []).length}
			<div class="dim" style="font-size:11.5px">{t('i2_fs_no_fields')}</div>
		{:else if preview}
			<table class="t fs">
				<thead><tr><th></th><th>{t('i2_fs_current')}</th><th>{t('i2_fs_incoming')}</th><th></th></tr></thead>
				<tbody>
					{#each preview.fields ?? [] as f (f.field)}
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
		<div class="acts">
			{#if !unavailable && preview?.ancestor_id}<button class="btn sm ok" disabled={busy} onclick={accept}>{t('i2_accept')}</button>{/if}
			<button class="btn sm" disabled={busy} onclick={() => onact(() => acceptReview(item.id, keepLocalEdits()))}>{t('i2_fs_keep_local')}</button>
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
