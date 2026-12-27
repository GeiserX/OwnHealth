<script lang="ts">
	// Where a value came from: GET /api/sources/{id}, and the page image with the value's box when the
	// document service can render it. Opened by any SourceChip through openSource().
	import { ApiError, getDocument, getSource, pageImageUrl, requestPageImage } from '#lib/api';
	import type { DocumentDetail, SourceContentWithheld, SourceDetail } from '#lib/api/types';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { paperlessLink } from '#lib/logic/inbox';
	import { isGenomeDocument } from '#lib/logic/documents';
	import { withStepUp } from '../pages2/stepup.svelte';
	import { sourceLabel } from '#lib/logic/format';
	import NotReady from './NotReady.svelte';
	import { sourcePanel } from './source.svelte';
	import { errText, Loader } from './util.svelte';

	let dialog: HTMLDialogElement | undefined = $state();
	const src = new Loader<SourceDetail>();
	let doc = $state<DocumentDetail | null>(null);
	let imgFailed = $state(false);
	let imageUrl = $state<string | null>(null);
	let imageBusy = $state(false);
	let confirmationCancelled = $state(false);
	let imageError = $state<string | null>(null);
	let imageWithheld = $state<SourceContentWithheld>();
	let sourceVersion = 0;

	const messages: Record<SourceContentWithheld, string> = {
		step_up_required: 'genome_page_step_up',
		consent_required: 'genome_document_consent',
		minor_rule: 'genome_document_minor',
		insufficient_scope: 'genome_document_scope',
		sensitive: 'source_page_sensitive'
	};

	/** The page to show: the source's own, else the one a corrected value was first read from. */
	const pageOf = (s: SourceDetail) => (s.document && s.location ? { document: s.document, location: s.location } : s.printed);

	async function loadImage(s: SourceDetail, confirm: boolean) {
		const shown = pageOf(s);
		if (!shown || imageBusy) return;
		const { id } = shown.document;
		const { page } = shown.location;
		const version = sourceVersion;
		let requestError: unknown;
		const request = () => requestPageImage(id, page).catch((error: unknown) => {
			requestError = error;
			throw error;
		});
		let cancelled = false;
		imageBusy = true;
		confirmationCancelled = false;
		imageError = null;
		try {
			const { blob } = confirm ? await withStepUp(request, () => { cancelled = true; }) : await request();
			if (version !== sourceVersion) return;
			imageUrl = URL.createObjectURL(blob);
			imageWithheld = undefined;
		} catch (e) {
			if (version !== sourceVersion) return;
			if (cancelled) {
				imageWithheld = 'step_up_required';
				confirmationCancelled = true;
			} else if (e instanceof ApiError && e.code in messages) {
				imageWithheld = e.code as SourceContentWithheld;
			} else if (confirm) {
				imageWithheld = e === requestError ? undefined : 'step_up_required';
				imageError = errText(e);
			} else {
				imageWithheld = undefined;
				imgFailed = true;
			}
		} finally {
			if (version === sourceVersion) imageBusy = false;
		}
	}

	$effect(() => {
		const id = sourcePanel.src;
		if (!id || !dialog) return;
		doc = null;
		imgFailed = false;
		imageWithheld = undefined;
		imageBusy = false;
		confirmationCancelled = false;
		imageError = null;
		const version = ++sourceVersion;
		if (!dialog.open) dialog.showModal();
		src.run(async () => {
			const s = await getSource(id);
			// The page size comes from the document; drop it if another source was opened meanwhile.
			const current = () => sourceVersion === version && sourcePanel.src === id;
			const shown = pageOf(s);
			if (shown)
				getDocument(shown.document.id)
					.then((d) => current() && (doc = d))
					.catch(() => current() && (doc = null));
			if (current() && shown?.document.mime === 'application/pdf' && isGenomeDocument(shown.document.doc_type)) {
				imageWithheld = s.content_withheld;
				if (!imageWithheld) void loadImage(s, false);
			}
			return s;
		}, id);
		return () => {
			sourceVersion += 1;
			if (imageUrl) URL.revokeObjectURL(imageUrl);
			imageUrl = null;
		};
	});

	function close() {
		sourcePanel.src = null;
		dialog?.close();
	}

	const box = $derived.by(() => {
		const place = src.data ? pageOf(src.data)?.location : undefined;
		const bbox = place?.bbox;
		const page = doc?.pages_info.find((p) => p.page_no === place?.page);
		if (!bbox || !page) return null;
		const [x0, y0, x1, y1] = bbox;
		const pct = (v: number, of: number) => `${((v / of) * 100).toFixed(2)}%`;
		return { left: pct(x0, page.width_pt), top: pct(y0, page.height_pt), width: pct(x1 - x0, page.width_pt), height: pct(y1 - y0, page.height_pt) };
	});
	const day = (v: string | null | undefined) => (v ? v.slice(0, 10) : '—');
	// A code in words, with the code itself when the dict has no word for it (kept in a title).
	const word = (prefix: string, code: string | null | undefined) => {
		if (!code) return '';
		const k = prefix + code;
		return t(k) === k ? code : t(k);
	};
	const reading = (v: { value: string | null; unit: string | null }) => [v.value, v.unit].filter(Boolean).join(' ');
	// The date in a label such as 'OwnGenome · 2026-10-01', for a source with no document date.
	const labelDate = (label: string | null | undefined) => /\b(\d{4}-\d{2}-\d{2})\b/.exec(label ?? '')?.[1] ?? null;
</script>

<dialog bind:this={dialog} class="srcp" onclose={() => (sourcePanel.src = null)} aria-labelledby="srcp-h">
	<div class="card" style="padding:12px 14px">
		<h3 id="srcp-h">
			{src.data?.label ? sourceLabel(src.data.label, t('src_manual')) : t('h1_src_t')}
			<span class="r"><button class="btn sm" onclick={close}>{t('h1_close')}</button></span>
		</h3>
		<div class="mono dim" style="font-size:10.5px;margin:-6px 0 6px">{sourcePanel.src ?? ''}</div>
		{#if src.loading && !src.data}
			<div class="empty">{t('loading')}</div>
		{:else if src.error}
			<NotReady error={src.error} />
		{:else if src.data}
			{@const s = src.data}
			{@const shown = pageOf(s)}
			<table class="t" style="font-size:12px">
				<tbody>
					<tr><td class="dim">{t('h1_src_kind')}</td><td title={s.kind}>{word('src_k_', s.kind)}</td></tr>
					<tr><td class="dim">{t('h1_src_status')}</td><td title={s.status}>{word('src_st_', s.status)}</td></tr>
					{#if s.document}
						<tr>
							<td class="dim">{t('h1_src_doc')}</td>
							<td title={[s.document.doc_type, s.document.report_status].filter(Boolean).join(' · ')}>
								{[s.document.provider_name, word('i2_dt_', s.document.doc_type), word('src_rs_', s.document.report_status)].filter(Boolean).join(' · ')}
							</td>
						</tr>
					{/if}
					{#if s.document?.collected_at || labelDate(s.label)}
						<!-- 'Collected' is the day a sample was taken: only a document's collection date says that. -->
						<tr><td class="dim">{s.document?.collected_at ? t('h1_src_collected') : t('i2_date')}</td><td class="num" style="white-space:nowrap">{s.document?.collected_at ? day(s.document.collected_at) : labelDate(s.label)}</td></tr>
					{/if}
					{#if s.location}<tr><td class="dim">{t('h1_src_page')}</td><td class="num">{s.location.page}{s.document?.pages ? ' / ' + s.document.pages : ''}</td></tr>{/if}
					{#if !s.location && s.printed}<tr><td class="dim">{t('h1_src_printed')}</td><td class="num">{t('h1_src_page')} {s.printed.location.page}{s.printed.document.pages ? ' / ' + s.printed.document.pages : ''}</td></tr>{/if}
					{#if s.import_ref}<tr><td class="dim">{t('h1_src_ref')}</td><td class="mono" style="font-size:11px;word-break:break-all">{s.import_ref}</td></tr>{/if}
					{#if paperlessLink(doc?.flags)}<tr><td class="dim">Paperless</td><td><a href={paperlessLink(doc?.flags)} target="_blank" rel="noopener noreferrer">{t('fu_open_paperless')} ↗</a></td></tr>{/if}
				</tbody>
			</table>
			{#if s.status === 'gone'}<div class="note" style="margin-top:8px">{t('h1_src_gone')}</div>{/if}
			{#if s.corrections?.length}
				<div class="dim" id="srcp-edits" style="font-size:12px;margin-top:8px">{t('cp_version_history')}</div>
				<ol class="edits" aria-labelledby="srcp-edits">
					{#each s.corrections as edit, i (i)}
						<li>
							<span class="num">{reading(edit.from)} → {reading(edit.to)}</span>
							{#if edit.reason && edit.reason !== 'corrected'}<div class="dim">{t('me_reason')}: {edit.reason}</div>{/if}
							<div class="dim">{new Date(edit.recorded_at).toLocaleString(intlLocale(i18n.lang))}</div>
						</li>
					{/each}
				</ol>
			{/if}
			{#if shown}
				{@const genome = isGenomeDocument(shown.document.doc_type)}
				{@const image = genome ? imageUrl : pageImageUrl(shown.document.id, shown.location.page)}
				{#if genome && (imageWithheld || imageError)}
					<div class="note">
						{#if imageWithheld}{t(messages[imageWithheld])}{/if}
						{#if confirmationCancelled}<span role="status">{t('source_confirmation_cancelled')}</span>{/if}
						{#if imageError}<span role="alert">{imageError}</span>{/if}
						{#if imageWithheld === 'step_up_required'}
							<button class="btn sm" type="button" disabled={imageBusy} onclick={() => loadImage(s, true)}>{t('i2_su_t')}</button>
						{/if}
					</div>
				{:else if imgFailed || (genome && shown.document.mime !== 'application/pdf')}
					<div class="empty">{t('h1_src_noimg')}</div>
				{:else if image}
					<div class="pg">
						<img src={image} alt="{t('h1_src_page')} {shown.location.page}" onerror={() => (imgFailed = true)} />
						{#if box}<div class="bb" style="position:absolute;left:{box.left};top:{box.top};width:{box.width};height:{box.height}"></div>{/if}
					</div>
				{:else if imageBusy}
					<div class="empty">{t('loading')}</div>
				{/if}
			{/if}
		{/if}
	</div>
</dialog>

<style>
	.srcp {
		padding: 0;
		border: 0;
		background: transparent;
		color: var(--text);
		width: min(640px, 92vw);
		max-height: 88vh;
	}
	.srcp::backdrop {
		background: rgba(0, 0, 0, 0.55);
	}
	.edits {
		margin: 4px 0 0;
		padding-left: 18px;
		font-size: 12px;
		display: grid;
		gap: 6px;
	}
	.pg {
		position: relative;
		margin-top: 10px;
		border-radius: 4px;
		overflow: hidden;
		background: #f4f2ee;
	}
	.pg img {
		display: block;
		width: 100%;
	}
</style>
