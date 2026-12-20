<script lang="ts">
	// The top-bar search. While the person types it suggests the views, biomarkers, medicines and
	// documents that match (an ARIA combobox: arrows move, Enter opens, Escape closes). Enter with no row
	// chosen runs the search as before (searchTarget). The server is asked after a short pause, and an
	// answer that arrives after a newer keystroke is dropped.
	import { goto } from '$app/navigation';
	import { listDocuments, listRecords, searchObservations } from '#lib/api';
	import type { RecordOut } from '#lib/api/types';
	import { day, plain } from '#lib/components/pages2/fmt';
	import { tf } from '#lib/components/pages1/util.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { searchTarget } from '#lib/logic/search';
	import { SUGGEST_MIN, docSuggestions, markerSuggestions, medSuggestions, moveActive, viewSuggestions, type Suggestion, type SuggestKind } from '#lib/logic/suggest';
	import { currentProfile } from '#lib/state/app.svelte';

	let { el = $bindable(), views }: { el?: HTMLInputElement; views: { path: string; label: string }[] } = $props();
	const uid = $props.id();
	const KIND: Record<SuggestKind, string> = { view: 'views', marker: 'nav_bio', med: 'med_nav', doc: 'i2_docs', all: '' };

	let term = $state('');
	let open = $state(false);
	let active = $state(-1);
	let found = $state<Suggestion[]>([]);
	let busy = $state(false);
	const prof = $derived(currentProfile());
	let seq = 0;
	let timer: ReturnType<typeof setTimeout> | undefined;
	// The medicines on record, read once per profile while the box is in use.
	let meds: { slug: string; items: RecordOut[] } | null = null;

	const rows = $derived.by((): Suggestion[] => {
		const v = term.trim();
		const to = searchTarget(v);
		return to ? [...viewSuggestions(views, v), ...found, { kind: 'all', label: tf('sg_all', { q: v }), href: to }] : [];
	});
	const shown = $derived(open && rows.length > 0);

	function oninput() {
		open = true;
		active = -1;
		clearTimeout(timer);
		const v = term.trim();
		const slug = prof?.slug;
		const mine = ++seq;
		if (v.length < SUGGEST_MIN || !slug) {
			found = [];
			busy = false;
			return;
		}
		busy = true;
		timer = setTimeout(async () => {
			const [obs, docs, recs] = await Promise.all([
				searchObservations(slug, { q: v, category: 'laboratory', lang: i18n.lang }).then((r) => r.items, () => []),
				listDocuments(slug, { q: v, limit: 3 }).then((r) => r.items, () => []),
				meds?.slug === slug
					? meds.items
					: listRecords(slug, 'medication').then((r) => (meds = { slug, items: r.items }).items, () => [])
			]);
			if (mine !== seq) return;
			found = [
				...markerSuggestions(obs),
				...medSuggestions(recs, v),
				...docSuggestions(docs.map((d) => ({ id: d.id, name: plain(d.filename), day: d.evidence_day ?? (d.collected_at ? day(d.collected_at) : null) })), v)
			];
			busy = false;
		}, 200);
	}

	function pick(s: Suggestion) {
		open = false;
		active = -1;
		goto(s.href);
	}

	function onkeydown(e: KeyboardEvent) {
		if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
			if (!rows.length) return;
			e.preventDefault();
			open = true;
			active = moveActive(active, rows.length, e.key === 'ArrowDown');
		} else if (e.key === 'Escape') {
			if (!shown) return;
			e.preventDefault();
			open = false;
			active = -1;
		} else if (e.key === 'Enter') {
			// no row chosen: the last row, the search Enter always ran
			const s = rows[active] ?? rows.at(-1);
			if (s) pick(s);
		}
	}
</script>

<div class="search">
	<svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="#8a93a4" stroke-width="2" aria-hidden="true"><circle cx="11" cy="11" r="7" /><path d="m20 20-3.5-3.5" /></svg>
	<input
		autocomplete="off"
		bind:this={el}
		bind:value={term}
		{oninput}
		{onkeydown}
		onfocus={() => (open = term.trim().length > 0)}
		onblur={() => ((open = false), (active = -1))}
		role="combobox"
		aria-autocomplete="list"
		aria-expanded={shown}
		aria-controls="{uid}-list"
		aria-activedescendant={shown && active >= 0 ? `${uid}-o${active}` : undefined}
		placeholder={t('search')}
		aria-label={t('search')}
	/>
	<span class="kbd">/</span>
	<ul class="suggest" id="{uid}-list" role="listbox" aria-label={t('search')} hidden={!shown} aria-busy={busy}>
		{#if shown}
			{#each rows as s, i (i)}
				<!-- The keyboard reaches each row through the combobox input (aria-activedescendant); a click is the pointer's way. -->
				<!-- svelte-ignore a11y_click_events_have_key_events -->
				<li id="{uid}-o{i}" role="option" aria-selected={i === active} class:on={i === active} class:all={s.kind === 'all'} onmousedown={(e) => e.preventDefault()} onclick={() => pick(s)}>
					{#if KIND[s.kind]}<span class="k">{t(KIND[s.kind])}</span>{/if}<span class="l">{s.label}</span>{#if s.hint}<span class="h num">{s.hint}</span>{/if}
				</li>
			{/each}
		{/if}
	</ul>
</div>
