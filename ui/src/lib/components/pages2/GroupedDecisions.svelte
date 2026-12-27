<script lang="ts">
	// Import & review: rows of one report that wait for the same printed unit are decided together
	// (logic/decision_groups.ts). Confirming the unit stores nothing. Accepting the values is a second click, and the
	// page runs it and keeps its result.
	import { appForm } from '#lib/actions/appForm';
	import type { ReviewItem } from '#lib/api/types';
	import { tf, tp } from '#lib/components/pages1/util.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import { shownDay } from '#lib/logic/date_order';
	import { becomes, confirmUnit, decisionGroups, heldForUnit, printedRow, rowLabel, rowsOnHold, stillConfirmed, type ConfirmedUnit, type DecisionGroup } from '#lib/logic/decision_groups';
	import { tick } from 'svelte';

	let { rows, threshold, dateWaits, ready, busy, notLoaded, onhold, onaccept }: {
		/** Every loaded open item of the open document. */
		rows: ReviewItem[];
		threshold: number;
		dateWaits: (id: string) => boolean;
		/** Whether the page knows which dates wait, and has no more items of the document than its newest count says. No
		 *  group is offered otherwise. */
		ready: boolean;
		busy: boolean;
		/** Open items of the document that the page did not load. No group is offered then. */
		notLoaded: number;
		/** The rows that the other accepts of the page leave alone while a unit is confirmed, by id. */
		onhold: (ids: string[]) => void;
		/** Accepts the rows with the confirmed unit. The page is `busy` as soon as this returns. The run is over for good
		 *  once `live` says no: this component belongs to one reader, profile and document. */
		onaccept: (rows: ReviewItem[], reading: ConfirmedUnit, live: () => boolean) => unknown;
	} = $props();

	const uid = $props.id();
	// a row that is not loaded can be for the same test and time as one of these, with another value
	const groups = $derived(!ready || notLoaded ? [] : decisionGroups(rows, threshold, dateWaits));
	let open = $state<Record<string, boolean>>({});
	let units = $state<Record<string, string>>({});
	/** The rows a person took out, by item id. */
	let out = $state<Record<string, boolean>>({});
	let confirmed = $state<Record<string, ConfirmedUnit | undefined>>({});

	type Group = DecisionGroup<ReviewItem>;
	const unitOf = (g: Group) => (units[g.key] ?? '').trim();
	const kept = (g: Group) => g.rows.filter((r) => !out[r.id]);
	const isConfirmed = (g: Group) => stillConfirmed(confirmed[g.key], unitOf(g), kept(g));
	const known = (key: string) => (t(key) === key ? t('i2_reason_other') : t(key));
	const nameOf = (r: ReviewItem) => (r.reasons.includes('possible_injection') ? t('i2_free_text') : rowLabel(r));

	$effect(() => {
		onhold(rowsOnHold(groups, isConfirmed));
	});
	let live = true;
	$effect(() => () => {
		live = false;
		onhold([]);
	});

	// The pressed button goes away in both steps, so the focus moves on. After the confirmation it goes to the line that
	// says what was confirmed, and not to the accept button after it: a held Enter key would press that one.
	async function confirm(g: Group, id: string) {
		if (busy || !unitOf(g) || !kept(g).length) return;
		const typing = document.activeElement?.id === `${id}-u`;
		confirmed[g.key] = confirmUnit(unitOf(g), kept(g));
		await tick();
		if (!typing) document.getElementById(`${id}-s`)?.focus();
	}
	async function takeBack(g: Group, id: string) {
		confirmed[g.key] = undefined;
		await tick();
		document.getElementById(`${id}-u`)?.focus();
	}
	/** A held Enter key that took the confirmation back does not give it again from the unit field. */
	const oncePerPress = (e: KeyboardEvent) => {
		if (e.key === 'Enter' && e.repeat) e.preventDefault();
	};

	function accept(g: Group) {
		const reading = $state.snapshot(confirmed[g.key]);
		if (busy || !reading || !isConfirmed(g)) return;
		onaccept(kept(g), reading, () => live);
		// one confirmation is good for one accept: a second click finds no button, and what stays is confirmed again
		confirmed[g.key] = undefined;
	}
</script>

{#if ready && notLoaded && heldForUnit(rows)}
	<div class="note" role="note" style="margin:6px 12px" data-testid="unit-group-more">{tp('gd_grp_more', notLoaded)}</div>
{/if}
{#each groups as g, i (g.key)}
	{@const id = `${uid}-${i}`}
	{@const unit = unitOf(g)}
	{@const sure = isConfirmed(g)}
	<section class="banner grp" aria-labelledby="{id}-t" data-testid="unit-group">
		<div class="p2row">
			<b id="{id}-t" style="color:var(--watch)">{tf('gd_grp_title', { n: g.rows.length, u: g.printed })}</b>
			<button class="btn sm" style="margin-left:auto" onclick={() => (open[g.key] = !open[g.key])} aria-expanded={!!open[g.key]}>{t(open[g.key] ? 'h1_close' : 'gd_grp_open')}</button>
		</div>
		{#if open[g.key]}
			<form use:appForm class="p2row" onsubmit={(e) => { e.preventDefault(); void confirm(g, id); }}>
				<label class="muted" for="{id}-u">{tf('gd_grp_unit', { u: g.printed })}</label>
				<input id="{id}-u" class="p2in" style="width:110px" autocomplete="off" required disabled={busy} aria-describedby="{id}-h" onkeydown={oncePerPress} bind:value={() => units[g.key] ?? '', (v) => (units[g.key] = v)} />
				{#if !sure}<button class="btn sm" type="submit" disabled={busy || !kept(g).length}>{t('gd_grp_confirm')}</button>{/if}
				<span class="dim" id="{id}-h">{t('gd_grp_ucum')}</span>
			</form>
			<div class="scroll">
				<table>
					<thead>
						<tr><td></td><th scope="col">{t('i2_h_name')}</th><th scope="col">{t('i2_date')}</th><th scope="col">{t('i2_date_order_printed')}</th><th scope="col">{t('i2_range')}</th><th scope="col">{t('gd_grp_becomes')}</th></tr>
					</thead>
					<tbody>
						{#each g.rows as r (r.id)}
							{@const p = printedRow(r)}
							<tr class:off={out[r.id]}>
								<td><input type="checkbox" checked={!out[r.id]} onchange={(e) => (out[r.id] = !e.currentTarget.checked)} disabled={busy} aria-label={tf('gd_grp_include', { name: rowLabel(r) })} /></td>
								<th scope="row">{p.name}</th>
								<td class="mono">{shownDay(r.payload) ?? '—'}</td>
								<td class="mono">{p.value}</td>
								<td class="mono">{p.range || '—'}</td>
								<td class="mono">{out[r.id] ? t('gd_grp_pending') : unit ? becomes(r, unit) : '—'}</td>
							</tr>
						{/each}
					</tbody>
				</table>
			</div>
			{#if g.exceptions.length}
				<div>{tp('gd_grp_out', g.exceptions.length)}</div>
				<ul>
					{#each g.exceptions as x (x.row.id)}<li><b>{nameOf(x.row)}</b>: {x.why.map(known).join(' · ')}</li>{/each}
				</ul>
			{/if}
			<div role="status" id="{id}-s" tabindex="-1">{sure ? tf('gd_grp_sure', { u: g.printed, v: unit }) : t('gd_grp_two')}</div>
			{#if sure}
				<div class="p2row">
					<button class="btn sm ok" onclick={() => accept(g)} disabled={busy}>{tp('gd_grp_accept', kept(g).length)}</button>
					<button class="btn sm" onclick={() => takeBack(g, id)} disabled={busy}>{t('gd_grp_undo')}</button>
				</div>
			{/if}
		{/if}
	</section>
{/each}

<style>
	.grp {
		margin: 10px 12px;
		padding: 7px 10px;
		display: flex;
		flex-direction: column;
		align-items: stretch;
		gap: 6px;
		font-size: 12px;
		border-color: var(--line2);
		background: var(--raised);
	}
	.scroll {
		overflow-x: auto;
	}
	table {
		border-collapse: collapse;
	}
	th,
	td {
		padding: 2px 10px 2px 0;
		text-align: left;
		font-weight: normal;
	}
	thead th {
		color: var(--muted);
	}
	.off {
		color: var(--dim);
	}
	ul {
		margin: 0;
		padding-left: 18px;
	}
</style>
