<script lang="ts">
	// One answer of an agent beside what is printed on file for the source it cites. The comparison
	// runs here (#lib/logic/cited): the source id is the only thing the server gets. The inputs carry no
	// name, so no form submission can put them in an address, and autocomplete and spelling help are off,
	// because a browser can save the first and send the second to its maker.
	import { appForm } from '#lib/actions/appForm';
	import { ApiError, getSourcePrinted } from '#lib/api';
	import type { SourcePrinted } from '#lib/api/types';
	import SourceChip from '#lib/components/SourceChip.svelte';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import SourcePanel from '#lib/components/pages1/SourcePanel.svelte';
	import { openSource } from '#lib/components/pages1/source.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import { compareAll, isSourceId, readDate, type Answer, type Comparison, type FieldResult, type PrintedValue, type Verdict } from '#lib/logic/cited';

	type Shown =
		| { kind: 'unavailable' }
		| { kind: 'error'; error: unknown }
		| { kind: 'found'; src: string; rows: { file: SourcePrinted['printed'][number]; result: Comparison; inUse: SourcePrinted['in_use'] }[] };

	let src = $state('');
	let value = $state('');
	let unit = $state('');
	let date = $state('');
	let problem = $state<{ field: 'src' | 'value' | 'date'; key: string } | null>(null);
	let busy = $state(false);
	let shown = $state.raw<Shown | null>(null);
	let srcEl: HTMLInputElement | undefined = $state();
	let valueEl: HTMLInputElement | undefined = $state();
	let dateEl: HTMLInputElement | undefined = $state();
	let turn = 0;

	const PILL: Record<Verdict, string> = { same: 'p-ok', differs: 'p-out', unsure: 'p-watch' };

	// A result belongs to what was typed when it was asked for: any edit takes it off the screen.
	function reset() {
		turn += 1;
		busy = false;
		shown = null;
		problem = null;
	}

	function clear() {
		src = value = unit = date = '';
		reset();
		srcEl?.focus();
	}

	function refuse(field: 'src' | 'value' | 'date', key: string, el: HTMLInputElement | undefined) {
		problem = { field, key };
		el?.focus();
	}

	async function compare(event: SubmitEvent) {
		event.preventDefault();
		reset();
		const id = src.trim();
		if (!id) return refuse('src', 'cc_need_src', srcEl);
		if (!value.trim()) return refuse('value', 'cc_need_value', valueEl);
		const given = date.trim() ? readDate(date) : null;
		if (date.trim() && !given) return refuse('date', 'cc_bad_date', dateEl);
		// text that is no source id can be a value pasted in the wrong box: it is not sent
		if (!isSourceId(id)) {
			shown = { kind: 'unavailable' };
			return;
		}
		const answer: Answer = { value, unit, date: given };
		const mine = turn;
		busy = true;
		try {
			const found = await getSourcePrinted(id);
			if (mine !== turn) return;
			// each result with the version in use of that very result: the source can stand behind others
			const rows = compareAll(answer, found.printed).map((row) => ({ ...row, inUse: found.in_use.filter((now) => found.printed[now.replaces] === row.file) }));
			shown = { kind: 'found', src: id, rows };
		} catch (error) {
			if (mine !== turn) return;
			shown = error instanceof ApiError && error.status === 404 ? { kind: 'unavailable' } : { kind: 'error', error };
		} finally {
			if (mine === turn) busy = false;
		}
	}

	const when = (f: PrintedValue) => f.at?.replace('T', ' ') ?? f.date;
	const fields = (f: PrintedValue, r: { value: FieldResult; unit: FieldResult; date: FieldResult }) => [
		{ label: 'cc_value', given: value, file: f.value, result: r.value },
		{ label: 'cc_unit', given: unit, file: f.unit ?? '', result: r.unit },
		{ label: 'cc_date', given: date, file: when(f), result: r.date }
	];
</script>

<section class="card" aria-labelledby="cc-h">
	<h3 id="cc-h">{t('cc_t')}</h3>
	<p class="note">{t('cc_d')}</p>
	<form use:appForm class="p2form" autocomplete="off" novalidate onsubmit={compare} oninput={reset}>
		<label>
			{t('cc_src')}
			<input class="p2in mono" bind:this={srcEl} bind:value={src} placeholder="src_…" autocomplete="off" autocapitalize="off" spellcheck="false" aria-required="true" aria-invalid={problem?.field === 'src'} aria-describedby={problem?.field === 'src' ? 'cc-problem' : undefined} />
		</label>
		<div class="three">
			<label>
				{t('cc_value')}
				<input class="p2in" bind:this={valueEl} bind:value autocomplete="off" autocapitalize="off" spellcheck="false" aria-required="true" aria-invalid={problem?.field === 'value'} aria-describedby={problem?.field === 'value' ? 'cc-problem' : undefined} />
			</label>
			<label>
				{t('cc_unit')}
				<input class="p2in" bind:value={unit} autocomplete="off" autocapitalize="off" spellcheck="false" />
			</label>
			<label>
				{t('cc_date')}
				<input class="p2in" bind:this={dateEl} bind:value={date} autocomplete="off" autocapitalize="off" spellcheck="false" aria-invalid={problem?.field === 'date'} aria-describedby={problem?.field === 'date' ? 'cc-date-d cc-problem' : 'cc-date-d'} />
			</label>
		</div>
		<div class="note" id="cc-date-d">{t('cc_date_d')}</div>
		{#if problem}<div class="p2err" id="cc-problem" role="alert">{t(problem.key)}</div>{/if}
		<div class="note" id="cc-private">{t('cc_private')}</div>
		<div class="p2row">
			<button class="btn pri" type="submit" disabled={busy} aria-describedby="cc-private">{t('cc_go')}</button>
			<button class="btn" type="button" onclick={clear}>{t('cc_clear')}</button>
		</div>
	</form>
	<div class="out" role="status">
		{#if busy}
			<div class="empty">{t('loading')}</div>
		{:else if shown?.kind === 'unavailable'}
			<b>{t('cc_unavailable')}</b>
			<p class="note">{t('cc_unavailable_d')}</p>
		{:else if shown?.kind === 'error'}
			<NotReady error={shown.error} />
		{:else if shown?.kind === 'found'}
			{#if !shown.rows.length}
				<b>{t('cc_none')}</b>
				<p class="note">{t('cc_none_d')}</p>
			{:else}
				<p class="head"><span class="pill {PILL[shown.rows[0].result.verdict]}"><i aria-hidden="true"></i>{t('cc_v_' + shown.rows[0].result.verdict)}</span></p>
				{#each shown.rows as row, i (i)}
					<div class="tscroll">
						<table class="t stack">
							<caption>{row.file.name}</caption>
							<thead><tr><th scope="col">{t('cc_c_field')}</th><th scope="col">{t('cc_c_given')}</th><th scope="col">{t('cc_c_file')}</th><th scope="col">{t('cc_c_result')}</th></tr></thead>
							<tbody>
								{#each fields(row.file, row.result) as f (f.label)}
									<tr>
										<th scope="row">{t(f.label)}</th>
										<td data-label={t('cc_c_given')}>{f.given.trim() || '—'}</td>
										<td data-label={t('cc_c_file')}>{f.file || '—'}</td>
										<td data-label={t('cc_c_result')}><b>{t('cc_r_' + f.result.verdict)}</b>{#if f.result.why}<span class="why">{t('cc_w_' + f.result.why)}</span>{/if}</td>
									</tr>
								{/each}
							</tbody>
						</table>
					</div>
					<p class="state">{t('cc_s_' + row.file.state)}</p>
					{#if row.file.state === 'corrected'}
						{#if row.inUse.length}
							<h4>{t('cc_now')}</h4>
							<ul>
								{#each row.inUse as now, i (i)}
									<li>{now.name}: <b>{now.value}{now.unit ? ' ' + now.unit : ''}</b> · {when(now)} · <SourceChip label={now.src_id} src={now.src_id} onopen={openSource} /></li>
								{/each}
							</ul>
						{:else}
							<p class="note">{t('cc_now_none')}</p>
						{/if}
					{/if}
				{/each}
				<p class="note">{t('cc_scope')}</p>
			{/if}
			<SourceChip label={shown.src} src={shown.src} onopen={openSource} />
		{/if}
	</div>
</section>
<SourcePanel />

<style>
	.three {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(140px, 1fr));
		gap: 8px;
	}
	.out:not(:empty) {
		margin-top: 10px;
	}
	p {
		margin: 6px 0;
	}
	.pill {
		white-space: normal;
	}
	caption {
		text-align: left;
		font-weight: 620;
		padding: 4px 8px;
	}
	td {
		overflow-wrap: anywhere;
	}
	.why {
		display: block;
		color: var(--muted);
		font-size: 11.5px;
	}
	h4 {
		margin: 8px 0 4px;
		font-size: 12.5px;
	}
	ul {
		margin: 0;
		padding-left: 18px;
	}
</style>
