<script lang="ts">
	// Mockup screen #drug-check, the Medications screen: the medicines and supplements taken now (dose,
	// schedule, since when, why, who prescribed them, the codes the source sent, PGx badges), the history
	// of each medicine (a pause and a restart, corrected versions), and the check-a-drug box.
	import '#lib/components/pages2/pages2.css';
	import { goto } from '$app/navigation';
	import { getDrugCheckView, listRecords } from '#lib/api';
	import { ApiError } from '#lib/api/core';
	import type { DrugCheckView, RecordOut } from '#lib/api/types';
	import DrugCheckCard from '#lib/components/DrugCheckCard.svelte';
	import ManualEntry from '#lib/components/ManualEntry.svelte';
	import SourceChip from '#lib/components/SourceChip.svelte';
	import SupplementsCard from '#lib/components/SupplementsCard.svelte';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import SourcePanel from '#lib/components/pages1/SourcePanel.svelte';
	import { openSource } from '#lib/components/pages1/source.svelte';
	import { Loader, cap, tf } from '#lib/components/pages1/util.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { phenotypeText } from '#lib/logic/genome';
	import { scheduleLine } from '#lib/logic/manual_entry';
	import { isActionable } from '#lib/logic/health';
	import { DECISION_RECORDED, appliesToGene, codeChips, conflictOf, courseDates, decisionOf, decisionReasonOf, drugOf, geneCheck, historyGroups, medicationState, onlyByCode, otherName, pgxFor, replacedReason, uncalledGenes, type PgxViews } from '#lib/logic/meds';
	import { currentProfile } from '#lib/state/app.svelte';

	const prof = $derived(currentProfile());
	const canWrite = $derived(!!prof && prof.role !== 'viewer');
	const today = new Date().toISOString().slice(0, 10);
	const meds = new Loader<RecordOut[]>();
	const pgx = new Loader<PgxViews<DrugCheckView>>();
	let adding = $state(false);
	let correcting = $state<string | null>(null);
	// the current row whose "I no longer take this" form is open
	let stopping = $state<string | null>(null);

	function load() {
		const slug = prof?.slug;
		if (!slug) return;
		meds.run(async () => (await listRecords(slug, 'medication', true)).items, slug);
	}
	$effect(load);
	// An open form belongs to the profile it was opened for: another profile closes it, so a draft
	// typed for one person is never saved to another. Before the DOM updates, so no frame shows it.
	const profSlug = $derived(prof?.slug);
	$effect.pre(() => {
		void profSlug;
		adding = false;
		correcting = null;
		stopping = null;
	});
	// Each change to the medicines counts up, so the drug check below asks again: a medicine just stopped
	// no longer shows there as current.
	let medsChanged = $state(0);
	function changed() {
		medsChanged++;
		load();
	}
	function saved() {
		adding = false;
		correcting = null;
		stopping = null;
		changed();
	}

	// Medicines first, then supplements, each by name.
	const current = $derived(
		(meds.data ?? [])
			.filter((r) => medicationState(r, today) === 'active')
			.sort((a, b) => Number(a.detail.kind === 'supplement') - Number(b.detail.kind === 'supplement') || a.title.localeCompare(b.title))
	);
	const groups = $derived(historyGroups(meds.data ?? [], today));
	const s = (r: RecordOut, k: string) => (typeof r.detail[k] === 'string' && (r.detail[k] as string).trim() ? (r.detail[k] as string) : null);
	// the structured days and times (a medicine's schedule) read beside the free-text schedule
	const sched = (r: RecordOut) => scheduleLine(r.detail.schedule, t);
	// Both drugs of a record whose saved code and words differ, for the texts that name them.
	const conflictDrugs = (c: NonNullable<ReturnType<typeof conflictOf>>) => ({ code_drug: cap(c.code_drug), text_drug: cap(c.text_drug) });

	// One drug check per current medicine, for its PGx badges. A drug the check does not know is kept
	// apart from a check that failed, so its row can say "not assessed" instead of showing nothing;
	// supplements are not in CPIC, so they are not asked about. Answers carry the profile they were asked
	// for, so another profile's answers never show here.
	$effect(() => {
		const slug = prof?.slug;
		const lang = i18n.lang;
		const names = [...new Set(current.filter((r) => s(r, 'kind') !== 'supplement').map(drugOf))].sort();
		if (!slug || !names.length) return;
		pgx.run(async () => {
			const missing: string[] = [];
			let cpic: string | null = null;
			const answers = await Promise.all(
				names.map((n) =>
					getDrugCheckView(slug, n, lang).then(
						(v) => ((cpic ??= v.db_versions?.cpic ?? null), v),
						(e) => {
							if (e instanceof ApiError && e.code === 'drug_unknown') {
								missing.push(n);
								const d = e.detail?.db_versions as Record<string, unknown> | undefined;
								if (typeof d?.cpic === 'string') cpic ??= d.cpic;
							}
							return null;
						}
					)
				)
			);
			return { slug, views: Object.fromEntries(names.map((n, i) => [n, answers[i]])), missing, cpic };
		}, `${slug}/${lang}/${names.join('|')}`);
	});
	const view = (r: RecordOut) => pgxFor(pgx.data, prof?.slug, drugOf(r), r.detail.kind);
	const badges = (r: RecordOut) => view(r)?.pgx ?? [];
	// The gene check's state for a row that shows no badge: never a blank row (see geneCheck). "No gene
	// guidance" only when CPIC names no gene for the drug; no call in the genome, or a genome withheld from
	// this reader, says not assessed.
	const checkNote = (r: RecordOut): string | null => {
		const state = geneCheck(pgx.data, prof?.slug, drugOf(r), r.detail.kind);
		if (state === 'checked') return badges(r).length ? null : t('med_gc_none');
		return state === 'pending' ? null : t('med_gc_' + state);
	};
	const cpicDate = $derived(pgx.data?.slug === prof?.slug ? (pgx.data?.cpic ?? null) : null);
	const guided = (r: RecordOut, gene: string) => (view(r)?.guidance ?? []).some((g) => g.source !== 'DPWG' && appliesToGene(g.applies_to, gene));
	// Why a version was replaced, in the reader's language when an agent proposal replaced it.
	const replaced = (r: RecordOut) => {
		if (r.status_reason === DECISION_RECORDED) return t('med_sup_corr_reason');
		const { action, text } = replacedReason(r.status_reason);
		return [action ? t('med_by_agent_' + action) : null, text].filter(Boolean).join(': ') || null;
	};
</script>

<div class="ph">
	<div>
		<h1>{t('med_nav')}</h1>
		<div class="sub">{prof?.display_name ?? ''} · {t('med_sub')}</div>
	</div>
</div>

<div class="drug" style="margin-bottom:14px">
	<section class="card" aria-labelledby="med-current">
		<h3 id="med-current">
			{t('med_current')}
			{#if canWrite}<span class="r"><button class="btn sm" onclick={() => ((adding = !adding), (correcting = null), (stopping = null))} aria-expanded={adding}>{t('me_add')}</button></span>{/if}
		</h3>
		{#if adding && prof}
			<!-- `more`: a name typed while the save was on its way stays in the open form -->
			{#key prof.slug}<ManualEntry profile={prof.slug} kinds={['medication']} onsaved={(_k, _id, more) => (more ? changed() : saved())} oncancel={() => (adding = false)} />{/key}
		{/if}
		{#if current.length}
			<div class="dim" style="font-size:11.5px;margin:-4px 0 6px">{cpicDate ? tf('med_gc_scope', { date: cpicDate }) : t('med_gc_scope_nodate')}</div>
		{/if}
		{#if meds.error}
			<NotReady error={meds.error} onretry={load} />
		{:else if meds.loading && !meds.data}
			<div class="dim">{t('loading')}</div>
		{:else}
			{#each current as r (r.id)}
				{@const chips = codeChips(r.detail)}
				{@const conflict = conflictOf(r)}
				{@const coded = onlyByCode(r)}
				<div class="medrow">
					<div class="p2row" style="align-items:flex-start;flex-wrap:nowrap">
						<div style="flex:1;min-width:0">
							<div>
								<b>{s(r, 'name') ?? r.title}</b>{#if s(r, 'strength')}{' '}<span class="str">{s(r, 'strength')}</span>{/if}
								{#if s(r, 'kind') === 'supplement'}<span class="chip" style="margin-left:4px">{t('med_supplement')}</span>{/if}
							</div>
							<div class="muted line">
								{#each [s(r, 'dose_text'), s(r, 'schedule_text'), sched(r)].filter(Boolean) as x, i (i)}{i ? ' · ' : ''}{x}{/each}
								{s(r, 'dose_text') || s(r, 'schedule_text') || sched(r) ? ' · ' : ''}{#if s(r, 'started')}<span style="white-space:nowrap">{t('med_since')} <span class="num">{s(r, 'started')}</span></span>{:else}<span style="white-space:nowrap">{t('med_start_unknown')}</span>{/if}
								{#if !badges(r).length && !chips.length}<SourceChip label="" name={r.title} src={r.src} onopen={openSource} />{/if}
							</div>
							{#if conflict}
								<div class="line"><span class="pill p-watch"><i aria-hidden="true"></i>{t('med_id_conflict')}</span> <span class="muted">{tf('med_id_conflict_d', conflictDrugs(conflict))}</span></div>
							{:else if coded}
								<div class="muted line">{tf('med_checked_as', { drug: cap(coded) })}</div>
							{/if}
							{#if s(r, 'reason_text') || s(r, 'prescriber')}
								<div class="dim line">
									{#if s(r, 'reason_text')}{t('med_reason')}: {s(r, 'reason_text')}{/if}
									{#if s(r, 'prescriber')}{s(r, 'reason_text') ? ' · ' : ''}{t('med_prescriber')}: {s(r, 'prescriber')}{/if}
								</div>
							{/if}
							{#if badges(r).length || chips.length}<div class="chips">
								{#each badges(r) as x, i (`${x.gene}:${i}`)}
									{@const na = x.evidence == null && x.diplotype == null}
									<a
										class="pill {na ? 'p-stale' : guided(r, x.gene) && isActionable(x.phenotype) ? 'p-watch' : 'p-info'}"
										href="#check"
										onclick={(e) => {
											e.preventDefault();
											goto('/drug-check#check', { state: { drug: drugOf(r) } });
										}}
										title={t('med_pgx_open')}
										><i aria-hidden="true"></i>{na ? tf('med_pgx_na', { gene: x.gene }) : `${x.gene} · ${phenotypeText(x.phenotype, t) ?? x.diplotype}`}</a
									>
								{/each}
								{#each uncalledGenes(view(r)) as gene (gene)}<span class="pill p-stale"><i aria-hidden="true"></i>{tf('med_pgx_na', { gene })}</span>{/each}
								{#each chips as c (c.key)}<span class="chip mono" title={[t('med_codes'), c.display, c.system].filter(Boolean).join(' · ')}>{c.label} {c.code}</span>{/each}
								<SourceChip label="" name={r.title} src={r.src} onopen={openSource} />
							</div>{/if}
							{#if checkNote(r)}
								<div class="chips"><span class="pill {geneCheck(pgx.data, prof?.slug, drugOf(r), r.detail.kind) === 'checked' ? 'p-info' : 'p-stale'}"><i aria-hidden="true"></i>{checkNote(r)}</span></div>
							{/if}
						</div>
						{#if canWrite}<div class="acts">
							<button class="btn sm" onclick={() => ((stopping = stopping === r.id ? null : r.id), (correcting = null), (adding = false))} aria-expanded={stopping === r.id}>{t('me_no_longer')}</button>
							<button class="btn sm" onclick={() => ((correcting = correcting === r.id ? null : r.id), (stopping = null), (adding = false))} aria-expanded={correcting === r.id}>{t('me_correct')}</button>
						</div>{/if}
					</div>
					{#if correcting === r.id && prof}
						{#key prof.slug}<ManualEntry profile={prof.slug} correcting={r} onsaved={saved} oncancel={() => (correcting = null)} />{/key}
					{:else if stopping === r.id && prof}
						{#key prof.slug}<ManualEntry profile={prof.slug} correcting={r} stopping onsaved={saved} oncancel={() => (stopping = null)} />{/key}
					{/if}
				</div>
			{:else}
				<div class="muted">{t('med_none')}</div>
			{/each}
		{/if}
	</section>

	<section class="card" aria-labelledby="med-history">
		<h3 id="med-history">{t('med_history')}</h3>
		<div class="dim" style="font-size:11.5px;margin:-4px 0 6px">{t('med_history_d')}</div>
		{#if meds.error}
			<NotReady error={meds.error} onretry={load} />
		{:else if meds.loading && !meds.data}
			<div class="dim">{t('loading')}</div>
		{:else}
			{#each groups as g (g.key)}
				<div class="medrow">
					<div><b>{g.title}</b>{#if g.state}<span class="pill p-stale" style="margin-left:6px"><i aria-hidden="true"></i>{t('med_st_' + g.state)}</span>{/if}</div>
					<ol class="hist">
						{#each g.entries as e (e.id)}
							{@const c = courseDates(e)}
							{@const state = medicationState(e, today)}
							{@const other = otherName(e, g.title)}
							{@const conflict = conflictOf(e)}
							<li class:old={e.status !== 'current'}>
								<!-- a replaced version's end is the version that replaced it, so it shows only its start -->
								<span class="num" style="white-space:nowrap">{c.start ?? t('med_start_unknown')}{#if c.end}{' '}→ {c.end === 'ongoing' ? t('med_ongoing') : c.end === 'unknown' ? t('med_end_unknown') : c.end}{/if}</span>
								<!-- one drug can stand under several names: a version keeps its own when it is not the title -->
								{#if other}<span>· {other}</span>{/if}
								{#if state !== 'active'}<span class="muted">· {t('med_st_' + state)}</span>{/if}
								{#if conflict}<span class="muted">· {t('med_id_conflict')}: {tf('med_id_conflict_h', conflictDrugs(conflict))}</span>{/if}
								{#if s(e, 'strength') || s(e, 'dose_text') || s(e, 'schedule_text') || sched(e)}<span class="muted">· {[s(e, 'strength'), s(e, 'dose_text'), s(e, 'schedule_text'), sched(e)].filter(Boolean).join(' · ')}</span>{/if}
								{#if s(e, 'reason_text')}<span class="muted">· {t('med_reason')}: {s(e, 'reason_text')}</span>{/if}
								{#if decisionOf(e.detail)}<span class="muted"
										>· {t('med_sup_decision')}: {t('med_sup_dec_' + decisionOf(e.detail))}{#if s(e, 'decision_on')}{' '}{tf('med_sup_on', { date: s(e, 'decision_on') ?? '' })}{/if}{#if decisionReasonOf(e.detail)}{' '}· {t('med_reason')}: {decisionReasonOf(e.detail)}{/if}</span
									>{/if}
								{#if replaced(e)}<span class="dim">· {replaced(e)}</span>{/if}
								<SourceChip label="" name={e.title} src={e.src} onopen={openSource} />
							</li>
						{/each}
					</ol>
				</div>
			{:else}
				<div class="muted">{t('med_none_hist')}</div>
			{/each}
		{/if}
	</section>
</div>

{#if prof && meds.data}<SupplementsCard profile={prof.slug} records={meds.data} {canWrite} {today} onsaved={changed} />{/if}

<DrugCheckCard refresh={medsChanged} />

<SourcePanel />

<style>
	.medrow {
		padding: 7px 0;
		border-top: 1px solid #1c2632;
	}
	.medrow:first-of-type {
		border-top: 0;
	}
	.line {
		font-size: 12px;
		margin-top: 2px;
	}
	.chips {
		display: flex;
		flex-wrap: wrap;
		gap: 5px;
		align-items: center;
		margin-top: 5px;
	}
	/* the strength moves to the next line as one piece ("400 mg"), and wraps only when longer than the column */
	.str {
		display: inline-block;
		max-width: 100%;
		overflow-wrap: anywhere;
	}
	.acts {
		display: flex;
		flex-wrap: wrap;
		justify-content: flex-end;
		gap: 4px;
	}
	.chips a.pill {
		text-decoration: none;
	}
	.hist {
		list-style: none;
		margin: 4px 0 0;
		padding: 0 0 0 10px;
		overflow-wrap: anywhere;
		border-left: 2px solid var(--line2);
		font-size: 12px;
		display: grid;
		gap: 3px;
	}
	.hist .old {
		opacity: 0.7;
	}
</style>
