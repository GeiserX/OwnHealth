<script lang="ts">
	// Upload into the current profile: lab PDF or photo, Apple Health export.zip, FHIR / IPS bundle,
	// a LibreView or Dexcom Clarity CSV export, or OwnGenome output (genome-facts.json plus its VCF and
	// index, as files or the whole folder). Each file becomes an import job; this panel polls the jobs
	// until every answer is final, and shows what a CGM export brought under its row. The receipt (logic/receipt.ts)
	// says per file what happened, how many entries it counted and what to do next.
	import { tick } from 'svelte';
	import { ApiError, listJobs, uploadFiles } from '#lib/api';
	import type { ImportItem, JobInfo } from '#lib/api/types';
	import FeatureOff from '#lib/components/FeatureOff.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import { isOn } from '#lib/state/app.svelte';
	import { errRaw, errText, tf, tp } from '#lib/components/pages1/util.svelte';
	import { poller } from '#lib/logic/poll';
	import { rawGenomeFile } from '#lib/logic/genome';
	import { cgmLines, type CgmLine } from '#lib/logic/cgm_import';
	import { fitDocId, fitHidden, fitLines } from '#lib/logic/fit_import';
	import { againWith, folderFiles, jobEnded, newsOf, nextWaiting, onScreen, OUTCOMES, pending, receipt, refusedFiles, replaceRows, resultDoc, toAsk, withJobs, withKnownJobs, withUpload, type LeftOut as NotSent, type Receipt, type ReceiptRow, type Upload } from '#lib/logic/receipt';
	import FitResult from './FitResult.svelte';
	import GarminResult from './GarminResult.svelte';
	import { garminReadings, exportSummary, isActivityExportJob, mixedGadgetbridge } from '#lib/logic/garmin_import';

	// ondone gets the documents the finished jobs made, in upload order; rowsOf counts a document's rows to review.
	// openOf counts all its open items (undefined: not read yet), entryOf names its open item that asks for
	// values typed in by hand, waiting lists the page's documents with rows to review and current is the
	// document on screen.
	let {
		profile,
		profileName,
		archiveAllowed = false,
		ondone,
		rowsOf = () => 0,
		failedOf = () => false,
		openOf = () => undefined,
		entryOf = () => undefined,
		waiting = [],
		current = null
	}: {
		profile: string;
		profileName: string;
		archiveAllowed?: boolean;
		ondone: (documentIds: string[]) => void;
		rowsOf?: (documentId: string) => number;
		failedOf?: (documentId: string) => boolean;
		openOf?: (documentId: string) => number | undefined;
		entryOf?: (documentId: string) => string | undefined;
		waiting?: { id: string; name: string }[];
		current?: string | null;
	} = $props();

	// newest first; which of the earlier ones show is onScreen's rule
	let uploads = $state.raw<Upload<File>[]>([]);
	let sends = 0;
	let jobs = $state<Record<number, JobInfo>>({});
	let error = $state<{ text: string; raw: string } | null>(null);
	let pollError = $state<{ text: string; raw: string } | null>(null);
	// the last upload brought no rows, so the ones on screen belong to the upload before it
	let earlier = $state(false);
	// the files of a refused upload: none of these were stored
	let refused = $state<NotSent[]>([]);
	// what is on its way to the server: a new upload (0), or the upload whose file is sent again
	let sending = $state<number | null>(null);
	const busy = $derived(sending !== null);
	let over = $state(false);
	let fileEl: HTMLInputElement | undefined = $state();
	let archiveEl: HTMLInputElement | undefined = $state();
	let dirEl: HTMLInputElement | undefined = $state();

	const follow = (answers: ImportItem[]) => withKnownJobs(answers, uploads.flatMap((u) => u.items), jobs);

	async function send(list: File[], fromFolder = false, archive = false) {
		// A drop does not go through the disabled buttons, so a second upload is refused here.
		if (busy) return;
		const { files, left: out } = fromFolder ? folderFiles(list) : { files: list, left: [] };
		const names = files.map((f) => f.name);
		earlier = true;
		error = null;
		refused = [];
		if (!files.length) {
			error = { text: t('i2_up_none'), raw: '' };
			refused = out;
			return;
		}
		// Reads, alignments and plain VCFs go to OwnGenome, not here: say so before sending gigabytes.
		const raw = rawGenomeFile(names);
		if (raw) {
			error = { text: tf('gen_raw_file', { name: raw }), raw: '' };
			refused = [...refusedFiles(names, `${raw}: `), ...out];
			return;
		}
		sending = 0;
		try {
			const res = await uploadFiles(profile, files, archive);
			// the panel closed or moved to another profile while the files travelled: their rows stay out
			if (gone) return;
			const added = { id: ++sends, items: follow(res.items), sent: files, archive, left: out, opens: true, told: 'nothing' as const };
			uploads = withUpload(added, views.map((v) => v.u));
			earlier = false;
			poll();
		} catch (e) {
			error = { text: errText(e), raw: errRaw(e) };
			// the server refused a file, so it stored none of them; any other failure does not tell
			if (e instanceof ApiError && e.code === 'unsupported_file') refused = [...refusedFiles(names, e.message), ...out];
		} finally {
			sending = null;
		}
	}

	// A person sends one failed file again: its answer takes the place of the failed row.
	async function again(u: Upload<File>, k: number) {
		if (busy) return;
		const at = againWith(u.items, k);
		const files = at.flatMap((n) => u.sent[n] ?? []);
		if (files.length !== at.length) return;
		earlier = false;
		error = null;
		refused = [];
		sending = u.id;
		try {
			const res = await uploadFiles(profile, files, u.archive);
			if (gone) return;
			const now = { ...u, items: replaceRows(u.items, at, follow(res.items)), opens: false, told: 'nothing' as const };
			uploads = uploads.map((o) => (o.id === u.id ? now : o));
			poll();
			// the button goes with the failed row
			await tick();
			document.getElementById('rc-sum-' + u.id)?.focus();
		} catch (e) {
			error = { text: errText(e), raw: errRaw(e) };
		} finally {
			sending = null;
		}
	}

	// One polling loop at a time, for every upload; it ends when every answer is final (a job that says `failed` is
	// asked about again), the panel unmounts, or listJobs keeps failing.
	const jobPoll = poller({
		tick: async () => {
			tell();
			const asked = uploads;
			const ids = toAsk(asked, jobs);
			if (!ids.length) return true;
			const res = await listJobs(ids);
			if (asked !== uploads || gone) return false;
			jobs = withJobs(jobs, res.jobs);
			tell();
			return !toAsk(uploads, jobs).length;
		},
		ondone: () => {},
		onfail: (e) => (pollError = { text: errText(e), raw: errRaw(e) })
	});
	// The page reads its lists again when the last import of an upload ends, and once more when a failure among them is
	// final. Only the newest upload opens a document, and only the first time: later the person may be at work elsewhere.
	function tell() {
		for (const u of uploads) {
			const news = newsOf(u, jobs);
			if (!news) continue;
			const first = u.told === 'nothing';
			u.told = news;
			ondone(first && u.opens && u === uploads[0] ? docIds(u.items) : []);
		}
	}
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
	const docIds = (items: ImportItem[]) => [...items.filter((i) => i.kind === 'clinical_archive_jsonl'), ...items.filter((i) => i.kind !== 'clinical_archive_jsonl')].filter((i) => (i.job_id == null || jobs[i.job_id]?.state === 'done')).map(docOf).filter((x): x is string => !!x);
	let gone = false;
	$effect(() => () => {
		gone = true;
		jobPoll.stop();
	});

	const sourceOf = (i: ImportItem) => docOf(i) ?? (i.job_id != null ? resultDoc(jobs[i.job_id]) : undefined);
	// an upload with its receipt; `wait` while its imports run
	function viewOf(u: Upload<File>) {
		const wait = pending(u, jobs) && !pollError;
		const got = receipt(
			u.items.map((i) => {
				const doc = sourceOf(i);
				const rows = doc ? rowsOf(doc) : 0;
				return {
					item: i,
					job: i.job_id != null ? jobs[i.job_id] : undefined,
					doc,
					open: doc ? rows || openOf(doc) : undefined,
					entry: doc && !rows ? entryOf(doc) : undefined,
					failedBefore: !!doc && failedOf(doc),
					wait: i.kind === 'clinical_archive_jsonl' && wait,
					lost: !!pollError
				};
			})
		);
		return { u, wait, got };
	}
	type View = ReturnType<typeof viewOf>;
	const views = $derived(onScreen(uploads.map(viewOf), jobs));
	const newest = $derived(earlier ? undefined : views[0]);
	const before = $derived(earlier ? views : views.slice(1));
	// the documents of the last upload that wait for review, in upload order, then the page's others
	const nextDoc = $derived(
		nextWaiting(
			(views[0]?.got.rows ?? []).flatMap((r, k) => (r.outcome === 'review' && r.doc ? [{ id: r.doc, name: views[0].u.items[k].filename, href: r.next.href }] : [])),
			waiting.map((d) => ({ ...d, href: undefined })),
			current
		)
	);
	const listed = (parts: string[]) => parts.join(' · ');
	const filesText = ({ files }: Receipt, left: number) =>
		listed([
			tf('rc_files', { n: OUTCOMES.reduce((n, o) => n + files[o], left) }),
			...OUTCOMES.filter((o) => files[o]).map((o) => tf('rc_f_' + o, { n: files[o] })),
			...(left ? [tf('rc_f_left', { n: left })] : [])
		]);
	const entriesText = (e: NonNullable<ReceiptRow['entries']>) =>
		// when nothing more is known of any entry or row, the line says only how many entries were read
		e.read && e.read === e.total && !e.out ? tf('rc_read', { n: e.read }) : listed([
			tf('rc_entries', { n: e.total }),
			...(e.imported ? [tf('rc_e_imported', { n: e.imported })] : []),
			...(e.review ? [tf('rc_e_review', { n: e.review })] : []),
			...(e.skipped ? [tf('rc_e_skipped', { n: e.skipped })] : []),
			...(e.read ? [tf('rc_e_read', { n: e.read })] : []),
			...(e.out ? [tf('rc_e_out', { n: e.out })] : [])
		]);
	const totalText = (got: Receipt) =>
		listed([
			...(got.rows.some((r) => r.entries) ? [entriesText(got.entries)] : []),
			...(got.partial ? [tf('rc_partial_n', { n: got.partial })] : []),
			...(got.unknown ? [tf('rc_unknown_n', { n: got.unknown })] : [])
		]);

	const PILL = { imported: 'p-ok', review: 'p-watch', repeated: 'p-stale', skipped: 'p-stale', failed: 'p-out', running: 'p-info', unseen: 'p-info' } as const;
	const WORD = { imported: 'i2_job_done', review: 'rc_review', repeated: 'i2_up_dup', skipped: 'i2_garmin_nothing', failed: 'i2_job_dead', running: 'i2_job_queued', unseen: 'rc_unseen' } as const;
	function stateOf(i: ImportItem, r: ReceiptRow): { word: string; cls: string } {
		const j = i.job_id != null ? jobs[i.job_id] : undefined;
		let key: string = WORD[r.outcome];
		// A file sent again whose first import failed is not "already imported": its reason is in Other items.
		if (i.duplicate && r.outcome === 'failed') key = 'i2_up_dup_failed';
		else if (i.attached_to && r.outcome === 'imported') return { word: t('i2_up_attached'), cls: 'p-stale' };
		else if (r.outcome === 'running' && j && j.state !== 'queued') key = 'i2_job_running';
		return { word: t(key), cls: PILL[r.outcome] };
	}
	const whyLeft = (f: NotSent) => (f.why === 'refused' ? (error?.text ?? '') : t(f.why === 'folder' ? 'rc_folder' : 'rc_batch'));
	// the picked files, then an empty picker, so picking the same file again is a new pick
	const files = (e: Event) => {
		const input = e.currentTarget as HTMLInputElement;
		const list = Array.from(input.files ?? []);
		input.value = '';
		return list;
	};
	const lineText = (l: CgmLine) => (l.n != null ? tp(l.key, l.n, l.vars) : tf(l.key, l.vars ?? {}));
</script>

{#snippet notSent(list: NotSent[])}
	<ul class="rc-left">
		{#each list.slice(0, 50) as f}<li>{f.name}<span class="dim"> · {whyLeft(f)}</span></li>{/each}
		{#if list.length > 50}<li class="dim">{tf('rc_more', { n: list.length - 50 })}</li>{/if}
	</ul>
{/snippet}

<!-- each upload has one live region: it speaks when its last import ends, not at each poll -->
{#snippet sum(v: View | undefined, onItsWay: boolean)}
	<div class="rc-sum" role="status" tabindex="-1" id={v && 'rc-sum-' + v.u.id}>{#if onItsWay}{t('i2_up_sending')}{:else if v?.wait}{t('rc_working')}{:else if v}{@const totals = totalText(v.got)}<div>{filesText(v.got, v.u.left.length)}</div>{#if totals}<div class="dim">{totals}</div>{/if}{/if}</div>
{/snippet}

{#snippet rowsOfUpload({ u, wait, got }: View)}
	{#if u.left.length}
		<details class="dim" style="margin-top:6px;font-size:11.5px">
			<summary>{tp('i2_up_skipped', u.left.length)}</summary>
			{@render notSent(u.left)}
		</details>
	{/if}
	<div class="tscroll">
	<table class="t" style="margin-top:8px">
		<tbody>
			{#each u.items as i, k (k)}
				{@const r = got.rows[k]}
				{@const s = stateOf(i, r)}
				{@const j = i.job_id != null ? jobs[i.job_id] : undefined}
				{@const d = sourceOf(i)}
				{@const n = d && j?.state === 'done' ? rowsOf(d) : 0}
				{@const cgm = j?.state === 'done' ? cgmLines(j.result) : null}
				{@const fit = j?.state === 'done' ? fitLines(j.result) : null}
				{@const archive = j && isActivityExportJob(j.kind) && jobEnded(j) ? exportSummary(j.result) : null}
				<tr>
					<td class="fname" id="rc-file-{u.id}-{k}">{#if d && (i.kind !== 'clinical_archive_jsonl' || !wait) && (j?.state === 'done' || i.duplicate || i.job_id == null)}<a href="?doc={d}">{i.filename}</a>{:else}{i.filename}{/if}</td>
					<td class="dim" title={i.kind}>{i.kind === 'clinical_archive_jsonl' ? t('arc_review') : i.kind === 'archive_support' ? t('i2_doc') : t('i2_ik_' + i.kind) !== 'i2_ik_' + i.kind ? t('i2_ik_' + i.kind) : i.kind}</td>
					<td style="white-space:nowrap"><span class="pill {s.cls}"><i aria-hidden="true"></i>{s.word}</span>{#if n}<a class="dim" style="font-size:11.5px;margin-left:8px" href="?doc={d}">{tp('i2_up_rows', n)}</a>{/if}</td>
					<td class="dim" style="font-size:11.5px" title={j?.last_error ?? undefined}>{j?.last_error ? errText(new Error(j.last_error)) : ''}</td>
				</tr>
				<tr>
					<td colspan="4" class="rc-line">
						{#if r.entries}<span>{entriesText(r.entries)}</span>{/if}
						{#if r.note}<span>{t(r.note)}</span>{/if}
						{#if r.next.again && u.sent[k]}<button class="btn sm" aria-describedby="rc-file-{u.id}-{k}" onclick={() => again(u, k)} disabled={busy}>{t(r.next.key)}</button>
						{:else if r.next.again}<span class="dim">{t('rc_pick')}</span>
						{:else if r.next.href}<a href={r.next.href} aria-describedby="rc-file-{u.id}-{k}">{t(r.next.key)}</a>
						{:else}<span class="dim">{t(r.next.key)}</span>{/if}
					</td>
				</tr>
				{#if fit}<tr><td colspan="4"><FitResult lines={fit} label={i.filename} /></td></tr>
				{:else if fitHidden(j)}<tr><td colspan="4" class="dim" style="font-size:12px">{t('i2_fit_hidden')}</td></tr>{/if}
				{#if j?.state === 'done' && j.kind === 'import.gadgetbridge' && mixedGadgetbridge(j.result)}
					<tr><td colspan="4" class="note">{t('i2_gadgetbridge_mixed')}</td></tr>
				{/if}
				{#if archive}<tr><td colspan="4"><GarminResult summary={archive} readings={j?.state === 'done' ? garminReadings(j.result) : null} /></td></tr>{/if}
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
{/snippet}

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
	{#if error}<div class="p2err" role="alert" style="margin-top:8px" title={error.raw || undefined}>{error.text}</div>{/if}
	{#if refused.length}
		<div style="margin-top:6px;font-size:12px">{t('rc_not_stored')} {listed([tf('rc_files', { n: refused.length }), tf('rc_f_left', { n: refused.length })])}</div>
		{@render notSent(refused)}
	{/if}
	{@render sum(newest, sending === 0 || (!!newest && sending === newest.u.id))}
	{#if pollError}
		<div class="p2err" role="alert" style="margin-top:8px" title={pollError.raw || undefined}>
			{pollError.text}
			{#if views.some((v) => v.u.items.some((item) => item.kind === 'clinical_archive_jsonl' && item.document_id))}
				{t('arc_sources_pending')}
			{/if}
			<button class="btn sm" onclick={poll} disabled={busy}>{t('retry')}</button>
		</div>
	{/if}
	{#if views.length && nextDoc}<div style="margin-top:8px"><a class="btn sm" href={nextDoc.href ?? `?doc=${nextDoc.id}`}>{tf('rc_next', { name: nextDoc.name })}</a></div>{/if}
	{#if newest}{@render rowsOfUpload(newest)}{/if}
	{#if before.length}
		<div style="margin-top:12px;font-size:12px"><b>{t('rc_before')}</b></div>
		{#each before as v (v.u.id)}
			{@render sum(v, sending === v.u.id)}
			{@render rowsOfUpload(v)}
		{/each}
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
	.rc-sum {
		margin-top: 8px;
		font-size: 12px;
	}
	.rc-sum:empty {
		margin-top: 0;
	}
	.rc-line {
		font-size: 12px;
		overflow-wrap: anywhere;
	}
	.rc-line > * {
		margin-inline-end: 10px;
	}
	.rc-left {
		margin: 4px 0;
		padding-inline-start: 20px;
		font-size: 12px;
		overflow-wrap: anywhere;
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
