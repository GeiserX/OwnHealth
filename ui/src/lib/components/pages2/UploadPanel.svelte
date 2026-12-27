<script lang="ts">
	// Upload into the current profile: lab PDF or photo, Apple Health export.zip, FHIR / IPS bundle,
	// a LibreView or Dexcom Clarity CSV export, or OwnGenome output (genome-facts.json plus its VCF and
	// index, as files or the whole folder). Each file becomes an import job; this panel polls the jobs
	// until they finish, and shows what a CGM export brought under its row.
	import { listJobs, uploadFiles } from '#lib/api';
	import type { ImportItem, JobInfo } from '#lib/api/types';
	import FeatureOff from '#lib/components/FeatureOff.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import { isOn } from '#lib/state/app.svelte';
	import { errRaw, errText, tf, tp } from '#lib/components/pages1/util.svelte';
	import { poller } from '#lib/logic/poll';
	import { rawGenomeFile } from '#lib/logic/genome';
	import { cgmLines, type CgmLine } from '#lib/logic/cgm_import';
	import { fitDocId, fitHidden, fitLines } from '#lib/logic/fit_import';
	import { leftOut } from '#lib/logic/left_out';
	import LeftOut from '#lib/components/LeftOut.svelte';
	import FitResult from './FitResult.svelte';
	import GarminResult from './GarminResult.svelte';
	import { exportNothing, garminReadings, exportSummary, isActivityExportJob, mixedGadgetbridge } from '#lib/logic/garmin_import';

	// ondone gets the documents the finished jobs made, in upload order; rowsOf counts a document's rows to review.
	let {
		profile,
		profileName,
		archiveAllowed = false,
		ondone,
		rowsOf = () => 0,
		failedOf = () => false
	}: {
		profile: string;
		profileName: string;
		archiveAllowed?: boolean;
		ondone: (documentIds: string[]) => void;
		rowsOf?: (documentId: string) => number;
		failedOf?: (documentId: string) => boolean;
	} = $props();

	let items = $state<ImportItem[]>([]);
	let jobs = $state<Record<number, JobInfo>>({});
	let error = $state<{ text: string; raw: string } | null>(null);
	let pollError = $state<{ text: string; raw: string } | null>(null);
	let skipped = $state(0);
	let busy = $state(false);
	let over = $state(false);
	let fileEl: HTMLInputElement | undefined = $state();
	let archiveEl: HTMLInputElement | undefined = $state();
	let dirEl: HTMLInputElement | undefined = $state();

	// OwnGenome folders hold reports too; only these travel.
	const GENOME_FILE = /(\.json|\.ndjson|\.vcf\.gz|\.vcf\.bgz|\.tbi)$/i;
	const TERMINAL = new Set(['done', 'failed', 'dead']);
	const batchPending = $derived(items.some((item) => item.job_id != null && !TERMINAL.has(jobs[item.job_id]?.state)));
	const waitForSources = $derived(batchPending && !pollError);

	async function send(list: File[], fromFolder = false, archive = false) {
		// A drop does not go through the disabled buttons, so a second upload is refused here.
		if (busy) return;
		const files = fromFolder ? list.filter((f) => GENOME_FILE.test(f.name)) : list;
		skipped = list.length - files.length;
		error = null;
		if (!files.length) {
			error = { text: t('i2_up_none'), raw: '' };
			return;
		}
		// Reads, alignments and plain VCFs go to OwnGenome, not here: say so before sending gigabytes.
		const raw = rawGenomeFile(files.map((f) => f.name));
		if (raw) {
			error = { text: tf('gen_raw_file', { name: raw }), raw: '' };
			return;
		}
		busy = true;
		try {
			const res = await uploadFiles(profile, files, archive);
			// the panel closed or moved to another profile while the files travelled: their rows stay out
			if (gone) return;
			items = res.items;
			jobs = {};
			poll();
		} catch (e) {
			error = { text: errText(e), raw: errRaw(e) };
		} finally {
			busy = false;
		}
	}

	// One polling loop at a time; it ends when the jobs finish, the panel unmounts, or listJobs keeps failing.
	const jobPoll = poller({
		tick: async () => {
			const batch = items;
			const ids = batch.map((i) => i.job_id).filter((x): x is number => typeof x === 'number');
			if (!ids.length) return true;
			const res = await listJobs(ids);
			if (batch !== items || gone) return false;
			for (const j of res.jobs) jobs[j.id] = j;
			return ids.every((id) => jobs[id] && TERMINAL.has(jobs[id].state));
		},
		ondone: () => ondone(docIds()),
		onfail: (e) => (pollError = { text: errText(e), raw: errRaw(e) })
	});
	function poll() {
		pollError = null;
		jobPoll.start();
	}
	// The document each upload made, from the upload answer or its finished job (a FIT or CGM export's
	// job names it in its result, which reaches only those who may read wearables).
	const docOf = (i: ImportItem) =>
		i.document_id ?? (i.job_id != null ? (jobs[i.job_id]?.document_id ?? fitDocId(jobs[i.job_id]) ?? cgmDocument(jobs[i.job_id]?.result) ?? exportDocument(jobs[i.job_id])) : undefined);
	const cgmDocument = (r: unknown) => (cgmLines(r) && typeof (r as { document_id?: unknown }).document_id === 'string' ? (r as { document_id: string }).document_id : undefined);
	const exportDocument = (job: JobInfo | undefined) =>
		job && isActivityExportJob(job.kind) && job.state === 'done' && typeof job.result?.document_id === 'string'
			? job.result.document_id : undefined;
	const docIds = () => [...items.filter((i) => i.kind === 'clinical_archive_jsonl'), ...items.filter((i) => i.kind !== 'clinical_archive_jsonl')].filter((i) => (i.job_id == null || jobs[i.job_id]?.state === 'done')).map(docOf).filter((x): x is string => !!x);
	let gone = false;
	$effect(() => () => {
		gone = true;
		jobPoll.stop();
	});

	function stateOf(i: ImportItem): { word: string; cls: string } {
		// A file sent again whose first import failed is not "already imported": its reason is in Other items.
		if (i.duplicate && i.document_id && failedOf(i.document_id)) return { word: t('i2_up_dup_failed'), cls: 'p-out' };
		if (i.duplicate) return { word: t('i2_up_dup'), cls: 'p-stale' };
		if (i.attached_to) return { word: t('i2_up_attached'), cls: 'p-stale' };
		const j = i.job_id != null ? jobs[i.job_id] : undefined;
		if (!j) {
			const stored = i.job_id == null && i.document_id != null;
			return { word: t(stored ? 'i2_imported' : 'i2_job_queued'), cls: stored ? 'p-ok' : 'p-info' };
		}
		if (exportNothing(j)) return { word: t('i2_garmin_nothing'), cls: 'p-stale' };
		return { word: t('i2_job_' + (j.state === 'failed' ? 'dead' : j.state)), cls: j.state === 'done' ? 'p-ok' : j.state === 'failed' || j.state === 'dead' ? 'p-out' : 'p-info' };
	}
	// the picked files, then an empty picker, so picking the same file again is a new pick
	const files = (e: Event) => {
		const input = e.currentTarget as HTMLInputElement;
		const list = Array.from(input.files ?? []);
		input.value = '';
		return list;
	};
	const lineText = (l: CgmLine) => (l.n != null ? tp(l.key, l.n, l.vars) : tf(l.key, l.vars ?? {}));
</script>

<section
	class="card up"
	class:over
	aria-label={t('i2_upload')}
	ondragover={(e) => {
		e.preventDefault();
		over = true;
	}}
	ondragleave={() => (over = false)}
	ondrop={(e) => {
		e.preventDefault();
		over = false;
		send(Array.from(e.dataTransfer?.files ?? []));
	}}
>
	<h3>{tf('i2_up_t', { name: profileName })}<span class="r kinds">{t('i2_up_kinds')}</span></h3>
	<div class="p2row">
		<button class="btn pri" onclick={() => fileEl?.click()} disabled={busy}>{t('i2_up_files')}</button>
		<button class="btn" onclick={() => dirEl?.click()} disabled={busy}>{t('i2_up_folder')}</button>
		{#if archiveAllowed}
			<button class="btn" onclick={() => archiveEl?.click()} disabled={busy}>{t('arc_upload')}</button>
		{/if}
		<span class="muted" style="font-size:12px">{t('i2_up_drop')}</span>
		<input bind:this={fileEl} type="file" multiple hidden accept=".pdf,image/*,.heic,.zip,.json,.ndjson,.fit,.gz,.bgz,.tbi,.txt,.vcf,.db,.sqlite,.sqlite3,.csv,text/csv,.xml,text/xml,application/xml,application/vnd.sqlite3,application/x-sqlite3,application/octet-stream" onchange={(e) => send(files(e))} />
		<input bind:this={dirEl} type="file" hidden {...{ webkitdirectory: true }} onchange={(e) => send(files(e), true)} />
		{#if archiveAllowed}
			<input bind:this={archiveEl} type="file" multiple hidden accept=".pdf,.png,.jpg,.jpeg,.heic,.heif,.jsonl,.ndjson,.json,.xml,.txt,.md,.html,.htm" onchange={(e) => send(files(e), false, true)} />
		{/if}
	</div>
	<!-- scans and photos still upload with OCR off; this says before the upload that they wait for a person -->
	{#if !isOn('ocr')}<div style="margin-top:8px"><FeatureOff feature="ocr" compact /></div>{/if}
	<div class="note" style="margin-top:8px">
		<span>{t('i2_up_genome')} <a href="https://github.com/GeiserX/OwnGenome" target="_blank" rel="noopener">OwnGenome</a> (https://github.com/GeiserX/OwnGenome).</span>
	</div>
	{#if busy}<div class="muted" role="status" style="margin-top:8px">{t('i2_up_sending')}</div>{/if}
	{#if error}<div class="p2err" role="alert" style="margin-top:8px" title={error.raw || undefined}>{error.text}</div>{/if}
	{#if pollError}
		<div class="p2err" role="alert" style="margin-top:8px" title={pollError.raw || undefined}>
			{pollError.text}
			{#if items.some((item) => item.kind === 'clinical_archive_jsonl' && item.document_id)}
				{t('arc_sources_pending')}
			{/if}
			<button class="btn sm" onclick={poll} disabled={busy}>{t('retry')}</button>
		</div>
	{/if}
	{#if skipped}<div class="dim" style="margin-top:6px;font-size:11.5px">{tp('i2_up_skipped', skipped)}</div>{/if}
	{#if items.length}
		<div class="tscroll">
		<table class="t" style="margin-top:8px" aria-live="polite">
			<tbody>
				{#each items as i (i.sha256 + i.filename)}
					{@const s = stateOf(i)}
					{@const j = i.job_id != null ? jobs[i.job_id] : undefined}
					{@const d = docOf(i)}
					{@const n = d && j?.state === 'done' ? rowsOf(d) : 0}
					{@const cgm = j?.state === 'done' ? cgmLines(j.result) : null}
					{@const fit = j?.state === 'done' ? fitLines(j.result) : null}
					{@const archive = j && isActivityExportJob(j.kind) && TERMINAL.has(j.state) ? exportSummary(j.result) : null}
					<tr>
						<td class="fname">{#if d && (i.kind !== 'clinical_archive_jsonl' || !waitForSources) && (j?.state === 'done' || i.duplicate || i.job_id == null)}<a href="?doc={d}">{i.filename}</a>{:else}{i.filename}{/if}</td>
						<td class="dim" title={i.kind}>{i.kind === 'clinical_archive_jsonl' ? t('arc_review') : i.kind === 'archive_support' ? t('i2_doc') : t('i2_ik_' + i.kind) !== 'i2_ik_' + i.kind ? t('i2_ik_' + i.kind) : i.kind}</td>
						<td style="white-space:nowrap"><span class="pill {s.cls}"><i aria-hidden="true"></i>{s.word}</span>{#if n}<a class="dim" style="font-size:11.5px;margin-left:8px" href="?doc={d}">{tp('i2_up_rows', n)}</a>{/if}</td>
						<td class="dim" style="font-size:11.5px" title={j?.last_error ?? undefined}>{j?.last_error ? errText(new Error(j.last_error)) : ''}</td>
					</tr>
					{#if fit}<tr><td colspan="4"><FitResult lines={fit} label={i.filename} /></td></tr>
					{:else if fitHidden(j)}<tr><td colspan="4" class="dim" style="font-size:12px">{t('i2_fit_hidden')}</td></tr>{/if}
					{#if j?.state === 'done' && j.kind === 'import.gadgetbridge' && mixedGadgetbridge(j.result)}
						<tr><td colspan="4" class="note">{t('i2_gadgetbridge_mixed')}</td></tr>
					{/if}
					{#if archive}<tr><td colspan="4"><GarminResult summary={archive} readings={j?.state === 'done' ? garminReadings(j.result) : null} /></td></tr>{/if}
					{#if j?.state === 'done' && leftOut(j.result?.reasons).n}<tr><td colspan="4"><LeftOut reasons={j.result?.reasons} /></td></tr>{/if}
					{#if cgm}
						<tr>
							<td colspan="4">
								<ul class="cgm-lines" role="list" aria-label={i.filename}>
									{#each cgm as l}<li class:dim={l.key !== 'i2_cgm_imported'}>{lineText(l)}</li>{/each}
								</ul>
							</td>
						</tr>
					{/if}
				{/each}
			</tbody>
		</table>
		</div>
	{/if}
</section>

<style>
	.up {
		margin-bottom: 12px;
		border-style: dashed;
		border-color: var(--line2);
	}
	.up.over {
		border-color: var(--accent);
		background: var(--accent-bg);
	}
	/* the kinds line is long: it wraps instead of being cut, and a file name keeps a readable width
	   when a refusal shares its row */
	.up h3 .r {
		white-space: normal;
		min-width: 0;
	}
	.fname {
		overflow-wrap: anywhere;
		min-width: 9em;
	}
	@media (max-width: 760px) {
		.up h3 .r {
			margin-left: 0;
		}
	}
	.cgm-lines {
		margin: 0;
		padding: 0 0 4px 0;
		list-style: none;
		font-size: 12px;
		overflow-wrap: anywhere;
	}
	.cgm-lines li + li {
		margin-top: 2px;
	}
</style>
