<script lang="ts">
	import { listFamily } from '#lib/api/family';
	import { listRecords, searchObservations } from '#lib/api';
	import type { ObservationOut, ProfileSummary, RecordOut, ReviewItem } from '#lib/api/types';
	import { Loader } from '#lib/components/pages1/util.svelte';
	import { openSource } from '#lib/components/pages1/source.svelte';
	import SourceChip from '#lib/components/SourceChip.svelte';
	import DocumentFileLink from '#lib/components/pages2/DocumentFileLink.svelte';
	import { t, i18n } from '#lib/i18n/index.svelte';
	import { storedValuesUnknown } from '#lib/logic/mcp_change';
	import { fieldLabel, kindLabels, readable, type reviewModel } from '#lib/logic/reviewModel';

	let {item, view, profile, docName, onverified}: {
		item:ReviewItem; view:ReturnType<typeof reviewModel>; profile:ProfileSummary; docName:(id:string)=>string; onverified:(ok:boolean)=>void
	} = $props();
	const old = new Loader<ObservationOut | null>();
	const replaced = new Loader<Pick<RecordOut,'title'|'detail'|'src'> | null>();
	const family = new Loader<Awaited<ReturnType<typeof listFamily>>>();
	$effect(() => {
		if (view.type === 'amendment') onverified(!!old.data);
		if (view.type === 'projection' && view.replacing) onverified(!!replaced.data);
	});
	$effect(() => {
		const slug=profile.slug;
		if (view.type === 'amendment') {
			const id=view.oldId;
			old.run(async()=> (await searchObservations(slug,{category:'laboratory'})).items.find(row=>row.id===id) ?? null, slug+id);
		}
		if ((view.type==='projection' || view.type==='proposal') && view.kind==='family_member') {
			family.run(()=>listFamily(slug),slug);
			if (view.type === 'projection' && view.replacing) {
				const id=item.payload.supersedes;
				replaced.run(async()=>{
					const previous=(await listFamily(slug)).items.find(row=>!row.masked && row.id===id);
					return previous ? {title:previous.name ?? t('rv_member'), detail:{...previous}, src:previous.src ?? ''} : null;
				},slug+id);
			}
		} else if (view.type === 'projection' && view.replacing) {
			const id=item.payload.supersedes;
			const kind=view.kind as RecordOut['kind'];
			replaced.run(async()=> (await listRecords(slug,kind,true)).items.find(row=>row.id===id) ?? null,slug+id);
		}
	});
	const value = (key:string,v:unknown)=>readable(key,v,t,i18n.lang,docName,family.data?.catalog);
	const checks = $derived(Array.isArray(item.payload.checks) ? item.payload.checks as {ok?:boolean;reason?:string;code?:string}[] : []);
	const checkLabel = (key:string) => t(key) === key ? t('i2_reason_other') : t(key);
</script>

{#if view.type === 'amendment'}
	<b>{view.name}</b>
	<div>{t('i2_mc_before')} · {view.before} {old.data?.printed.unit ?? ''} · {old.data?.date ?? '—'}
		{#if old.data}<SourceChip src={old.data.src} label={old.data.src_label ?? t('open_src')} onopen={openSource} />{/if}
		{#if !old.loading && !old.data}<span class="dim">{t('rv_no_preview')}</span>{/if}
		{#if view.oldFile}<DocumentFileLink id={view.oldFile} label={docName(view.oldFile) || t('i2_open_doc')} {profile} />{/if}
	</div>
	<div>{t('rv_proposed')} · {view.after} · {view.date}</div>
{:else if view.type === 'assignment'}
	<div>{t('i2_mc_before')} · {profile.display_name}</div>
	<div>{t('rv_proposed')} · {view.destination?.display_name ?? t('cp_link_unavailable')}</div>
{:else if view.type === 'unsupported'}
	<div>{t('rv_no_projection')}</div>
{:else if view.type === 'unverified'}
	<div>{t('rv_no_preview')}</div>
{:else if view.type === 'genome'}
	<div>{view.summary} · {view.releases}</div>
	{#if view.event && profile.scopes.includes('read:genome')}
		<a href="/genome#event-{encodeURIComponent(view.event)}">{t('gen_cv_see')}</a>
	{/if}
	<div class="dim">{t('rv_read')}</div>
{:else if view.type === 'proposal' || view.type === 'projection'}
	{#if view.type === 'projection'}
		<b>{t(kindLabels[view.kind])} · {profile.display_name}</b>
		{#if view.replacing}
			<div>{t('i2_mc_before')} · {replaced.data?.title ?? t('cp_link_unavailable')}
				{#if replaced.data?.src}<SourceChip src={replaced.data.src} label={t('open_src')} onopen={openSource} />{/if}
			</div>
		{/if}
	{:else}
		{#if view.target}<div><b>{t(view.kind==='procedure'?'i2_mc_target':'i2_mc_before')} · {view.target}</b></div>{/if}
		{#if storedValuesUnknown(view.change)}<div style="color:var(--watch)">{t('i2_mc_stored_unknown')}</div>{/if}
		{#if view.change.draft.reason}<div>{t('i2_mc_reason')} · {view.change.draft.reason}</div>{/if}
	{/if}
	<dl>
		{#each view.fields as row (row.field)}
			<dt>{fieldLabel(row.field,t)}</dt>
			<dd>
				{#if row.hasBefore || (view.type==='projection' && replaced.data && row.field in replaced.data.detail)}
					<div class="dim">{t('i2_mc_before')} · {value(row.field,row.hasBefore ? row.before : replaced.data?.detail[row.field])}</div>
				{/if}
				{value(row.field,row.after)}
			</dd>
		{/each}
	</dl>
{/if}

{#if view.type!=='genome'}
	{#each checks.filter(c=>!c.ok) as check,i (i)}
		<div class="dim">{checkLabel(check.code ? 'i2_mc_check_'+check.code : 'i2_reason_'+check.reason)}</div>
	{/each}
	{#if item.document_id}<DocumentFileLink id={item.document_id} label={docName(item.document_id)||t('i2_open_doc')} {profile} />{/if}
	{#each item.context_src_ids ?? [] as src,i (i)}
		<SourceChip {src} label={t('open_src')+' '+(i+1)} onopen={openSource} />
	{/each}
{/if}
<style>
	dl { display:grid; grid-template-columns:fit-content(9rem) minmax(0,1fr); gap:3px 10px; margin:6px 0; font-size:0.9em }
	dt { color:var(--dim) }
	dd { margin:0; overflow-wrap:anywhere; white-space:pre-wrap }
</style>
