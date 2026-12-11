<script lang="ts">
	import { approveArchive, previewArchive, type ArchiveRow } from '#lib/api/archive';
	import { documentFileUrl } from '#lib/api';
	import { Loader, tf } from '#lib/components/pages1/util.svelte';
	import { t } from '#lib/i18n/index.svelte';

	let { id, name, person, ondone }: { id: string; name: string; person: string; ondone: () => void } = $props();
	const data = new Loader<Awaited<ReturnType<typeof previewArchive>>>();
	const rows = $derived(data.data?.rows ?? []);
	const exact = $derived(rows.filter((row) => row.outcome === 'exact').length);
	let selected = $state<string>();
	let busy = $state(false);
	let error = $state(false);
	let accepted = $state<number>();
	function load() { return data.run(() => previewArchive(id), id); }
	$effect(() => { void id; void load(); });

	async function approve(row?: ArchiveRow, target?: string) {
		const version = data.data?.version;
		if (busy || !version) return;
		busy = true;
		error = false;
		try {
			const result = await approveArchive(id, version, row?.key, target);
			accepted = result.accepted;
			selected = undefined;
			await load();
			ondone();
		} catch {
			error = true;
			await load();
		} finally {
			busy = false;
		}
	}

	function values(value: string | null, unit: string | null) {
		return [value, unit].filter(Boolean).join(' ');
	}
</script>

<section class="card clinical-review" aria-label={t('arc_review')}>
	<div class="p2row">
		<h2>{t('arc_review')}</h2>
		<button class="btn sm" onclick={load} disabled={busy || data.loading}>{t('arc_refresh')}</button>
	</div>
	<p>{person} · {name}</p>
	{#if data.loading}<p role="status">{t('loading')}</p>{/if}
	{#if data.error || error}<p role="alert">{t('arc_error')}</p>{/if}
	{#if accepted != null}<p role="status">{tf('arc_accepted', { n: accepted })}</p>{/if}
	{#if !data.loading && !data.error && !rows.length}
		<p>{t('arc_empty')}</p>
	{/if}
	{#if exact}
		<button class="btn pri" onclick={() => approve()} disabled={busy || data.loading}>
			{tf('arc_batch', { n: exact })}
		</button>
	{/if}
	{#if rows.length}
		<ul class="archive-rows">
			{#each rows as row (row.key)}
				<li>
					<button class="btn sm row-toggle" aria-expanded={selected === row.key}
						onclick={() => (selected = selected === row.key ? undefined : row.key)}>
						<span>{row.label ?? (row.line == null ? t('arc_row') : tf('arc_line', { n: row.line }))}</span>
						<span class="dim">{t('arc_' + row.outcome)}</span>
					</button>
					{#if selected === row.key}
						<div class="archive-detail">
							{#if row.kind}<div class="dim">{t('arc_kind_' + row.kind)}</div>{/if}
							{#if row.line != null}<div class="dim">{tf('arc_line', { n: row.line })}</div>{/if}
							{#if row.value || row.detail || row.date}
								<p>{[values(row.value, row.unit), row.detail, row.date].filter(Boolean).join(' · ')}</p>
							{/if}
							{#if row.reasons.length}
								<p class="dim">{row.reasons.map((reason) => t('i2_reason_' + reason)).join(' · ')}</p>
							{/if}
							{#if row.document_id && row.page}
								<a href="{documentFileUrl(row.document_id)}#page={row.page}" target="_blank" rel="noopener">
									{tf('arc_page', { n: row.page })}
								</a>
							{/if}
							{#if row.matches.length}
								<p>{t('arc_saved')}</p>
								<ul>
									{#each row.matches as fact (fact.id)}
										<li>
											{[fact.label, values(fact.value, fact.unit), fact.detail, fact.date].filter(Boolean).join(' · ')}
											{#if fact.exact && ['exact', 'ambiguous', 'identity'].includes(row.outcome)}
												<button class="btn sm" disabled={busy || data.loading} onclick={() => approve(row, fact.id)}>
													{t('arc_link')}
												</button>
											{/if}
										</li>
									{/each}
								</ul>
							{/if}
							{#if row.line == null && (row.outcome === 'unmatched' || row.outcome === 'linked')}
								<button class="btn sm" disabled={busy || data.loading} onclick={() => approve(row)}>
									{t(row.outcome === 'linked' ? 'arc_close' : 'arc_add')}
								</button>
							{/if}
						</div>
					{/if}
				</li>
			{/each}
		</ul>
	{/if}
</section>

<style>
	.clinical-review { min-width: 0; align-self: start; }
	h2 { font-size: 1rem; margin: 0; }
	p { margin: .45rem 0; }
	.archive-rows { list-style: none; padding: 0; margin: .65rem 0 0; }
	.archive-rows > li { border-top: 1px solid var(--line); padding: .35rem 0; }
	.row-toggle { width: 100%; justify-content: space-between; display: flex; flex-wrap: wrap; gap: .3rem; text-align: left; white-space: normal; }
	.archive-detail { padding: .4rem; overflow-wrap: anywhere; }
</style>
