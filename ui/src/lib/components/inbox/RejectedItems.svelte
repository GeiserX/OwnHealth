<script lang="ts">
	import { listReview } from '#lib/api';
	import type { ReviewItem } from '#lib/api/types';
	import { Loader } from '#lib/components/pages1/util.svelte';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import { recoverable } from '#lib/logic/reviewModel';

	let {profile, busy, revision, title, reopen}: {
		profile:string; busy:boolean; revision:number; title:(item:ReviewItem)=>string; reopen:(item:ReviewItem)=>void
	}=$props();
	let open=$state(false);
	let offset=$state(0);
	const size=20;
	const result=new Loader<ReviewItem[]>();
	function load() {
		const start=offset, slug=profile;
		void revision;
		if (open) result.run(async()=> (await listReview({profile:slug,status:'rejected',limit:size+1,offset:start})).items,slug+start);
	}
	$effect(load);
</script>

<button class="btn sm" aria-expanded={open} onclick={()=>open=!open}>{t('rv_rejected')}</button>
{#if open}
	<div class="card">
		{#if result.error}<NotReady error={result.error} onretry={load} />
		{:else if result.loading}<p>{t('loading')}</p>
		{:else}
			{#each result.data?.slice(0,size) ?? [] as item (item.id)}
				<div>
					{title(item)} · {item.decided_at?.slice(0,10)}
					{#if recoverable(item)}
						<button disabled={busy} class="btn sm" aria-label={t('rv_reopen')+' · '+title(item)} onclick={()=>reopen(item)}>{t('rv_reopen')}</button>
					{/if}
				</div>
			{:else}<p>{t('i2_mc_empty')}</p>{/each}
			{#if offset}<button class="btn sm" onclick={()=>offset-=size}>{t('i2_back')}</button>{/if}
			{#if (result.data?.length ?? 0)>size}<button class="btn sm" onclick={()=>offset+=size}>{t('rv_next')}</button>{/if}
		{/if}
	</div>
{/if}
