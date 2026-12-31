<script lang="ts">
	import { getGenomeEvents } from '#lib/api';
	import type { GenomeEvent, GenomeEvents } from '#lib/api/types';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { Loader } from '#lib/components/pages1/util.svelte';
	import { day } from '#lib/components/pages2/fmt';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { comparisonStart } from '#lib/logic/genome';
	import GenomeHistory from './GenomeEvents.svelte';
	import words from './comparison-words.json';

	interface DatasetComparison {
		id: string;
		assay: string;
		imported_at: string;
		lifecycle: 'current' | 'superseded';
		facts_release: string | null;
		last_compared_release: string | null;
		state: 'awaiting_comparison' | 'compared' | 'failed' | 'unsupported';
		basis: 'vcf' | 'facts_only' | null;
		starts_release?: string | null;
		starts_next?: boolean;
		src: string;
	}

	type ComparisonFeed = Omit<GenomeEvents, 'events'> & {
		datasets?: DatasetComparison[];
		events: (GenomeEvent & { dataset_id?: string })[];
	};

	let {
		profile,
		rev,
		datasetSource,
		release = $bindable(null)
	}: {
		profile: string;
		rev: unknown;
		datasetSource?: string;
		release?: { source: string; date: string } | null;
	} = $props();

	const view = new Loader<ComparisonFeed>();
	let attempt = $state(0);
	let revN = 0;
	let lastRev: unknown;
	$effect(() => {
		const p = profile;
		if (rev !== lastRev) {
			lastRev = rev;
			revN++;
		}
		view.run(() => getGenomeEvents(p), `${p}/${revN}/${attempt}`);
	});

	const datasets = $derived(view.data?.datasets ?? []);
	const selected = $derived(datasets.find((d) => d.src === datasetSource));
	$effect(() => {
		release = selected?.last_compared_release ? { source: selected.src, date: selected.last_compared_release } : null;
	});

	const changes = $derived(new Set(view.data?.events.filter((e) => e.dataset_id).map((e) => `${e.dataset_id}/${e.release_to}`)));
	const copy = $derived(words[i18n.lang]);
	const stateTone: Record<DatasetComparison['state'], string> = {
		compared: 'p-ok',
		awaiting_comparison: 'p-watch',
		failed: 'p-out',
		unsupported: 'p-stale'
	};
</script>

{#if view.error || (view.loading && datasetSource) || datasets.length}
	<section class="card gcomp" aria-labelledby="gcomp-h">
		<h3 id="gcomp-h">{copy.title}</h3>
		{#if view.error}
			<NotReady error={view.error} onretry={() => attempt++} />
		{:else if view.loading}
			<div class="empty">{t('loading')}</div>
		{:else}
			<ul class="rows">
				{#each datasets as d (d.id)}
					{@const start = comparisonStart(d)}
					<li>
						<div class="head">
							<b>{d.assay.toUpperCase()}</b>
							<span class="pill {stateTone[d.state]}"><i aria-hidden="true"></i>{copy[d.state]}</span>
							{#if d.lifecycle === 'superseded'}
								<span class="pill p-stale">{t('src_st_superseded')}</span>
							{/if}
						</div>
						<div class="meta dim num">
							<span>{t('i2_ingested')} {day(d.imported_at)}</span>
							{#if d.facts_release}
								<span>{copy.facts_release.replace('{release}', d.facts_release)}</span>
							{/if}
							{#if d.last_compared_release}
								<span>{copy.last_compared.replace('{release}', day(d.last_compared_release))}</span>
							{/if}
						</div>
						{#if d.basis}
							<div class="meta muted">{copy[d.basis]}</div>
						{/if}
						{#if d.state === 'compared' && d.last_compared_release && !changes.has(`${d.id}/${d.last_compared_release}`)}
							<div class="meta muted">{copy.no_visible_changes}</div>
						{/if}
						{#if start}
							<div class="meta">{copy[start].replace('{release}', d.starts_release ? day(d.starts_release) : '')}</div>
						{/if}
						{#if d.state === 'failed' || d.state === 'unsupported'}
							<div class="meta">{copy[d.state === 'failed' ? 'failed_help' : 'unsupported_help']}</div>
						{/if}
					</li>
				{/each}
			</ul>
		{/if}
	</section>
{/if}
{#if view.data && (datasets.length || view.data.events.length || datasetSource)}
	<GenomeHistory history={view.data} />
{/if}

<style>
	.gcomp {
		margin-top: 12px;
	}
	.rows {
		list-style: none;
		margin: 0;
		padding: 0;
	}
	.rows li {
		padding: 8px 0;
		border-top: 1px solid var(--line);
	}
	.rows li:first-child {
		border-top: 0;
		padding-top: 4px;
	}
	.head {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 6px 8px;
		font-size: 12.5px;
	}
	.meta {
		display: flex;
		flex-wrap: wrap;
		gap: 4px 12px;
		margin-top: 4px;
		font-size: 11.5px;
	}
</style>
