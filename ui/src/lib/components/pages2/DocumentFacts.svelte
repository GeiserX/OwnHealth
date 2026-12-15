<script lang="ts">
	import { documentFacts, type AcceptedDocumentFact } from '#lib/api/archive';
	import { documentFileUrl } from '#lib/api';
	import { Loader, tf } from '#lib/components/pages1/util.svelte';
	import { t } from '#lib/i18n/index.svelte';

	let { id, name }: { id: string; name: string } = $props();
	const data = new Loader<Awaited<ReturnType<typeof documentFacts>>>();
	function load() { return data.run(() => documentFacts(id), id); }
	const reading = (value: string | null, unit: string | null) => [value, unit].filter(Boolean).join(' ');
	/** The saved reading, comparator included. The print is labelled apart when this page printed another one. */
	function shown(fact: AcceptedDocumentFact) {
		const saved = reading(fact.saved_value == null ? null : (fact.saved_cmp ?? '') + fact.saved_value, fact.saved_unit);
		const printed = reading(fact.value, fact.unit);
		return [t('arc_kind_' + fact.kind), fact.label, saved, printed && printed !== saved ? tf('arc_printed', { v: printed }) : '']
			.filter(Boolean).join(' · ');
	}
	$effect(() => { void id; void load(); });
</script>

<section aria-label={t('arc_facts')}>
	<h3>{t('arc_facts')} · {name}</h3>
	{#if data.error}
		<p role="alert">{t('arc_error')}</p>
		<button class="btn sm" onclick={load}>{t('arc_refresh')}</button>
	{:else if data.loading}
		<p role="status">{t('loading')}</p>
	{:else if data.data?.facts.length}
		<ul>
			{#each data.data.facts as fact (fact.src_id + ':' + fact.kind + ':' + fact.id)}
				<li>
					{shown(fact)}
					{#if fact.page}
						<a href="{documentFileUrl(id)}#page={fact.page}" target="_blank" rel="noopener">{tf('arc_page', { n: fact.page })}</a>
					{/if}
				</li>
			{/each}
		</ul>
	{:else}
		<p>{t('arc_no_facts')}</p>
	{/if}
</section>

<style>
	h3 { overflow-wrap: anywhere; }
	li { margin-bottom: .3rem; overflow-wrap: anywhere; }
</style>
