<script lang="ts">
	// The top-bar search. While the person types it suggests the views, biomarkers, medicines and
	// documents that match (an ARIA combobox: arrows move, Enter opens, Escape closes). Enter with no row
	// chosen runs the search as before (searchTarget). The server is asked after a short pause.
	// Answers are bound to the profile and term they were asked for (suggestKey): a switch of profile or
	// a new term hides the old rows at once, and a late answer never shows under another profile.
	import { untrack } from 'svelte';
	import { goto } from '$app/navigation';
	import { listDocuments, listRecords, searchObservations } from '#lib/api';
	import type { RecordOut } from '#lib/api/types';
	import { day, plain } from '#lib/components/pages2/fmt';
	import { tf } from '#lib/components/pages1/util.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { searchNav, searchTarget } from '#lib/logic/search';
	import { SUGGEST_MIN, boundRows, docSuggestions, keptWhileAsking, markerSuggestions, medSuggestions, moveActive, suggestKey, viewSuggestions, type Suggestion, type SuggestKind } from '#lib/logic/suggest';
	import { currentProfile } from '#lib/state/app.svelte';

	let { el = $bindable(), views }: { el?: HTMLInputElement; views: { path: string; label: string }[] } = $props();
	const uid = $props.id();
	const KIND: Record<SuggestKind, string> = { view: 'views', marker: 'nav_bio', med: 'med_nav', doc: 'i2_docs', all: '' };

	let term = $state('');
	let open = $state(false);
	// the chosen row by its id, so it stays chosen when answers arrive and the rows move
	let activeId = $state<string | null>(null);
	let found = $state<{ key: string; rows: Suggestion[] } | null>(null);
	let busy = $state(false);
	const slug = $derived(currentProfile()?.slug ?? null);
	const key = $derived(slug ? suggestKey(slug, term) : '');
	let seq = 0;
	let timer: ReturnType<typeof setTimeout> | undefined;
	// The medicines on record, read once per search session (from focus to blur) and per profile, so a
	// medicine saved since the last search is found.
	let meds: { slug: string; items: RecordOut[] } | null = null;

	const rows = $derived.by((): Suggestion[] => {
		const v = term.trim();
		const to = searchTarget(v);
		return to ? [...viewSuggestions(views, v), ...boundRows(found, key), { id: 'all', kind: 'all', label: tf('sg_all', { q: v }), href: to }] : [];
	});
	const active = $derived(activeId === null ? -1 : rows.findIndex((r) => r.id === activeId));
	const shown = $derived(open && rows.length > 0);

	// When the box leaves the page, the pending pause is cancelled and an answer still on its way is
	// dropped, so nothing is asked or written after it is gone.
	$effect(() => () => {
		clearTimeout(timer);
		seq++;
	});

	// Ask for the current profile and term; an older request still on its way is dropped.
	function fetchRows() {
		clearTimeout(timer);
		const mine = ++seq;
		const v = term.trim();
		const s = slug;
		found = keptWhileAsking(found, s ? suggestKey(s, v) : null);
		if (v.length < SUGGEST_MIN || !s) {
			busy = false;
			return;
		}
		busy = true;
		timer = setTimeout(async () => {
			const [obs, docs, recs] = await Promise.all([
				searchObservations(s, { q: v, category: 'laboratory', lang: i18n.lang }).then((r) => r.items, () => []),
				listDocuments(s, { q: v, limit: 3 }).then((r) => r.items, () => []),
				meds?.slug === s ? meds.items : listRecords(s, 'medication').then((r) => (meds = { slug: s, items: r.items }).items, () => [])
			]);
			if (mine !== seq) return;
			found = {
				key: suggestKey(s, v),
				rows: [
					...markerSuggestions(obs),
					...medSuggestions(recs, v),
					...docSuggestions(docs.map((d) => ({ id: d.id, name: plain(d.filename), day: d.evidence_day ?? (d.collected_at ? day(d.collected_at) : null) })), v)
				]
			};
			busy = false;
		}, 200);
	}

	// Another profile: drop what was found and the medicines read for the last one, and ask again
	// while the list is open.
	$effect(() => {
		void slug;
		untrack(() => {
			meds = null;
			activeId = null;
			if (open) fetchRows();
			else {
				clearTimeout(timer);
				seq++;
				found = null;
				busy = false;
			}
		});
	});

	// The chosen row stays in sight when the list scrolls; focus stays in the box.
	$effect(() => {
		if (shown && active >= 0) document.getElementById(`${uid}-o${active}`)?.scrollIntoView({ block: 'nearest' });
	});

	function oninput() {
		open = true;
		activeId = null;
		fetchRows();
	}

	function onfocus() {
		// a new search session asks again, also for the same term: a medicine, result or document saved
		// since the last answer shows (the last rows stay until the new answer replaces them)
		meds = null;
		open = term.trim().length > 0;
		if (open) fetchRows();
	}

	function pick(s: Suggestion) {
		open = false;
		activeId = null;
		// a Documents or Genome term travels in page state, not in the address (searchNav)
		const to = searchNav(s.href);
		goto(to.url, { state: to.state });
	}

	function onkeydown(e: KeyboardEvent) {
		if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
			if (!rows.length) return;
			e.preventDefault();
			open = true;
			activeId = rows[moveActive(active, rows.length, e.key === 'ArrowDown')]?.id ?? null;
		} else if (e.key === 'Escape') {
			if (!shown) return;
			e.preventDefault();
			open = false;
			activeId = null;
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
		{onfocus}
		onblur={() => ((open = false), (activeId = null))}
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
			{#each rows as s, i (s.id)}
				<!-- The keyboard reaches each row through the combobox input (aria-activedescendant); a click is the pointer's way. -->
				<!-- svelte-ignore a11y_click_events_have_key_events -->
				<li id="{uid}-o{i}" role="option" aria-selected={i === active} class:on={i === active} class:all={s.kind === 'all'} onmousedown={(e) => e.preventDefault()} onclick={() => pick(s)}>
					{#if KIND[s.kind]}<span class="k">{t(KIND[s.kind])}</span>{/if}<span class="l">{s.label}</span>{#if s.hint}<span class="h num">{s.hint}</span>{/if}
				</li>
			{/each}
		{/if}
	</ul>
</div>
