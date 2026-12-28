<script lang="ts">
	import '#lib/components/pages2/pages2.css';
	import { ApiError } from '#lib/api/core';
	import {
		listVisitQuestions, previewVisitQuestions, printVisitQuestions, type QuestionSheet, type VisitQuestions
	} from '#lib/api/visit-questions';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { errText, Loader, tf } from '#lib/components/pages1/util.svelte';
	import { withStepUp } from '#lib/components/pages2/stepup.svelte';
	import { passkeyClosed } from '#lib/components/pages2/webauthn';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale, LANGS, type Lang } from '#lib/i18n/langs';
	import { sheetKey, stillListed } from './selection';

	let { slug, appointment }: { slug: string; appointment: string | null } = $props();

	const list = new Loader<VisitQuestions>();
	let picked = $state<string[]>([]);
	let lang = $state<Lang>(i18n.lang);
	let preview = $state<{ sheet: QuestionSheet; key: string } | null>(null);
	let pdf = $state<{ url: string; filename: string } | null>(null);
	let busy = $state<'preview' | 'pdf' | null>(null);
	let problem = $state('');
	let gone = false;

	const max = $derived(list.data?.max ?? 0);
	const key = $derived(sheetKey(lang, picked));
	const fresh = $derived(preview?.key === key);
	const when = $derived(new Intl.DateTimeFormat(intlLocale(i18n.lang), { dateStyle: 'medium' }));

	const load = () => list.run(() => listVisitQuestions(slug, appointment));
	$effect(() => {
		void load();
	});

	function dropPdf() {
		if (pdf) URL.revokeObjectURL(pdf.url);
		pdf = null;
	}
	$effect(() => () => {
		gone = true;
		dropPdf();
	});

	async function refused(e: unknown) {
		const code = e instanceof ApiError ? e.code : '';
		// a cancelled "confirm it is you" is not a failure: the preview stays, and nothing is said
		if (code === 'step_up_required' || passkeyClosed(e)) return;
		if (code === 'visit_questions_changed') {
			dropPdf();
			preview = null;
			problem = t('vq_changed');
		} else if (code === 'visit_questions_unavailable') {
			dropPdf();
			preview = null;
			problem = t('vq_gone');
			await load();
			if (list.data) picked = stillListed(picked, list.data.items);
		} else {
			problem = errText(e);
		}
	}

	async function show() {
		if (busy || !picked.length) return;
		busy = 'preview';
		problem = '';
		const made = key;
		try {
			const sheet = await previewVisitQuestions(slug, { ids: [...picked], lang });
			if (gone) return;
			dropPdf();
			preview = { sheet, key: made };
		} catch (e) {
			if (!gone) await refused(e);
		} finally {
			busy = null;
		}
	}

	async function print() {
		if (busy || !preview || !fresh) return;
		busy = 'pdf';
		problem = '';
		dropPdf();
		// the options as they were when asked: a retry after the step-up sends these, not later ones
		const body = { ids: [...picked], lang, sha256: preview.sheet.sha256 };
		try {
			const { blob, filename } = await withStepUp(() => printVisitQuestions(slug, body));
			// the page or the profile changed while it was made: this sheet is no longer wanted
			if (gone) return;
			pdf = { url: URL.createObjectURL(new Blob([blob], { type: 'application/pdf' })), filename };
		} catch (e) {
			if (!gone) await refused(e);
		} finally {
			busy = null;
		}
	}
</script>

{#if list.error}
	<div class="card"><NotReady error={list.error} onretry={load} /></div>
{:else if !list.data}
	<div class="card"><div class="empty" role="status">{t('loading')}</div></div>
{:else}
	<div class="grid">
		<section class="card" aria-labelledby="vq-list">
			<h2 id="vq-list">{t('vq_list')}</h2>
			{#if appointment}
				<p class="muted note">{t('vq_for_appointment')} <a href="/care-plans/questions">{t('vq_show_all')}</a></p>
			{/if}
			{#each list.data.items as source (`${source.kind}:${source.id}`)}
				<fieldset disabled={busy !== null}>
					<legend>
						{#if source.kind === 'appointment'}{t('cp_preparation')}: {source.title}{:else}{source.title || t('notes_kind_visit_prep')}{/if}
						· {when.format(new Date(source.at))}
						{#if source.sensitivity.length}<span class="chip">{t('i2_sens_chip')}</span>{/if}
					</legend>
					{#each source.questions as question (question.id)}
						<label class="opt">
							<input
								type="checkbox"
								value={question.id}
								bind:group={picked}
								disabled={picked.length >= max && !picked.includes(question.id)}
							/>
							<span>{question.text}</span>
						</label>
					{/each}
				</fieldset>
			{:else}
				<div class="empty">{t('vq_none')}</div>
			{/each}
			<a class="btn sm" href={appointment ? '/notes?appointment=' + encodeURIComponent(appointment) : '/notes'}>{t('vq_write')}</a>
		</section>

		<section class="card" aria-labelledby="vq-preview">
			<fieldset disabled={busy !== null}>
				<legend>{t('sum_lang')}</legend>
				<div class="langs">
					{#each LANGS as l (l.code)}
						<label class="opt"><input type="radio" name="vq-lang" value={l.code} bind:group={lang} />{l.name}</label>
					{/each}
				</div>
			</fieldset>
			<div role="status">
				{picked.length ? tf('vq_count', { n: picked.length }) : t('vq_empty')}
				{#if picked.length >= max}{tf('vq_limit', { max })}{/if}
			</div>
			<div class="p2row acts">
				<button type="button" class="btn" onclick={show} disabled={!picked.length || busy !== null} aria-busy={busy === 'preview'}>{t('vq_preview')}</button>
				<button type="button" class="btn pri" onclick={print} disabled={!fresh || busy !== null} aria-busy={busy === 'pdf'}>{busy === 'pdf' ? t('sum_making') : t('vq_pdf')}</button>
				{#if pdf && fresh}
					<a class="btn" href={pdf.url} download={pdf.filename}>{t('sum_download')}</a>
					<a class="btn" href={pdf.url} target="_blank" rel="noopener">{t('sum_open')}</a>
				{/if}
			</div>
			<div role="status">{pdf && fresh ? t('vq_ready') : ''}</div>
			{#if problem}<p class="p2err" role="alert">{problem}</p>{/if}

			<h2 id="vq-preview">{t('vq_preview_title')}</h2>
			<div role="status">
				{#if !preview}
					<span class="muted">{t('vq_preview_none')}</span>
				{:else if !fresh}
					{t('vq_stale')}
				{:else}
					{tf('vq_pages', { n: preview.sheet.pages })}
				{/if}
			</div>
			{#if preview && fresh}
				{@const sheet = preview.sheet}
				<article class="sheet" lang={sheet.lang} aria-label={sheet.title}>
					<h3>{sheet.title}</h3>
					<p><strong>{sheet.person}</strong></p>
					<p>{sheet.prepared}</p>
					<p>{sheet.notice}</p>
					{#if sheet.unprintable}<p>{sheet.unprintable}</p>{/if}
					<ul>
						{#each sheet.questions as question, i (i)}
							<li><span aria-hidden="true">☐</span><span class="q">{question}</span></li>
						{/each}
					</ul>
				</article>
			{/if}
		</section>
	</div>
{/if}

<style>
	.grid {
		display: grid;
		grid-template-columns: repeat(2, minmax(0, 1fr));
		gap: 12px;
		align-items: start;
	}
	h2 {
		font-size: 14px;
		margin: 0 0 8px;
	}
	.acts + div + h2,
	.p2err + h2 {
		margin-top: 14px;
	}
	.note {
		font-size: 12px;
		margin: 0 0 8px;
	}
	fieldset {
		border: 0;
		margin: 0 0 12px;
		min-width: 0;
		padding: 0;
	}
	legend {
		color: var(--muted);
		font-size: 12px;
		margin-bottom: 4px;
		overflow-wrap: anywhere;
	}
	.opt {
		align-items: baseline;
		display: flex;
		font-size: 13px;
		gap: 8px;
		padding: 3px 0;
	}
	.opt span,
	.sheet {
		min-width: 0;
		overflow-wrap: anywhere;
	}
	.opt input {
		accent-color: var(--accent);
		flex: none;
	}
	.langs {
		display: flex;
		flex-wrap: wrap;
		gap: 0 14px;
	}
	.acts {
		margin: 8px 0;
	}
	.sheet {
		border: 1px solid var(--line2);
		border-radius: 8px;
		margin-top: 8px;
		padding: 14px 16px;
	}
	.sheet h3 {
		margin: 0 0 6px;
	}
	.sheet p {
		font-size: 12px;
		margin: 0 0 4px;
	}
	.sheet ul {
		list-style: none;
		margin: 12px 0 0;
		padding: 0;
	}
	.sheet li {
		display: flex;
		gap: 8px;
		padding: 4px 0;
	}
	.q {
		min-width: 0;
		white-space: pre-wrap;
	}
	@media (max-width: 860px) {
		.grid {
			grid-template-columns: 1fr;
		}
	}
</style>
