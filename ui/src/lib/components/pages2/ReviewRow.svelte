<script lang="ts">
	import { asksDateOrder } from '#lib/logic/date_order';
	import { undated } from '#lib/logic/date_problems';
	import { appForm } from '#lib/actions/appForm';
	// One extracted row waiting in the review queue: the mockup's `.xr` grid, with accept, edit,
	// reject (with a reason), "add alias" for unknown names, and quarantine for untrusted text.
	import { ApiError, recheckReview } from '#lib/api/core';
	import type { Check, ReviewItem, ReviewRecheck } from '#lib/api/types';
	import { fmtNum, i18n, t } from '#lib/i18n/index.svelte';
	import { errRaw, errText, tf } from '#lib/components/pages1/util.svelte';
	import AgentContext from '#lib/components/inbox/AgentContext.svelte';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import { heldReasons, repeatsLabel, reviewChecks, rowGrounding } from '#lib/logic/inbox';
	import { sameNumber, unitLabel } from '#lib/logic/format';
	import { seenOf, type Seen } from '#lib/logic/draft';
	import { untrack } from 'svelte';
	import { dict } from '#lib/i18n/dict';
	import { day } from './fmt';
	import ReviewRowEditor from './ReviewRowEditor.svelte';

	type Obs = Record<string, string | number | null | undefined>;
	let {
		item,
		selected = false,
		checked = false,
		oncheck,
		noPick = false,
		busy = false,
		threshold = 0.95,
		onselect,
		onaccept,
		onreject,
		ondiscard,
		onalias,
		docName = () => '',
		docReasons = [],
		ready = true,
		onHold = false,
		onask
	}: {
		item: ReviewItem;
		selected?: boolean;
		checked?: boolean;
		oncheck: (on: boolean) => void;
		/** An accept of several rows has this one: it cannot be ticked. */
		noPick?: boolean;
		busy?: boolean;
		threshold?: number;
		onselect: () => void;
		// Each returns its request: the row keeps its form open and shows the error here when it fails.
		// `opened`: the row as it was when its form opened.
		onaccept: (edits?: Record<string, unknown>, opened?: Seen) => Promise<unknown>;
		onreject: (reason: string) => Promise<unknown>;
		ondiscard: () => Promise<unknown>;
		onalias: (body: { alias_group: string; loinc: string | null }) => Promise<unknown>;
		docName?: (id: string) => string;
		/** Reasons the page says once above the rows (every row of the document carries them). */
		docReasons?: readonly string[];
		/** False until the page knows whether the date of the row waits: it is not accepted or edited before. */
		ready?: boolean;
		/** A unit is confirmed for this row together with others: it is not accepted here, as that would leave the unit out. */
		onHold?: boolean;
		/** Set while the date of the row waits for the date order of its document: leads to the question. */
		onask?: () => void;
	} = $props();

	const pl = $derived(item.payload as { observation?: Obs; checks?: Check[]; cells?: Record<string, { text?: string }> });
	const obs = $derived(pl.observation ?? {});
	// The grounding reasons have their own line below; keep them out of the generic check list.
	const GROUNDING_REASONS = ['not_grounded', 'ungrounded_no_word_layer'];
	// One line per reason: the server can file the same reason twice (a conflict from two places).
	const failed = $derived(reviewChecks(pl.checks ?? [], GROUNDING_REASONS));
	const quarantined = $derived(item.reasons.includes('possible_injection'));
	// Reasons in `reasons` that no failed check names, such as a patient identity that does not match: without
	// them a row with every check passed waits for no visible reason. The ones with a line of their own stay out.
	const held = $derived(heldReasons(item.reasons, pl.checks ?? [], [...GROUNDING_REASONS, 'possible_injection', 'loinc_unknown', 'unmapped', ...docReasons]));
	const unknownName = $derived(item.reasons.some((r) => r === 'loinc_unknown' || r === 'unmapped'));
	// A value not found on the page has confidence 0, whatever the extractor scored: the bar says so too.
	const conf = $derived(rowGrounding(item) === 'ungrounded' ? 0 : (item.row_conf ?? 0));
	const lowConf = $derived(item.row_conf != null && item.row_conf < threshold);
	// v0.2: a value not found in the page's word layer is red (confidence 0); a page with no word layer
	// (a scan while OCR is off) is amber, and the person compares each digit with the page image.
	const grounding = $derived(rowGrounding(item));
	const wordLayer = $derived((item.payload as { word_layer?: string }).word_layer ?? null);
	const agent = $derived(item.kind === 'agent_proposal' || item.proposed_by_token != null);
	const tone = $derived(
		quarantined || grounding === 'ungrounded' ? 'bad' : item.reasons.length || lowConf || grounding === 'no_word_layer' ? 'low' : agent ? 'agent' : ''
	);
	// The value as printed (its unit written the usual way), and the stored value in the reader's number
	// format, shown only when it says something the printed one does not.
	const printed = $derived([obs.printed_value, unitLabel(obs.printed_unit == null ? null : String(obs.printed_unit))].filter(Boolean).join(' '));
	// '1,05 mg/dL → 1.05 mg/dL' only changes the notation, so the stored part is left out then.
	const unitOf = (u: unknown) => unitLabel(u == null ? null : String(u));
	const sameReading = $derived(sameNumber(obs.printed_value == null ? null : String(obs.printed_value), obs.value_canonical as string | number | null) && unitOf(obs.printed_unit) === unitOf(obs.unit_canonical));
	const canonical = $derived(
		!sameReading && obs.value_canonical != null && Number.isFinite(Number(obs.value_canonical))
			? `${fmtNum(Number(obs.value_canonical))} ${unitLabel(obs.unit_canonical == null ? null : String(obs.unit_canonical))}`.trim()
			: ''
	);
	const rowText = $derived(Object.values(pl.cells ?? {}).map((c) => c.text ?? '').join(' · '));

	/** No date was read: the accept opens the form, which asks for the day. */
	const asksDay = $derived(undated(item.payload));

	let mode = $state<'' | 'edit' | 'reject' | 'alias' | 'view'>('');
	/** What the form starts with over the row's own values: a correction whose request broke off. */
	let typed = $state.raw<Record<string, unknown>>({});
	/** The row as the open form shows it, and whether the person typed in it. */
	let opened: Seen | undefined;
	let touched = false;
	let root: HTMLElement | undefined = $state();
	export function correct(edits: Record<string, unknown>) {
		if (onask) return onask();
		if (quarantined || !ready) return;
		// a form that is open can hold newer text: it stays as it is
		if (mode) return root?.querySelector<HTMLElement>('form input')?.focus();
		err = null;
		typed = edits;
		opened = seenOf(item);
		touched = false;
		mode = 'edit';
	}
	/** The correction was discarded: a form that only holds it closes. */
	export function withdraw(edits: Record<string, unknown> | undefined) {
		if (mode === 'edit' && typed === edits && !touched && !sending) mode = '';
	}
	let sending = $state(false);
	let rechecking = $state(false);
	let currentChecks = $state<ReviewRecheck | null>(null);
	const fhir = $derived(item.kind === 'candidate_row' && item.status === 'open' && (item.payload.src as { kind?: string } | undefined)?.kind === 'fhir_import');
	async function recheck() {
		if (sending) return;
		rechecking = true;
		currentChecks = null;
		await run(async () => { currentChecks = await recheckReview(item.id); }, false);
		rechecking = false;
	}
	let reason = $state('');
	let alias = $state({ alias_group: '', loinc: '' });
	let err = $state<{ text: string; raw: string; date?: boolean } | null>(null);

	// The answer dated the row: the refusal of its date says nothing any more. A refusal can come before the page
	// knows of the question, so it goes only when a question that was there is gone.
	let asked = false;
	$effect(() => {
		const asks = !!onask;
		if (asked && !asks && untrack(() => err?.date)) err = null;
		asked = asks;
	});

	// Run one decision; the form closes only when it went through, else the error shows in this row.
	async function run(p: () => Promise<unknown>, close = true) {
		// the second of two clicks comes before the button is disabled
		if (sending) return;
		err = null;
		sending = true;
		try {
			await p();
			if (close) mode = '';
		} catch (e) {
			err = { text: e instanceof ApiError && e.code === 'recheck_unavailable' ? t('i2_recheck_unavailable') : errText(e), raw: errRaw(e), date: asksDateOrder(e) };
		} finally {
			sending = false;
		}
	}
	function open(m: typeof mode) {
		err = null;
		typed = {};
		opened = seenOf(item);
		touched = false;
		mode = mode === m ? '' : m;
		if (m === 'alias') alias = { alias_group: String(obs.alias_group ?? ''), loinc: String(obs.loinc ?? '') };
		reason = '';
	}
	// The translated reason is the line; the backend's detail (English, with specifics) is the tooltip,
	// and in English a dim second part. A detail that is only a code never stands in for the reason.
	const label = (c: { reason: string | null }) => {
		const k = 'i2_reason_' + c.reason;
		return t(k) !== k ? t(k) : null;
	};
	const isCode = (d: string) => /^[\w:.-]+$/.test(d.trim()) && !/\s/.test(d.trim());
	type Line = { reason: string | null; detail: string | null; value: string | null };
	const msg = (c: Line) =>
		c.reason === 'conflict' && c.value
			? tf('i2_conflict_val', { v: c.value, date: day(String(obs.effective_at ?? '')) })
			: (label(c) ?? (c.detail && !isCode(c.detail) ? c.detail : t('i2_reason_other')));
	// The server's detail is English: a dim second part in English only, and never one that repeats the label.
	const enLabel = (c: Line) => (dict.en as Record<string, string>)['i2_reason_' + c.reason] ?? null;
	const extra = (c: Line) =>
		i18n.lang === 'en' && c.detail && label(c) && !isCode(c.detail) && !(c.reason === 'conflict' && c.value) && !repeatsLabel(c.detail, enLabel(c)) && !/\([0-9a-f-]{36}\)/.test(c.detail) ? c.detail : '';
	const id = $derived(`rr-${item.id.slice(0, 8)}`);
</script>

<div class="xr {tone}" class:sel={selected} role="group" aria-labelledby="{id}-n" data-row={item.id} bind:this={root}>
	<input type="checkbox" {checked} onchange={(e) => oncheck(e.currentTarget.checked)} aria-label="{t('i2_select')} {obs.printed_name}" disabled={quarantined || noPick} />
	<div class="c-nm">
		<button class="nm" id="{id}-n" onclick={onselect} aria-pressed={selected} title={t('i2_show_on_page')}>{obs.printed_name}</button>
		<div style="font-size:10.5px" class="dim">{t('i2_range')} {obs.printed_ref_range || '—'}</div>
	</div>
	<div class="mono c-lo" style="font-size:11.5px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis" title="{obs.loinc ?? ''} {obs.alias_group ?? ''}">
		{#if quarantined}—{:else}{obs.loinc ?? t('i2_no_loinc')} <span class="dim">{obs.alias_group}</span>{/if}
	</div>
	<div class="num c-val" style="white-space:nowrap;overflow:hidden;text-overflow:ellipsis" title={quarantined ? undefined : [printed, canonical && canonical !== printed ? canonical : ''].filter(Boolean).join(' → ')}>
		{#if quarantined}{t('i2_free_text')}{:else}{printed}{#if canonical && canonical !== printed}{' '}<span class="dim">→ {canonical}</span>{/if}{/if}
	</div>
	<div class="conf">
		{#if quarantined}
			<span class="pill p-out"><i aria-hidden="true"></i>{t('i2_quarantined')}</span>
		{:else}
			<div class="bar" aria-hidden="true"><i style="width:{Math.max(conf * 100, grounding === 'ungrounded' ? 100 : 0)}%;background:{grounding === 'ungrounded' ? 'var(--out)' : conf > 0.9 ? 'var(--ok)' : 'var(--watch)'}"></i></div>
			<span class="num" aria-label="{t('i2_confidence')} {fmtNum(conf, 2)}">{fmtNum(conf, 2)}</span>
		{/if}
	</div>
	<div class="acts" style="justify-content:flex-end">
		{#if quarantined}
			<button class="btn sm" onclick={() => open('view')} aria-expanded={mode === 'view'}>{t('i2_view')}</button>
			<button class="btn sm no" onclick={() => run(ondiscard, false)} disabled={busy || sending}>{t('i2_discard')}</button>
		{:else}
			{#if fhir}<button class="btn sm" onclick={recheck} disabled={busy || rechecking}>{t('i2_recheck_button')}</button>{/if}
			<button class="btn sm ok" onclick={() => (onask ? onask() : !asksDay ? run(() => onaccept(), false) : mode !== 'edit' && open('edit'))} disabled={busy || sending || !ready || onHold} aria-label="{t('i2_accept')} {obs.printed_name}" title={t('i2_accept')}>✓</button>
			<button class="btn sm" onclick={() => (onask && mode !== 'edit' ? onask() : open('edit'))} disabled={!ready && mode !== 'edit'} aria-expanded={mode === 'edit'}>{t('i2_edit')}</button>
			<button class="btn sm no" onclick={() => open('reject')} aria-expanded={mode === 'reject'} aria-label="{t('i2_reject')} {obs.printed_name}" title={t('i2_reject')}>✕</button>
		{/if}
	</div>
	{#if currentChecks}
		<div class="why" role="status">
			<strong>{t('i2_recheck_results')}</strong> · {currentChecks.effective_at ?? '—'} · {t('i2_recheck_' + currentChecks.effective_precision)}
			<div>{t('i2_recheck_manual')}</div>
			{#each reviewChecks(currentChecks.checks, []) as check}
				<div class="muted">● {label(check) ?? t('i2_reason_other')}{#if extra(check)} · {extra(check)}{/if}</div>
			{:else}<div>{t('i2_recheck_clear')}</div>{/each}
		</div>
	{/if}
	{#each failed as c, i (i)}
		<div class="why" style="color:{quarantined ? 'var(--out)' : 'var(--watch)'}" title={c.detail ?? undefined}>{quarantined ? '⚠' : '●'} {msg(c)}{#if extra(c)}<span class="dim"> · {extra(c)}</span>{/if}</div>
	{/each}
	{#each held as r (r)}
		<div class="why" style="color:var(--watch)">● {label({ reason: r }) ?? t('i2_reason_other')}</div>
	{/each}
	{#if grounding === 'ungrounded'}
		<div class="why" style="color:var(--out)" role="note">✕ {t('fu_ungrounded')}</div>
	{:else if grounding === 'no_word_layer'}
		<div class="why" style="color:var(--watch)" role="note">● {t('fu_no_word_layer')}</div>
	{/if}
	{#if agent}
		<div class="why" style="color:var(--accent)">◆ {t('i2_row_agent')}{#if grounding === 'grounded'} · {tf('fu_grounded', { p: Number((item.payload as { page_no?: number }).page_no ?? 1) })}{/if}</div>
		<div class="why"><AgentContext {item} {docName} /></div>
	{:else if wordLayer === 'ocr' || wordLayer === 'paperless_ocr'}
		<div class="why dim">{t(wordLayer === 'ocr' ? 'fu_wl_ocr' : 'fu_wl_paperless')}{#if grounding === 'grounded'} · {tf('fu_grounded', { p: Number((item.payload as { page_no?: number }).page_no ?? 1) })}{/if}</div>
	{/if}
	{#if !failed.length && lowConf && grounding !== 'ungrounded'}
		<div class="why" style="color:var(--watch)">● {tf('i2_low_conf', { c: fmtNum(conf, 2), t: fmtNum(threshold, 2) })}</div>
	{/if}
	{#if unknownName && !quarantined && mode !== 'alias'}
		<div class="why"><button class="lnk" onclick={() => open('alias')}>{t('i2_add_alias')}</button> <span class="dim">{t('i2_add_alias_d')}</span></div>
	{/if}
	{#if mode === 'view'}
		<div class="why"><pre class="p2untrusted">{rowText}</pre><span class="dim" style="font-size:10.5px">trust: untrusted_text</span></div>
	{:else if mode === 'reject'}
		<form use:appForm class="why p2row" onsubmit={(e) => { e.preventDefault(); run(() => onreject(reason.trim())); }} use:focusOnOpen={{ oncancel: () => (mode = '') }}>
			<input autocomplete="off" class="p2in" style="flex:1" bind:value={reason} required placeholder={t('i2_reject_reason')} aria-label={t('i2_reject_reason')} />
			<button class="btn sm no" type="submit" disabled={busy || sending}>{t('i2_reject')}</button>
			<button class="btn sm" type="button" onclick={() => (mode = '')}>{t('i2_cancel')}</button>
		</form>
	{:else if mode === 'edit'}
		<div class="why" oninput={() => (touched = true)}>
			{#key typed}
				<ReviewRowEditor {obs} busy={busy || sending || onHold} start={typed} locked={sending} {asksDay} onsave={(edits) => run(() => onaccept(Object.keys(edits).length ? edits : undefined, opened))}
					oncancel={() => (mode = '')} />
			{/key}
		</div>
	{:else if mode === 'alias'}
		<form use:appForm class="why p2row" onsubmit={(e) => { e.preventDefault(); run(() => onalias({ alias_group: alias.alias_group.trim(), loinc: alias.loinc.trim() || null })); }} use:focusOnOpen={{ oncancel: () => (mode = '') }}>
			<span class="dim">“{obs.printed_name}” →</span>
			<label class="rf" title={t('i2_group_key_d')}>{t('i2_group_key')}<input autocomplete="off" class="p2in mono" style="width:130px" bind:value={alias.alias_group} required /></label>
			<label class="rf">{t('i2_loinc_code')}<input autocomplete="off" class="p2in mono" style="width:90px" bind:value={alias.loinc} /></label>
			<button class="btn sm" type="submit" disabled={busy || sending}>{t('i2_add_alias')}</button>
			<button class="btn sm" type="button" onclick={() => (mode = '')}>{t('i2_cancel')}</button>
		</form>
	{/if}
	{#if onHold}<div class="why dim">{t('gd_grp_hold')}</div>{/if}
	{#if err}<div class="why p2err" role="alert" title={err.raw}>{err.text}</div>{/if}
</div>

<style>
	.nm {
		font-weight: 560;
		background: none;
		border: 0;
		padding: 0;
		text-align: left;
		color: var(--text);
		max-width: 100%;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.nm:hover {
		color: var(--accent);
	}
	.why {
		grid-column: 2/-1;
		font-size: 11px;
	}
	.rf {
		display: grid;
		gap: 2px;
		color: var(--muted);
	}
	.sel {
		box-shadow: inset 3px 0 0 var(--accent);
	}
	/* Phone: one block per row. Line 1 the checkbox, the name and the value; line 2 LOINC and the
	   confidence (the range sits under the name); line 3 the actions. */
	@media (max-width: 760px) {
		.xr {
			grid-template-columns: 20px minmax(0, 1fr) minmax(0, 45%);
			grid-template-areas: 'ck nm val' '. lo conf' '. act act';
			row-gap: 4px;
		}
		.xr > :global(input[type='checkbox']) {
			grid-area: ck;
		}
		.xr > .c-nm {
			grid-area: nm;
		}
		.xr > .c-val {
			grid-area: val;
			text-align: right;
		}
		.xr > .c-lo {
			grid-area: lo;
		}
		.xr > .conf {
			grid-area: conf;
			justify-self: end;
		}
		.xr > .acts {
			grid-area: act;
		}
		.why {
			grid-column: 2 / -1;
		}
	}
	.lnk {
		background: none;
		border: 0;
		padding: 0;
		color: var(--accent);
		font-size: 11px;
	}
</style>
