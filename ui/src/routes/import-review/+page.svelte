<script lang="ts">
	import DailyPreview from '../wearables/DailyPreview.svelte';
	// Mockup screen #import-review: inbox tiles, upload, and the split view (document page with the
	// extracted rows boxed on the left, the rows waiting for a person on the right).
	import '#lib/components/pages2/pages2.css';
	import { page } from '$app/state';
	import { goto } from '$app/navigation';
	import { onDestroy, tick, untrack } from 'svelte';
	import {
		acceptReview as sendAccept,
		getImportReview,
		getMe,
		getReviewItem,
		getSource,
		addAlias,
		bulkAccept as sendBulk,
		dismissReview as sendDismiss,
		documentFileUrl,
		getDocument,
		listDocuments,
		listInboxes,
		listProfileJobs,
		listReview,
		rejectReview as sendReject,
		retractDocument as sendRetract,
		setDateOrder as sendDateOrder
	} from '#lib/api';
	import type { DocumentDetail, DocumentSummary, JobInfo, McpChangeReview, ReviewItem, SourceDetail } from '#lib/api/types';
	import type { InboxSource } from '#lib/api/inbox';
	import AgentContext from '#lib/components/inbox/AgentContext.svelte';
	import ProposalRows from '#lib/components/inbox/ProposalRows.svelte';
	import SharedRelative from '#lib/components/inbox/SharedRelative.svelte';
	import { familyTitle, isFamilyKind } from '#lib/logic/sharedFamily';
	import { FHIR_ITEM_KINDS, birthDateConfirmEdits, birthDateHold, clearsSchedule, clinvarFailing, heldFutureVisit, heldVisitDetail, heldWithoutStatus, documentReasons, selectableRows, fhirTileSource, inboxSummary, latestJob, nearDuplicateOf, othersGrouped, paperlessLink, proposalRows, rowGrounding, syncGapMessage, unmappedKeys, unmappedSummary } from '#lib/logic/inbox';
	import { CHOICES } from '#lib/logic/manual_entry';
	import { rederiveDiff } from '#lib/logic/rederiveDiff';
	import { reviewTotal, settleDecision, takeTold } from '#lib/logic/review_reload';
	import type { Draft } from '#lib/logic/draft';
	import { amendedAsks, amendedValue, earlierFields } from '#lib/logic/amended_report';
	import { acceptConfirmed, acceptReadyRows, acceptRows, decisionGroups, everyRow, notSent, OPEN_LIMIT, type ConfirmedUnit, type RowOutcome } from '#lib/logic/decision_groups';
	import type { AcceptKind } from '#lib/logic/accept_results';
	import { asksDateOrder, DATE_ORDERS, dateOrderChoice, dateWaits, otherOrderDates, rowDate, sameAnswerFrees, shownDay } from '#lib/logic/date_order';
	import { dayAccept, datePick, dayRows, pickableDay, utcDay } from '#lib/logic/date_problems';
	import { ApiError } from '#lib/api/core';
	import ConfirmRow from '#lib/components/ConfirmRow.svelte';
	import PageHeader from '#lib/components/PageHeader.svelte';
	import DocumentFileLink from '#lib/components/pages2/DocumentFileLink.svelte';
	import { isGenomeDocument, scannerLayerNote, uploadStartsOpen } from '#lib/logic/documents';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { Loader, errRaw, errText, tf, tp } from '#lib/components/pages1/util.svelte';
	import PageView, { type Box } from '#lib/components/pages2/PageView.svelte';
	import GroupedDecisions from '#lib/components/pages2/GroupedDecisions.svelte';
	import ReviewRow from '#lib/components/pages2/ReviewRow.svelte';
	import DraftRecovery from '#lib/components/pages2/DraftRecovery.svelte';
	import UploadPanel from '#lib/components/pages2/UploadPanel.svelte';
	import ArchiveReview from '#lib/components/pages2/ArchiveReview.svelte';
	import ShcPanel from '#lib/components/pages2/ShcPanel.svelte';
	import ShcDocument from '#lib/components/pages2/ShcDocument.svelte';
	import { shcCards, shcWaiting, shcWithheld } from '#lib/logic/shc';
	import { cgmDoc, type CgmLine } from '#lib/logic/cgm_import';
	import { fitDocLines } from '#lib/logic/fit_import';
	import { changeRows, dailySeriesLabel, storedValuesUnknown } from '#lib/logic/mcp_change';
	import { fieldKey, kindUi, optionKey, reviewFields } from '../health-log/kinds';
	import { proposalTitle, type FamilyProposal } from '#lib/logic/gedcom';
	import { focusOrder } from '#lib/logic/imaging';
	import { lookupLinked, openingPage, revealRow } from '#lib/logic/review_link';
	import FitResult from '#lib/components/pages2/FitResult.svelte';
	import GarminResult from '#lib/components/pages2/GarminResult.svelte';
	import { exportSummary, mixedGadgetbridge } from '#lib/logic/garmin_import';
	import ManualEntry from '#lib/components/ManualEntry.svelte';
	import { day, fileSize, plain } from '#lib/components/pages2/fmt';
	import { fmtNum, i18n, t } from '#lib/i18n/index.svelte';
	import { app, currentProfile, sameSession, setProfile } from '#lib/state/app.svelte';
	import { acceptResults } from '#lib/state/accept_results.svelte';
	import { drafts } from '#lib/state/draft.svelte';

	const THRESHOLD = 0.95;
	const transferFormats: Readonly<Record<string, string>> = {
		pdf: 'PDF', image: 'PNG / JPEG', fhir_json: 'FHIR (JSON)', fhir_ndjson: 'FHIR (NDJSON)', ccda: 'C-CDA', clinical_archive_jsonl: 'JSONL',
	};
	const prof = $derived(currentProfile());
	// sources is null when the inbox list failed for another reason than "not yours to manage".
	const queue = new Loader<{ slug: string; read: number; items: ReviewItem[]; linked: ReviewItem | null; linkGone: boolean; linkError: unknown; openByKind?: Record<string, number>; docs: DocumentSummary[]; fhirDoc: DocumentSummary | null; jobs: JobInfo[]; sources: InboxSource[] | null }>();
	// "Not a duplicate? reject" waits for a second click: it retracts this document.
	let confirmDup = $state(false);
	// The list and the document both count the open items of the document. `read` says which of them was asked for last.
	let reads = 0;
	const doc = new Loader<DocumentDetail & { read: number }>();
	async function readDoc(id: string) {
		const read = ++reads;
		return { ...(await getDocument(id)), read };
	}
	const documentProfile = $derived(app.me?.profiles.find((profile) => profile.id === doc.data?.profile_id));
	const canReviewArchive = $derived(
		documentProfile && ['owner', 'guardian', 'caregiver'].includes(documentProfile.role)
	);
	const transfer = new Loader<Awaited<ReturnType<typeof getImportReview>>>();
	let inspectingTransfer = $state<string | null>(null);
	let openDiff = $state<string | null>(null);
	function inspectTransfer(id: string) {
		if (inspectingTransfer === id && transfer.data?.proposal_id === id && !transfer.error) {
			inspectingTransfer = null;
			return;
		}
		inspectingTransfer = id;
		void transfer.run(() => getImportReview(id), id);
	}
	let showUpload = $state(false);
	// With nothing waiting for review, the page is where a file goes in: the upload panel starts open,
	// once per profile, and the person can still close it (uploadStartsOpen).
	const uploadDecided = new Set<string>();
	$effect(() => {
		if (uploadStartsOpen(uploadDecided, prof?.slug ?? '', queue.data, queue.loading, !!page.url.searchParams.get('doc'))) showUpload = true;
	});
	let showShc = $state(false);
	let busy = $state(false);
	let actionError = $state<{ text: string; raw: string; recovery?: boolean } | null>(null);
	// "Document withdrawn: …" after a person rejects a whole document.
	let notice = $state<string | null>(null);
	let selected = $state<string | null>(null);
	let pageNo = $state(1);
	let zoom = $state(1);
	let checked = $state<Record<string, boolean>>({});
	let rejectingDoc = $state(false);
	let docReason = $state('');
	// #453: the collection day typed for each document held for its dates, by document id.
	let pickedDay = $state<Record<string, string>>({});
	// The status picked for each held visit whose source did not say whether it took place, by item id.
	let pickedStatus = $state<Record<string, string>>({});
	const visitStatuses = CHOICES.visit?.find((c) => c.field === 'visit_status')?.options ?? [];
	// A photo or scanned PDF (pending_document): its values are typed in by hand, then the item closes.
	let entering = $state<string | null>(null);
	// The observations saved for the scan being entered; "Done" needs at least one.
	let enteredIds = $state<string[]>([]);
	let confirmDismiss = $state<string | null>(null);
	// "Discard" on an Apple Health export held for its birth date waits for a second click: it retracts the export.
	let confirmDiscard = $state<string | null>(null);
	function enter(id: string | null) {
		entering = id;
		enteredIds = [];
		confirmDismiss = null;
	}
	const itemParam = $derived(page.url.searchParams.get('item'));
	// A citation link (an agent's crop_url) names the source: its page and box are selected on its document.
	const srcParam = $derived(page.url.searchParams.get('src'));
	const cited = new Loader<{ src: string; detail: SourceDetail | null }>();
	$effect(() => {
		const src = srcParam;
		if (src) cited.run(async () => ({ src, detail: await getSource(src).catch(() => null) }), src);
	});
	const citedSel = $derived(srcParam ? 'src:' + srcParam : null);
	const documentSummary = (id: string | null) =>
		doc.data?.id === id ? doc.data : queue.data?.docs.find((d) => d.id === id);
	const docName = (id: string | null) => {
		const d = documentSummary(id);
		return d ? docLabel(d) : '';
	};

	function load(): Promise<void> {
		const slug = prof?.slug;
		if (!slug) return Promise.resolve();
		inspectingTransfer = null;
		const linkedId = itemParam;
		const read = ++reads;
		return queue.run(async () => {
			const [r, d, f, j, s, linked] = await Promise.all([
				listReview({ status: 'open', profile: slug }),
				listDocuments(slug).catch(() => ({ items: [] as DocumentSummary[] })),
				// the FHIR tile's newest import, whatever the evidence order of the list above puts first
				listDocuments(slug, { latest: 'fhir', limit: 1 }).then((x) => x.items[0] ?? null, () => null),
				listProfileJobs(slug).catch(() => ({ jobs: [] as JobInfo[] })),
				// The inbox tile; a viewer who cannot manage sources (403) just sees the setup tile. Any other
				// failure leaves the tile at '—' rather than claiming there is no inbox.
				listInboxes().catch((e) => (e instanceof ApiError && e.status === 403 ? { items: [] as InboxSource[] } : { items: null })),
				// a failed lookup (a 500, no network) is shown with a retry, never as a settled item
				lookupLinked(linkedId, getReviewItem)
			]);
			// any open item a link names (an agent's proposal, a record change, an import row) opens here;
			// a settled or unavailable one says so instead of showing an unrelated queue
			return { slug, read, items: r.items, ...linked, openByKind: r.open_by_kind, docs: d.items, fhirDoc: f, jobs: j.jobs, sources: s.items };
		}, `${slug}:${linkedId ?? ''}`);
	}
	$effect(() => {
		void prof?.slug;
		load();
	});

	const linkedItem = $derived(queue.data?.linked?.id === itemParam ? queue.data?.linked : null);
	const linkGone = $derived(!!itemParam && !!queue.data?.linkGone && !queue.loading);
	const linkError = $derived(itemParam && !queue.loading ? queue.data?.linkError : null);
	const items = $derived.by(() => {
		const rows = queue.data?.items ?? [];
		const linked = linkedItem;
		if (linked && linked.profile_id === prof?.id && !rows.some((row) => row.id === linked.id)) {
			return [linked, ...rows];
		}
		return rows;
	});
	// An agent's observations proposal is shown row by row next to its document, like an import.
	const isObsProposal = (i: ReviewItem) => i.kind === 'agent_proposal' && !!i.document_id && proposalRows(i) != null;
	const docsWithRows = $derived.by(() => {
		const ids = new Set(items.filter((i) => (i.kind === 'candidate_row' || i.kind === 'amended_report' || isObsProposal(i)) && i.document_id).map((i) => i.document_id as string));
		return (queue.data?.docs ?? []).filter((d) => ids.has(d.id));
	});
	// A proposal link can point to another profile or beyond the first queue page.
	let revealedChange: string | null = null;
	$effect(() => {
		const item = linkedItem;
		if (!item) {
			revealedChange = null;
			return;
		}
		if (item.id === revealedChange) return;
		const profile = app.me?.profiles.find((p) => p.id === item.profile_id);
		if (!profile) return;
		if (profile.slug !== prof?.slug) {
			setProfile(profile.slug);
			return;
		}
		if (!items.some((row) => row.id === item.id)) return;
		revealedChange = item.id;
		void tick().then(() => {
			if (item.id !== itemParam) return;
			revealRow(document, item.id);
		});
	});

	// An item link opens its document when the item is one of its rows; any other item (a scan waiting
	// for values, a proposal with no document) opens in 'Other items' and the first document with rows shows.
	const itemDoc = $derived.by(() => {
		const it = items.find((i) => i.id === itemParam);
		return it && (it.kind === 'candidate_row' || it.kind === 'amended_report' || isObsProposal(it)) ? it.document_id : null;
	});
	const docId = $derived(page.url.searchParams.get('doc') ?? itemDoc ?? docsWithRows[0]?.id ?? null);
	// where the cited source sits, once its answer is for this link and this document
	const citedAt = $derived.by(() => {
		const c = cited.data;
		if (!c || c.src !== srcParam || !c.detail?.location || c.detail.document?.id !== docId) return null;
		return { ...c.detail.location, label: c.detail.label ?? '' };
	});
	// a link with no page of its own opens on the cited page
	$effect(() => {
		const at = citedAt;
		if (at && !page.url.searchParams.get('page')) pageNo = at.page;
	});
	// The select always holds the open document, also one with no rows left (a scan, a link from MCP).
	const docOptions = $derived.by(() => {
		if (!docId || docsWithRows.some((d) => d.id === docId)) return docsWithRows;
		const d = (queue.data?.docs ?? []).find((x) => x.id === docId);
		return d ? [...docsWithRows, d] : docsWithRows;
	});
	// A link to a scan waiting for values opens its entry form once, and again after another link.
	let autoOpened: string | null = null;
	$effect(() => {
		if (autoOpened !== itemParam) autoOpened = null;
		const it = items.find((i) => i.id === itemParam);
		if (it?.kind === 'pending_document' && autoOpened !== it.id) {
			autoOpened = it.id;
			enter(it.id);
		}
	});
	// The two-click "reject as duplicate", the form to withdraw the document with its reason, and the offer to answer again
	// belong to one document: another document starts without them.
	$effect(() => {
		void docId;
		confirmDup = false;
		rejectingDoc = false;
		docReason = '';
		answerAgain = null;
	});
	$effect(() => {
		const id = docId;
		if (!id) return;
		selected = itemParam ?? citedSel;
		checked = {};
		// a citation link on the same document with no page keeps the cited page, not page 1
		pageNo = openingPage(page.url.searchParams.get('page'), untrack(() => citedAt));
		doc.run(() => readDoc(id), id);
	});
	function reloadDoc() {
		const id = docId;
		if (id) doc.run(() => readDoc(id), id);
	}
	// The queue can arrive before the document flags. Archive rows always need a versioned preview.
	const rows = $derived(items.filter((i) => i.kind === 'candidate_row' && i.document_id === docId && !i.payload.archive_pdf));
	// The changed values of the open document (#650). They have their controls in Other items.
	const amendedHere = $derived(items.filter((i) => i.kind === 'amended_report' && i.document_id === docId).length);
	const docProposals = $derived(items.filter((i) => isObsProposal(i) && i.document_id === docId).map((i) => ({ item: i, rows: proposalRows(i) ?? [] })));
	// v0.2: "probably the same as document X" (dedup level 2) is a banner over that document's rows.
	const near = $derived(nearDuplicateOf(items, docId));
	const others = $derived(
		othersGrouped(items.filter((i) => !((i.kind === 'candidate_row' || isObsProposal(i)) && i.document_id === docId) && i.id !== near?.id))
	);
	const nearOf = $derived.by(() => {
		const id = (near?.payload as { same_as?: string } | undefined)?.same_as;
		return id ? { id, doc: (queue.data?.docs ?? []).find((x) => x.id === id) ?? null } : null;
	});
	// Documents whose import failed: they have no pages and no rows, and the reason is in Other items.
	const failedDocs = $derived(new Set(items.filter((i) => i.kind === 'job_failed' && i.document_id).map((i) => i.document_id as string)));
	const docFailed = $derived(!!docId && failedDocs.has(docId));
	const docNameOf = (id: string) => {
		const d = (queue.data?.docs ?? []).find((x) => x.id === id);
		return d ? docLabel(d) : '';
	};
	const pg = (i: ReviewItem) => Number((i.payload as { page_no?: number }).page_no ?? 1);
	const pinfo = $derived(doc.data?.pages_info.find((p) => p.page_no === pageNo) ?? null);
	// a SMART Health Card document: its rows came from the signed card, so it has no pages to show
	const shcDoc = $derived(shcCards(doc.data?.flags));
	// a LibreView or Dexcom Clarity export: its readings went to Wearables, so it has no pages nor rows
	const cgm = $derived(cgmDoc(doc.data?.flags));
	const vendorName = (p: string) => (t('fu_k_' + p) === 'fu_k_' + p ? p : t('fu_k_' + p));
	const cgmText = (l: CgmLine) => (l.n != null ? tp(l.key, l.n, l.vars) : tf(l.key, l.vars ?? {}));
	// a FIT activity file: what it holds, and that its route was not stored
	const fitDoc = $derived(fitDocLines(doc.data?.flags));
	const exportDoc = $derived(exportSummary(doc.data?.flags));
	const boxes = $derived<Box[]>([
		...rows
			.filter((i) => pg(i) === pageNo && Array.isArray((i.payload as { bbox?: number[] }).bbox))
			.map((i) => ({
				id: i.id,
				bbox: (i.payload as { bbox: number[] }).bbox,
				tone: (i.reasons.includes('possible_injection') || rowGrounding(i) === 'ungrounded' ? 'bad' : i.reasons.length ? 'low' : '') as Box['tone'],
				label: String(((i.payload as { observation?: { printed_name?: string } }).observation ?? {}).printed_name ?? '')
			})),
		// The cited source's box, selected; a citation with only a page draws none and says so.
		...(citedAt?.bbox && citedAt.page === pageNo && citedSel ? [{ id: citedSel, bbox: citedAt.bbox as number[], tone: '' as Box['tone'], label: citedAt.label }] : []),
		// An agent's rows the server found on this page; a row not found has no box to draw.
		...docProposals.flatMap((p) =>
			p.rows
				.filter((r) => r.bbox && r.page === pageNo)
				.map((r) => ({ id: `${p.item.id}:${r.index}`, bbox: r.bbox as number[], tone: (r.problems.length ? 'low' : '') as Box['tone'], label: r.name }))
		)
	]);
	// Pages carrying text aimed at an AI or hidden text (lane B's flags on the page and on the document).
	const flagged = $derived.by(() => {
		const d = doc.data;
		if (!d) return [] as number[];
		const pages = new Set(d.pages_info.filter((p) => p.flags && ('possible_injection' in p.flags || 'hidden_text' in p.flags)).map((p) => p.page_no));
		for (const n of (d.flags?.hidden_text as number[] | undefined) ?? []) pages.add(n);
		return [...pages].sort((a, b) => a - b);
	});
	const paperlessUrl = $derived(paperlessLink(doc.data?.flags));
	// A scan whose own OCR layer was not used: the sentence the page details allow (scannerLayerNote).
	const scanNote = $derived(doc.data && doc.data.id === docId ? scannerLayerNote(doc.data.flags, doc.data.pages_info) : null);
	const untrusted = $derived(!!doc.data?.flags?.possible_injection || flagged.length > 0 || rows.some((r) => r.reasons.includes('possible_injection')));
	const duplicate = $derived(rows.flatMap((i) => ((i.payload as { checks?: { reason: string | null; detail: string | null }[] }).checks ?? []).filter((c) => c.reason === 'duplicate'))[0] ?? null);
	// #438: a PDF whose printed dates read as two days; the person picks the reading (logic/date_order.ts).
	// #647: the rows whose date is only one reading. Their accept and edit lead to the question first.
	const waiting = $derived(
		new Set(
			items
				.filter((i) => (i.kind === 'candidate_row' || i.kind === 'amended_report') && i.document_id === docId && doc.data?.id === docId && dateWaits(doc.data.flags, rowDate(i.payload)))
				.map((i) => i.id)
		)
	);
	// The document whose question the server asked for in a refusal. The queue holds only the first items, so a
	// row that waits can be missing from `waiting`. The question then stays until an answer is saved.
	let askedFor = $state<string | null>(null);
	// A changed value of this document whose accept was refused: its earlier result can be withdrawn by now. The same
	// answer, given once more, then makes the value a result of its own. It is offered while the value waits here.
	let answerAgain = $state<string | null>(null);
	const again = $derived(items.some((i) => i.id === answerAgain && i.document_id === docId));
	const asks = $derived(waiting.size > 0 || (!!docId && askedFor === docId) || again);
	const dateOrder = $derived(doc.data?.id === docId ? dateOrderChoice(doc.data?.flags, i18n.lang, asks) : null);
	let orderAnswers = $state(0);
	// Until the document is read nobody knows which rows wait. If it cannot be read, its error offers a retry.
	const orderKnown = $derived(doc.data?.id === docId);
	// #453: what is wrong with the dates, in words, and a day picker when the order choice does not settle them.
	const dayPick = $derived(doc.data?.id === docId ? datePick(doc.data?.flags, rows, THRESHOLD, !!dateOrder) : null);
	// The server refuses a day after its own UTC date. Read again when the person uses the picker or the
	// accept, so a page left open past UTC midnight allows the new day.
	let todayUtc = $state(utcDay());
	const dayValue = $derived((docId && pickedDay[docId]) || dayPick?.chosen || '');
	const bulkRows = $derived(rows.filter((i) => !i.reasons.length && (i.row_conf ?? 0) >= THRESHOLD));
	const bulkable = $derived(bulkRows.length);
	const picked = $derived(rows.filter((i) => checked[i.id]));
	// The header box: every row that can be ticked (quarantined rows cannot), all or none.
	const tickable = $derived(selectableRows(rows).filter((id) => !stale.includes(id)));
	const allPicked = $derived(tickable.length > 0 && tickable.every((id) => checked[id]));
	function pickAll(on: boolean) {
		for (const id of tickable) checked[id] = on;
	}
	// The queue brings the first page of open items, so a long document can have open items not loaded
	// yet: the box then says it covers the rows shown, not the whole document.
	// An older document opened from a link may not be in the summaries the queue lists (the newest ones):
	// its own detail carries the same count, and is read again after each decision (act).
	const listed = (id: string | null) => !!id && (queue.data?.docs ?? []).some((x) => x.id === id);
	// Where both have a count, the one that was asked for last is the one to trust.
	const openCount = $derived.by(() => {
		const inList = (queue.data?.docs ?? []).find((x) => x.id === docId);
		const own = doc.data?.id === docId ? doc.data : null;
		return (own && own.read > (queue.data?.read ?? 0) ? own : (inList ?? own))?.open_review ?? null;
	});
	const loadedHere = $derived(items.filter((i) => i.document_id === docId).length);
	const notLoaded = $derived(openCount == null ? 0 : Math.max(0, openCount - loadedHere));
	// #453: the accept on the picked day; its count is the document's only when every open row is loaded.
	const dayOffer = $derived(dayPick ? dayAccept(dayPick, notLoaded) : null);
	// A reason every row of the document carries (the patient on the report is not this profile's) is said
	// once above the rows, with what to do about it, instead of on each row or nowhere.
	const docReasons = $derived(documentReasons(rows));
	// Only this document's rows: the footer must not claim an agent proposed rows a PDF import produced.
	const agentCount = $derived(
		rows.filter((i) => i.proposed_by_token != null).length + items.filter((i) => i.kind === 'agent_proposal' && i.document_id === docId).length
	);

	function pick(id: string) {
		selected = id;
		const it = rows.find((i) => i.id === id);
		if (it) pageNo = pg(it);
		requestAnimationFrame(() => document.querySelector('.box.on')?.scrollIntoView({ block: 'nearest', inline: 'nearest' }));
		document.getElementById(`rr-${id.slice(0, 8)}-n`)?.scrollIntoView({ block: 'nearest' });
	}

	function toDateQuestion() {
		document.getElementById('dorder')?.focus();
	}
	const anyWaits = (list: readonly ReviewItem[]) => !!dateOrder && list.some((i) => waiting.has(i.id));

	// An item the link names can be beyond the first page of the queue: it stays in the link.
	const documentLink = (i: ReviewItem) => `?doc=${i.document_id}${itemParam === i.id ? `&item=${i.id}` : ''}`;

	// an answer can come after the person left this page, also when they are back on the same address by then
	let left = false;
	onDestroy(() => {
		left = true;
		// what a panel says is not true for ever: the next page looks again
		drafts.leave();
	});
	// how often the address or the person changed: the way to another report and back ends on the same address
	const place = $derived(`${page.url.href} ${prof?.slug} ${app.me?.user.id}`);
	let moves = 0;
	$effect(() => {
		void place;
		moves++;
	});
	/** Gives whether the person stayed where they are now. */
	function staying() {
		const [from, since] = [place, moves];
		return () => !left && moves === since && place === from;
	}

	// A decision on a row ends an interrupted one on it. What can change other rows has the panel look again, and so
	// has a decision that failed: the row can be closed by an earlier request, or by this one without its answer.
	const after = <A extends unknown[], R>(send: (...a: A) => Promise<R>, done: (r: R, a: A) => void) =>
		async (...a: A): Promise<R> => {
			let r: R;
			try {
				r = await send(...a);
			} catch (e) {
				drafts.recheck();
				throw e;
			}
			done(r, a);
			return r;
		};
	const acceptReview = after(sendAccept, (_, [{ id }]) => drafts.settle(id));
	const rejectReview = after(sendReject, (_, [id]) => drafts.settle(id));
	const dismissReview = after(sendDismiss, (_, [id]) => drafts.settle(id));
	const setDateOrder = after(sendDateOrder, drafts.recheck);
	const retractDocument = after(sendRetract, drafts.recheck);
	const bulkAccept = after(sendBulk, ({ accepted }) => {
		for (const id of accepted) drafts.settle(id);
		drafts.recheck();
	});

	const rowOf: Record<string, ReviewRow | undefined> = $state({});
	let going = 0;
	/**
	 * From the panel to the row, as it is now: its own form opens with the correction, and the person sends it there.
	 * Only for the last draft asked for, while it is held, and when the row is still what the panel says.
	 */
	async function toRow(d: Draft) {
		const here = staying();
		const mine = ++going;
		const counts = () => here() && mine === going;
		await load();
		if (!counts() || queue.error) return;
		await tick();
		const it = items.find((i) => i.id === d.id);
		if (!(await drafts.stands(d, it ?? null)) || !counts()) return;
		const report = (it ?? d.now ?? d.seen).document_id;
		if (it && (!report || report === docId)) {
			revealRow(document, it.id);
			rowOf[it.id]?.correct(d.edits ?? {});
		} else void goto(`?${report ? `doc=${report}&` : ''}item=${d.id}`);
	}

	/** Whether this is a changed value whose accept was refused, and the same answer can take it off a withdrawn result. */
	function followsAnswer(it: ReviewItem, e: unknown): boolean {
		return it.kind === 'amended_report' && e instanceof ApiError && e.code === 'conflict' && sameAnswerFrees(doc.data?.flags, rowDate(it.payload));
	}

	// `inRow`: the caller shows the error next to its own control, so the failure is thrown back to it.
	// `decided`: the item, when it can belong to another document than the open one.
	// `here`: the page still shows what it showed when the decision began. A late refusal acts on nothing else.
	async function act(fn: (here: () => boolean) => Promise<unknown>, inRow = false, decided: ReviewItem | null = null) {
		const plan = focusPlan();
		const at = docId;
		const here = staying();
		busy = true;
		actionError = null;
		notice = null;
		try {
			await fn(here);
		} catch (e) {
			// the document changed since the page read it: the question comes with its new flags
			if (here() && asksDateOrder(e)) {
				askedFor = decided?.document_id ?? at;
				if (!decided || askedFor === at) reloadDoc();
				else void goto(documentLink(decided));
			} else if (here() && e instanceof ApiError && e.code === 'review_item_changed') reloadDoc(); // another answer: show it
			else if (here() && at && decided?.document_id === at && orderKnown && followsAnswer(decided, e)) answerAgain = decided.id; // the question can be off the page: this shows it
			if (inRow) throw e;
			// said only beside the report it is about: elsewhere the lists that load again show the row still waiting
			if (here()) actionError = {
				text: errText(e),
				raw: errRaw(e),
				recovery: e instanceof ApiError && e.code === 'gadgetbridge_recovery_unverified'
			};
		} finally {
			busy = false;
			refreshReviewTotal();
			// Also after a failure: a batch that failed at row N already accepted rows 1 to N-1.
			// A card document's note counts its rows that wait for this reader (open_review). While the
			// document's first load is still out it may be a card too, and that answer may predate this
			// decision: the reload supersedes it (Loader ignores answers older than its newest call). A
			// document missing from the summaries the refresh lists counts its not-loaded rows from its
			// detail too, read again once that refresh settles (logic/review_reload.ts).
			const id = docId;
			settleDecision(id, {
				readNow: !!id && (!!shcDoc || doc.data?.id !== id),
				refresh: load,
				listed,
				open: () => docId,
				reloadDoc
			}).then(async () => {
				await tick();
				if (!left) refocus(plan);
			});
		}
	}
	// Focus after a decision (Accept, Dismiss, Reject…). The pressed button is disabled while the request
	// runs and then goes away with its row, so focus would fall to the page body. It goes to the next row
	// instead: the same control again when the row stays (the decision failed), else the first control of
	// the nearest row below, else above (logic/imaging.ts focusOrder). Rows carry `data-row`; a row's
	// confirm step sits in a sub-row that carries `data-row-of`, and a decision there counts as the row's.
	type FocusPlan = { rows: string[]; index: number };
	const focusables = (row: HTMLElement) =>
		[...row.querySelectorAll<HTMLElement>('button, a[href], input, select, textarea')].filter((el) => !(el as HTMLButtonElement).disabled);
	function focusPlan(): FocusPlan | null {
		const el = document.activeElement;
		const row = el instanceof HTMLElement ? el.closest<HTMLElement>('[data-row], [data-row-of]') : null;
		const id = row?.dataset.row ?? row?.dataset.rowOf;
		if (!el || !row || !id) return null;
		const order = [...document.querySelectorAll<HTMLElement>('[data-row]')].map((r) => r.dataset.row ?? '');
		// from a sub-row, a row that stays gets focus on its first control
		const index = row.dataset.row ? focusables(row).indexOf(el as HTMLElement) : -1;
		return { rows: focusOrder(order, id), index };
	}
	function refocus(plan: FocusPlan | null) {
		const at = document.activeElement;
		// focus that is still on a control (the person moved on, or it never left) stays where it is
		if (!plan || (at && at !== document.body && at.isConnected)) return;
		for (const [i, id] of plan.rows.entries()) {
			const row = document.querySelector<HTMLElement>(`[data-row="${CSS.escape(id)}"]`);
			if (!row) continue;
			const controls = focusables(row);
			const target = (i === 0 ? controls[plan.index] : undefined) ?? controls[0];
			if (target) target.focus();
			else {
				row.tabIndex = -1;
				row.focus();
			}
			return;
		}
	}
	// The top bar and the sidebar show the household total; refresh it from /me after every decision.
	// It also says which role the person has now: a result or a draft on rows that they no longer decide on goes away.
	// If that call fails the old number stays, and the queue's own load shows the error.
	// An answer to an earlier question, or for an earlier sign-in, changes nothing.
	function refreshReviewTotal() {
		const at = app.me;
		const newest = reviewTotal();
		getMe()
			.then((m) => {
				if (at && app.me === at && at.user.id === m.user.id && newest()) takeTold(at, m);
			})
			.catch(() => undefined);
	}
	const acceptPicked = () =>
		anyWaits(picked)
			? toDateQuestion()
			: acceptSeveral('picked', picked, (list, _, told) => acceptRows(list, (row) => acceptReview(row, undefined, row.kind, shownDay(row.payload)), sameSession(), undefined, told));
	const acceptReady = () =>
		anyWaits(bulkRows) ? toDateQuestion() : acceptSeveral('ready', bulkRows, (list, at) => acceptReadyRows(list, () => bulkAccept(at, THRESHOLD)));
	/** The accept of the rows held only for their dates, on the day that the person picked. The day is the collection date of the document then, so its header is read again, as after the order choice. */
	function acceptOnDay(id: string, day: string) {
		const send = async () => {
			const taken = await bulkAccept(id, THRESHOLD, day);
			reloadDoc();
			return taken;
		};
		const list = dayRows(rows, THRESHOLD);
		if (list.length) return acceptSeveral('dated', list, () => acceptReadyRows(list, send));
		// Only rows that the page has not loaded can be taken then. The result counts them and names none. A refusal has
		// no row to stand at, so the page says it as for any other decision.
		const run = acceptResults.begin('dated', docName(id), []);
		if (!run) return;
		return act(async (here) => {
			try {
				const { accepted } = await send();
				acceptResults.end(run, accepted.map((row): RowOutcome => ({ id: row, name: '', result: 'accepted' })), left);
			} catch (e) {
				acceptResults.close(run);
				throw e;
			}
			if (!here()) return;
			await tick();
			document.getElementById(`grp-result-${run}`)?.focus();
		});
	}
	const rowAct = (fn: (here: () => boolean) => Promise<unknown>) => act(fn, true);
	// Rows of one report that share a misread unit (logic/decision_groups.ts). While a unit is confirmed for them, the
	// accepts that send no confirmed unit leave them alone.
	let onHold = $state.raw<string[]>([]);
	// The rows of an accept of several rows, from its begin until the queue is read again after its end: no accept takes
	// them. The accept can be one that this person began before they left this page and came back. What the page has of
	// the rows is old after the end. A failed read clears the queue, which ends this too.
	let ran = $state.raw<{ ids: string[]; queue: unknown } | null>(null);
	const old = $derived(ran && ran.queue === queue.data ? ran.ids : []);
	const stale = $derived([...acceptResults.sending, ...old]);
	const readAgain = (ids: string[]) => void (ran = { ids: [...old, ...ids], queue: queue.data });
	const noAccept = $derived([...onHold, ...stale]);
	// What each accept of several rows did, newest first. It is kept outside the page, so that a refresh, an empty queue,
	// a failed reload, a way through another page or a sign-in of the same person leaves it until the person closes it.
	const shownResults = $derived(acceptResults.shown);
	/** The pressed button goes away with its result, so the focus moves to the next result, or to the page. */
	function closeResult(id: number) {
		const next = shownResults[shownResults.findIndex((r) => r.id === id) + 1];
		acceptResults.close(id);
		document.getElementById(next ? `grp-result-${next.id}` : 'main')?.focus({ preventScroll: !next });
	}
	// a run from before a return to this page ended: the lists here can be older than its answer
	let late = acceptResults.late.length;
	$effect(() => {
		const ended = acceptResults.late.slice(late);
		if (!ended.length) return;
		late += ended.length;
		untrack(() => {
			readAgain(ended.flat());
			void load();
			reloadDoc();
			refreshReviewTotal();
		});
	});
	/** One accept of several rows of the open report. `send` says what became of each, and the page shows it as a result. */
	async function acceptSeveral(kind: AcceptKind, list: ReviewItem[], send: (list: ReviewItem[], report: string, told: RowOutcome[]) => Promise<RowOutcome[]>) {
		const at = docId;
		if (!at) return;
		const [ids, start, told]: [string[], RowOutcome[], RowOutcome[]] = [list.map((r) => r.id), notSent(list), []];
		const run = acceptResults.begin(kind, docName(at), ids);
		if (!run) return;
		let ended = false;
		const end = (outcomes: RowOutcome[], broke?: unknown) => {
			if (ended) return;
			ended = true;
			acceptResults.end(run, outcomes, left, broke);
			readAgain(ids);
		};
		try {
			for (const id of ids) checked[id] = false;
			await rowAct(async (here) => {
				const outcomes = await send(list, at, told);
				end(outcomes);
				if (here()) {
					await tick();
					document.getElementById(`grp-result-${run}`)?.focus();
				}
				// the page brings up the question about the date order when the server asks for it
				const asks = outcomes.find((o) => asksDateOrder(o.error));
				if (asks) throw asks.error;
				if (here() && outcomes.some((o) => o.result === 'changed')) reloadDoc();
			});
		} catch (e) {
			// After the end, the row and its refusal are in the result. Before it, the page itself failed: the run ends
			// all the same, and its result says so.
			end(everyRow(start, told), e);
		}
	}
	const acceptGroup = (group: ReviewItem[], reading: ConfirmedUnit, live: () => boolean) =>
		acceptSeveral('unit', group, (list, at, told) => {
			const same = sameSession();
			return acceptConfirmed(list, reading, {
				open: async () => (await listReview({ status: 'open', profile: prof?.slug, document_id: at, limit: OPEN_LIMIT })).items,
				groups: (open) => decisionGroups(open, THRESHOLD, (row) => waiting.has(row)),
				accept: (row, edits, saw, day) => acceptReview(row, edits, saw, day, true)
			}, () => live() && same(), told);
		});
	async function rejectDoc() {
		const id = docId;
		if (!id) return;
		const name = docName(id) || (doc.data ? plain(doc.data.filename) : '');
		await act(async (here) => {
			await retractDocument(id, docReason.trim());
			if (!here()) return; // the form and its reason are those of another document by now
			rejectingDoc = false;
			docReason = '';
			await goto('?');
			notice = tf('i2_doc_retracted', { name });
		});
	}
	// Close the scan's item with the values typed from it, so the audit says which ones.
	const doneEntering = (it: ReviewItem) =>
		act(async () => {
			await dismissReview(it.id, `entered by hand: ${enteredIds.join(', ')}`);
			enter(null);
		});

	// Inbox tiles: what each channel left in the queue, and its newest import.
	const docOf = (id: string | null) => (queue.data?.docs ?? []).find((x) => x.id === id) ?? null;
	// this profile's newest job of a kind
	const latest = (kind: string) => latestJob(queue.data?.jobs ?? [], kind, prof?.id);
	const latestDoc = (type: string) => (queue.data?.docs ?? []).find((d) => d.doc_type === type) ?? null;
	// The item list holds one page. The server's breakdown covers the whole queue and can confirm zero.
	const count = (...kinds: string[]) => {
		const byKind = queue.data?.openByKind;
		if (!byKind) return undefined;
		return kinds.reduce((total, kind) => total + (byKind[kind] ?? 0), 0);
	};
	// A connector pull runs no import job: the tile then names the newest FHIR document itself.
	const fhir = $derived(fhirTileSource(latest('import.fhir_bundle'), queue.data?.fhirDoc ?? null));
	// Each count says what it counts ("3 to review"): a bare 0 under a finished import read as "nothing happened".
	const tiles = $derived<{ k: string; d: JobInfo | null; doc?: DocumentSummary | null; n: number | null | undefined; sub?: string; warn?: string }[]>([
		{ k: 'i2_in_lab', d: latest('import.pdf'), doc: latestDoc('lab_report'), n: count('candidate_row', 'document_identity', 'amended_report', 'pending_document') },
		// An Apple Health export's own records go straight in. Its clinical records (clinical-records/*.json)
		// are FHIR: the ones that need a look wait as fhir_unmapped and count on the FHIR / IPS tile, so this
		// tile has no count of its own.
		{ k: 'i2_in_apple', d: latest('import.apple_health'), doc: (queue.data?.docs ?? []).find((x) => x.flags?.apple_health) ?? null, n: null },
		{ k: 'i2_in_fhir', d: fhir.job, doc: fhir.doc, n: count(...FHIR_ITEM_KINDS) },
		// the weekly ClinVar check is no inbox, so its failure shows here, with what it finds
		{ k: 'i2_in_genome', d: latest('import.genome_facts'), doc: latestDoc('genomics'), n: count('genome_reinterpretation'), warn: clinvarFailing(queue.data?.sources) ? t('i2_cv_failing') : undefined },
		{ k: 'i2_in_agent', d: null, n: count('agent_proposal', 'mcp_change'), sub: t('i2_in_agent_d') },
	]);
	// v0.2: one Inbox tile, as the mockup draws it: how many sources, how many failing, and the held mail
	// (the server's count). The per-source detail lives on the Inbox screen. No inbox yet: a setup tile.
	const ready = $derived(!!queue.data);
	const inbox = $derived(queue.data ? inboxSummary(queue.data.sources) : null);
	// The newest import's file name and day, apart: a long name gives way, the day always shows.
	function jobParts(j: JobInfo | null, d?: DocumentSummary | null): { name: string | null; when: string | null } {
		const doc = j?.document_id ? (queue.data?.docs ?? []).find((x) => x.id === j.document_id) : d;
		const name = j?.filename ?? (doc ? plain(doc.filename) : null);
		const when = j ? day(j.finished_at ?? j.created_at) : doc?.collected_at ? day(doc.collected_at) : null;
		return { name: name || null, when };
	}

	const docLabel = (d: DocumentSummary) => `${plain(d.filename) || d.provider_name || d.id.slice(0, 8)}`;
	const kindWord = (prefix: string, v: string) => (t(prefix + v) !== prefix + v ? t(prefix + v) : v);
	function mcpChange(i: ReviewItem): McpChangeReview | null {
		return i.kind === 'mcp_change' ? i.payload as McpChangeReview : null;
	}

	function changeValue(value: unknown): string {
		if (value === null || (Array.isArray(value) && value.length === 0)) return t('i2_mc_empty');
		if (Array.isArray(value)) return value.map(changeValue).join(', ');
		return typeof value === 'object' ? (JSON.stringify(value) ?? '') : String(value);
	}

	function reviewValue(kind: string, field: string, value: unknown): string {
		const spec = kindUi(kind)?.fields.find((f) => f.name === field);
		return spec?.options?.includes(String(value)) ? t(optionKey(kind, field, String(value))) : changeValue(value);
	}

	function otherTitle(i: ReviewItem): string {
		const p = i.payload as Record<string, unknown>;
		const change = mcpChange(i);
		if (change?.draft.record_kind === 'wearable_derived_import') return t('wd_import');
		if (change?.draft.record_kind === 'wearable_derived_day') return t('wd_correct');
		if (change?.draft.record_kind === 'inbox_import') return t('i2_transfer_title');
		if (change) {
			const kind = change.draft.record_kind;
			return tf('i2_mc_' + change.draft.op, { kind: kindUi(kind) ? t(`hl_${kind}_title`) : kindWord('tl_ty_', kind) });
		}
		if (i.kind === 'agent_proposal') return tf('i2_ag_t', { kind: kindWord('i2_pk_', String(p.kind ?? '')), token: String(p.token_label ?? '—') });
		// A failed job's payload may carry no file name; its document has one. Never show the job kind as a name.
		if (i.kind === 'job_failed') {
			// a profile delete's retry, not an import
			if (p.kind === 'blobs.unlink') return t('i2_jf_unlink_t');
			const file = (p.filename ? String(p.filename) : '') || docName(i.document_id);
			return file ? tf('i2_jf_t', { file }) : t('i2_kind_job_failed');
		}
		if (i.kind === 'candidate_row') {
			const d = (queue.data?.docs ?? []).find((x) => x.id === i.document_id);
			return tf('i2_cr_t', { name: String((p.observation as { printed_name?: string })?.printed_name ?? ''), doc: d ? docLabel(d) : '—' });
		}
		const amended = amendedValue(i, fmtNum);
		if (amended?.name) return amended.name;
		// A row from a FHIR bundle or a SMART Health Card names its source: the card's signer, type and day.
		if (i.kind === 'fhir_unmapped') {
			const label = (p.src as { label?: string } | undefined)?.label;
			if (label) return String(label);
		}
		// A connector pull's resources of one type we do not show yet, or a C-CDA upload's section left
		// unread: one line with their count.
		const grouped = unmappedSummary(i);
		if (grouped) return tp(unmappedKeys(grouped).title, grouped.count, { type: grouped.type, source: grouped.source || '—', n: fmtNum(grouped.count) });
		// A DICOM study the import did not send: what it is, and whom the disc names.
		if (i.kind === 'imaging_study') {
			const what = [p.description, p.modality, p.study_date].filter(Boolean).map(String).join(' · ') || t('i2_kind_imaging_study');
			return p.patient_name ? tf('i2_img_t', { what, who: String(p.patient_name) }) : what;
		}
		// A scan's chip already says what it is; the line names the file.
		if (isFamilyKind(i.kind)) return familyTitle(i.kind, p, null, (k, v) => (v ? tf(k, v) : t(k)));
		if (i.kind === 'family_proposal') return proposalTitle(p as FamilyProposal, i18n.lang, (k, v) => (v ? tf(k, v) : t(k)));
		if (i.kind === 'pending_document' && i.document_id && docName(i.document_id)) return docName(i.document_id);
		const hold = birthDateHold(i, i18n.lang);
		if (hold) return t(hold.confirmable ? 'i2_bd_t' : 'i2_bd_far_t');
		const rdiff = rederiveDiff(i, i18n.lang);
		if (rdiff) {
			const preview = rdiff.names.slice(0, 3).join(', ');
			const extra = rdiff.names.length > 3 ? ` +${rdiff.names.length - 3}` : '';
			// what the update changed, then what it kept for a person to check
			const counts = [
				rdiff.rows.length ? tp('i2_rd_t', rdiff.rows.length, { n: fmtNum(rdiff.rows.length) }) : '',
				rdiff.kept ? tp('i2_rd_held_t', rdiff.kept, { n: fmtNum(rdiff.kept) }) : ''
			].filter(Boolean);
			const base = counts.join(' · ');
			return preview ? `${base} · ${preview}${extra}` : base;
		}
		return t('i2_kind_' + i.kind);
	}
	function otherText(i: ReviewItem): string {
		const p = i.payload as Record<string, unknown>;
		const inner = p.payload as Record<string, unknown> | undefined;
		if (i.kind === 'agent_proposal') return String(inner?.text ?? JSON.stringify(inner ?? {}));
		if (i.kind === 'job_failed') {
			const err = String(p.error ?? p.last_error ?? '');
			// errText says the server's code for a locked PDF ('pdf_password: …') in the reader's language.
			return errText(new Error(err));
		}
		return '';
	}
	// why a row waits, in the reader's language
	// a held DICOM study has reasons of its own, worded for a disc
	const reasonsText = (i: ReviewItem) => i.reasons.map((r) => kindWord(i.kind === 'imaging_study' ? 'i2_img_reason_' : 'i2_reason_', r)).join(' · ');
	const imagingAcceptable = (i: ReviewItem) => ['identity_mismatch', 'second_patient', 'unsupported_charset'].includes(String((i.payload as Record<string, unknown>).reason));
</script>

{#snippet dateQuestion(archive = false)}
	{#if dateOrder && docId}
		<div class="banner dorder" id="dorder" tabindex="-1" role="group" aria-labelledby="dorder-title">
			<span style="font-size:12px"><b id="dorder-title" style="color:var(--watch)">{t('i2_date_order_title')}</b>{#if (doc.data?.flags?.date_order as { unclear?: boolean } | undefined)?.unclear !== false} · <span class="muted">{t(archive ? 'arc_date_order_d' : 'i2_date_order_d')}</span>{/if}</span>
			<table class="dotab">
				<thead>
					<tr>
						<th></th>
						<th scope="col">{t('i2_date_order_printed')}</th>
						{#each DATE_ORDERS as o (o)}<th scope="col">{t('i2_date_order_' + o)}</th>{/each}
					</tr>
				</thead>
				<tbody>
					{#each dateOrder.lines as l (l.field)}
						<tr>
							<th scope="row">{t('i2_date_order_' + l.field)}</th>
							<td class="mono">{l.printed}</td>
							{#each DATE_ORDERS as o (o)}<td class:now={dateOrder.current === o}>{l[o] || '—'}</td>{/each}
						</tr>
					{/each}
				</tbody>
			</table>
			<span class="p2row" style="gap:6px">
				{#each DATE_ORDERS as o (o)}
					<button class="btn sm" class:ok={dateOrder.chosen === o} aria-pressed={dateOrder.chosen === o} disabled={busy || (dateOrder.chosen === o && !asks)} onclick={() => docId && act(async () => { await setDateOrder(docId, o); askedFor = answerAgain = null; orderAnswers++; reloadDoc(); })}>{t('i2_date_order_' + o)}</button>
				{/each}
				{#if !dateOrder.chosen}<span class="muted" style="font-size:12px">{t('i2_date_order_now')}: {t('i2_date_order_' + dateOrder.current)}</span>{/if}
			</span>
			{#if again}<span class="muted" role="note" style="font-size:12px">{t('i2_date_order_again')}</span>{/if}
		</div>
	{/if}
{/snippet}

{#snippet proposals()}
	{#each docProposals as p (p.item.id)}
		<div class="prop" data-row={p.item.id} tabindex="-1">
			<div style="font-size:12px"><span class="chip" style="color:var(--accent);border-color:rgba(60,186,221,.5)">{t('i2_agent_chip')}</span> ◆ {otherTitle(p.item)}</div>
			<ProposalRows rows={p.rows} {busy} onaccept={(edits) => act(() => acceptReview(p.item, edits))} onreject={() => act(() => rejectReview(p.item.id, 'rejected in review'))} />
			<AgentContext item={p.item} docName={docNameOf} />
		</div>
	{/each}
{/snippet}

<PageHeader title={t('nav_imp')} sub={t('i2_imp_sub')}>
	{#snippet right()}
		<button class="btn" onclick={() => (showShc = !showShc)} aria-expanded={showShc}>{t('shc_btn')}</button>
		<button class="btn pri" onclick={() => (showUpload = !showUpload)} aria-expanded={showUpload}>{t('i2_upload')}</button>
	{/snippet}
</PageHeader>

{#if showUpload && prof}
	<!-- a new profile gets a new panel: no file row, job poll or upload in flight carries over to it -->
	{#key prof.slug}
		<UploadPanel
			profile={prof.slug}
			profileName={prof.display_name}
			archiveAllowed={prof.archive_intake}
			rowsOf={(id) => items.filter((i) => (i.kind === 'candidate_row' || i.kind === 'amended_report') && i.document_id === id).length}
			failedOf={(id) => failedDocs.has(id)}
			openOf={(id) => queue.data?.docs.find((d) => d.id === id)?.open_review}
			entryOf={(id) => items.find((i) => i.kind === 'pending_document' && i.document_id === id)?.id}
			waiting={docsWithRows.map((d) => ({ id: d.id, name: docLabel(d) }))}
			current={docId}
			ondone={(ids) => {
				load();
				refreshReviewTotal();
				if (ids[0]) goto(`?doc=${ids[0]}`);
			}}
		/>
	{/key}
{/if}

{#if showShc && prof}
	<!-- a new profile gets a new panel: no card or question carries over to it -->
	{#key prof.slug}
		<ShcPanel
			profile={prof.slug}
			profileName={prof.display_name}
			ondone={() => {
				load();
				refreshReviewTotal();
			}}
		/>
	{/key}
{/if}

<div class="inbox">
	{#each tiles as b (b.k)}
		{@const job = b.sub == null && ready ? jobParts(b.d, b.doc) : null}
		<div class="ib">
			<div class="ibt">{t(b.k)}</div>
			{#if !ready}
				<span class="c dim" aria-label={t('loading')}>—</span>
			{:else if b.n === undefined}
				<span class="c dim" title={t('i2_count_unavailable')}>
					<span aria-hidden="true">—</span><span class="sr-only">{t('i2_count_unavailable')}</span>
				</span>
			{:else if b.n !== null}
				<span class="cnt"><span class="c" style="color:{b.n ? 'var(--watch)' : 'var(--dim)'}">{b.n}</span> <span class="cw">{t('i2_tile_review')}</span></span>
			{/if}
			{#if b.warn}<div class="ibw">{b.warn}</div>{/if}
			{#if job && (job.name || job.when)}
				<div class="ibs dim job" title={[job.name, job.when].filter(Boolean).join(' · ')}>{#if job.name}<span class="nm">{job.name}</span>{/if}{#if job.name && job.when}<span class="dt">&nbsp;·&nbsp;</span>{/if}{#if job.when}<span class="dt">{job.when}</span>{/if}</div>
			{:else}
				<div class="ibs dim wrap">{b.sub ?? (ready ? t(b.k === 'i2_in_fhir' ? 'i2_in_fhir_none' : 'i2_in_none') : '')}&nbsp;</div>
			{/if}
		</div>
	{/each}
	{#if ready && inbox && !inbox.sources}
		<a class="ib lnkt" href="/inbox">
			<div class="ibt">{t('i2_inbox_tile')}</div>
			<div class="ibs dim wrap">{t('fu_tile_setup')}</div>
		</a>
	{:else}
		<a class="ib lnkt" href="/inbox">
			<div class="ibt">{t('i2_inbox_tile')}</div>
			{#if inbox}<span class="cnt"><span class="c" style="color:{inbox.held ? 'var(--watch)' : 'var(--dim)'}">{inbox.held}</span> <span class="cw">{t('i2_in_held')}</span></span>{:else}<span class="c dim" aria-label={t('loading')}>—</span>{/if}
			<div class="ibs dim">
				{#if inbox}{tp('fu_tile_sources', inbox.sources)}{#if inbox.failing}{' · '}<span style="color:var(--out)">{tf('fu_tile_failing', { n: inbox.failing })}</span>{/if}{/if}&nbsp;
			</div>
		</a>
	{/if}
</div>

{#if ready && !queue.data?.openByKind}
	<p class="note" role="status">{t('i2_count_unavailable_note')}</p>
{/if}

{#if actionError}<div class="p2err" role="alert" style="margin-bottom:8px" title={actionError.raw}>{actionError.text}
	{#if actionError.recovery}<a href="/documents">{t('i2_docs_link')}</a>{/if}
</div>{/if}
{#if notice}<div class="p2ok" role="status" style="margin-bottom:8px;font-size:12px">{notice}</div>{/if}
{#each drafts.shown as held (held.n)}
	<DraftRecovery {held} {busy} ready={(report) => !report || report !== docId || orderKnown} onrow={toRow}
		ondiscard={(d) => rowOf[d.id]?.withdraw(d.edits)} onlooked={() => { void load(); reloadDoc(); refreshReviewTotal(); }} />
{/each}
{#each shownResults as r, n (r.id)}
	{@const accepted = r.outcomes.filter((o) => o.result === 'accepted').length}
	{@const unsent = r.outcomes.filter((o) => o.result === 'unsent')}
	<!-- one request for all rows that the server refused: nothing was accepted, and its sentence is said once -->
	{@const none = r.kind === 'ready' || r.kind === 'dated' ? r.outcomes.find((o) => o.result === 'refused') : undefined}
	<!-- a row without a clear answer can be accepted, so with no other one the heading claims nothing -->
	{@const unsure = !accepted && r.outcomes.some((o) => o.result === 'unknown')}
	{@const about = t('gd_res_' + r.kind) + (r.report ? ` · ${r.report}` : '')}
	{@const stayed = none ? [] : r.outcomes.filter((o) => o.result !== 'accepted' && o.result !== 'unsent')}
	<div class="banner grpres" id="grp-result-{r.id}" role="status" tabindex="-1" data-testid="unit-group-result">
		<div class="p2row">
			<b>{none ? t('gd_res_none') : unsure ? t('gd_res_unsure') : tp('gd_grp_done', accepted)}</b>
			<span class="dim">{about}</span>
			<button class="btn sm" style="margin-left:auto" onclick={() => closeResult(r.id)} aria-label={shownResults.length > 1 ? `${t('h1_close')} ${n + 1}: ${about}` : undefined}>{t('h1_close')}</button>
		</div>
		{#if r.broke}<div title={errRaw(r.broke)}>{t('gd_res_broke')}</div>{/if}
		{#if none}<div title={errRaw(none.error)}>{errText(none.error)}</div>{/if}
		{#if stayed.length}
			<div>{tp('gd_grp_stayed', stayed.length)}</div>
			<ul>
				{#each stayed as o (o.id)}
					<li title={o.error ? errRaw(o.error) : undefined}><b>{o.name}</b>: {o.result === 'refused' ? errText(o.error) : t(o.result === 'changed' && r.kind !== 'unit' ? 'gd_res_changed' : 'gd_grp_was_' + o.result)}</li>
				{/each}
			</ul>
		{/if}
		{#if unsent.length}
			<div>{tp(r.broke ? 'gd_res_rest' : r.kind === 'unit' ? 'gd_grp_unsent' : 'gd_res_unsent', unsent.length)}</div>
			<ul>{#each unsent as o (o.id)}<li><b>{o.name}</b></li>{/each}</ul>
		{/if}
	</div>
{/each}
{#if linkGone}<p class="note" role="status" data-testid="link-gone">{t('i2_link_gone')}</p>{/if}
{#if linkError}<div data-testid="link-error"><NotReady error={linkError} onretry={load} /></div>{/if}

{#if queue.error}
	<NotReady error={queue.error} onretry={load} />
{:else if queue.loading && !queue.data}
	<div class="empty">{t('loading')}</div>
{:else if !docId}
	<div class="card"><div class="empty">{items.length ? t('i2_no_doc_rows') : t('i2_queue_empty')} <a href="/documents">{t('i2_docs_link')}</a></div></div>
{:else}
	<div class="imp">
		<div>
			<div class="dochd">
				{#if docOptions.length > 1}
					<select class="p2in" style="max-width:220px;font-weight:600" aria-label={t('i2_doc')} value={docId} onchange={(e) => goto(`?doc=${(e.currentTarget as HTMLSelectElement).value}`)}>
						{#each docOptions as d (d.id)}<option value={d.id}>{docLabel(d)}</option>{/each}
					</select>
				{:else if doc.data}
					<b style="white-space:nowrap;overflow:hidden;text-overflow:ellipsis">{plain(doc.data.filename)}</b>
				{/if}
				{#if doc.data}
					<span class="dim num" style="font-size:12px;white-space:nowrap;flex:1 1 0;min-width:0;overflow:hidden;text-overflow:ellipsis">{[doc.data.provider_name, day(doc.data.collected_at), pinfo ? (pinfo.text_layer_ok ? t('i2_textlayer') : t('i2_ocr')) : null].filter(Boolean).join(' · ')}</span>
					{#if doc.data.pages_info.length}<button class="btn sm" style="margin-left:auto" onclick={() => (zoom = zoom >= 2 ? 1 : zoom + 0.5)} title={t('i2_zoom')} aria-label="{t('i2_zoom')} {zoom}×">{zoom}×</button>
					<span class="seg" role="group" aria-label={t('i2_page')}>
						{#each doc.data.pages_info as p (p.page_no)}
							<button class:on={p.page_no === pageNo} aria-pressed={p.page_no === pageNo} onclick={() => (pageNo = p.page_no)}>p{p.page_no}{#if flagged.includes(p.page_no)}{' '}<span aria-label={t('i2_flag_possible_injection')}>⚠</span>{/if}</button>
						{/each}
					</span>{/if}
				{/if}
			</div>
			{#if doc.error}
				<NotReady error={doc.error} onretry={reloadDoc} />
			{:else if doc.data && docFailed}
				<div class="empty">{t('i2_doc_failed')}</div>
			{:else if doc.data && docId && doc.data.id === docId && mixedGadgetbridge(doc.data.flags?.import)}
				<div class="empty">{t('i2_gadgetbridge_mixed')}</div>
			{:else if doc.data && docId && doc.data.id === docId && cgm}
				<div class="empty cgmdoc">
					<div>{tf('i2_doc_cgm', { vendor: vendorName(cgm.vendor) })}</div>
					{#if cgm.lines}<ul aria-label={t('i2_dt_cgm')}>{#each cgm.lines as l}<li>{cgmText(l)}</li>{/each}</ul>{/if}
				</div>
			{:else if doc.data && docId && doc.data.id === docId && shcDoc}
				<ShcDocument cards={shcDoc} queued={shcWaiting(doc.data)} photo={doc.data.mime.startsWith('image/') ? documentFileUrl(docId) : null} />
			{:else if doc.data && docId && doc.data.id === docId && shcWithheld(doc.data.flags)}
				<div class="empty">{t('shc_doc_withheld')}</div>
			{:else if doc.data && docId && doc.data.id === docId && isGenomeDocument(doc.data.doc_type)}
				<div class="empty"><DocumentFileLink id={docId} label={t('i2_open_doc')} filename={plain(doc.data.filename)} docType={doc.data.doc_type} profile={prof} class="btn sm" /></div>
			{:else if doc.data && pinfo && docId && doc.data.id === docId}
				<PageView documentId={docId} page={pageNo} width={pinfo.width_pt} height={pinfo.height_pt} {boxes} {selected} {zoom} onpick={pick} />
				{#if citedAt && !citedAt.bbox && citedAt.page === pageNo}<div class="note" role="status" style="margin-top:6px">{t('i2_cited_page_only')}</div>{/if}
			{:else if doc.data && docId && doc.data.id === docId && doc.data.mime.startsWith('image/')}
				<img class="scan" src={documentFileUrl(docId)} alt={tf('i2_scan_alt', { doc: plain(doc.data.filename) })} />
				<div class="note" style="margin-top:6px">{t('i2_no_pages_image')}</div>
			{:else if doc.data && docId && doc.data.id === docId && fitDoc}
				<FitResult lines={fitDoc} label={plain(doc.data.filename)} />
			{:else if doc.data && docId && doc.data.id === docId && exportDoc && doc.data.flags?.fitbit_takeout}
				<div class="empty cgmdoc">
					<div>{t('i2_ik_fitbit_takeout')}</div>
					<GarminResult summary={exportDoc} />
				</div>
			{:else if doc.data && docId && doc.data.id === docId && exportDoc}
				<GarminResult summary={exportDoc} />
			{:else if doc.data?.flags?.clinical_archive}
				<a class="btn sm" href={documentFileUrl(docId)}>{t('i2_open_doc')}</a>
			{:else if doc.data && !doc.data.pages_info.length}
				<div class="empty">{t('i2_no_pages')}</div>
			{:else}
				<div class="empty">{t('loading')}</div>
			{/if}
		</div>

		{#if canReviewArchive && doc.data?.id === docId && doc.data.status === 'active' && (doc.data.flags?.clinical_archive || doc.data.flags?.archive_source)}
			<div class="archive-panel">
				{#if dateOrder}<div class="card" style="padding:0">{@render dateQuestion(true)}</div>{/if}
				{#key docId}
					<ArchiveReview id={docId} name={plain(doc.data.filename)} person={documentProfile?.display_name ?? ''} answers={orderAnswers} ready={orderKnown && !!queue.data} waits={(key) => waiting.has(key)} onask={dateOrder ? toDateQuestion : undefined} ondone={(refused) => { if (refused) askedFor = refused; drafts.recheck(); load(); reloadDoc(); refreshReviewTotal(); }} />
				{/key}
				{#if scanNote}
					<div class="muted" style="font-size:11.5px" role="note">{t('i2_scanner_layer_' + scanNote)}</div>
				{/if}
				{#if docProposals.length}
					<div class="card" style="padding:0">{@render proposals()}</div>
				{/if}
			</div>
		{:else}
		<div class="card" style="padding:0;overflow:hidden;align-self:start">
			<div class="rowshd">
				<b style="white-space:nowrap">{t('i2_rows')}</b>
				{#if rows.length + amendedHere || (openCount != null && !notLoaded)}<span class="dim" style="font-size:12px;white-space:nowrap">{tf('i2_rows_need', { n: rows.length + amendedHere })}</span>{/if}
				<span class="rowacts">
					{#if paperlessUrl}<a class="btn sm" href={paperlessUrl} target="_blank" rel="noopener noreferrer">{t('fu_open_paperless')} ↗</a>{/if}
					{#if picked.length}<button class="btn sm ok" onclick={acceptPicked} disabled={busy || drafts.busy || !orderKnown || picked.some((i) => noAccept.includes(i.id))}>{tf('i2_accept_sel', { n: picked.length })}</button>{/if}
					<!-- A document with nothing left to decide offers neither: there is nothing to accept or withdraw here. -->
					{#if rows.length}
						<button class="btn sm" onclick={acceptReady} disabled={busy || drafts.busy || !bulkable || !orderKnown || noAccept.length > 0} title="{t('i2_bulk_d')} (≥ {fmtNum(THRESHOLD, 2)})">{tf('i2_bulk', { n: bulkable })}</button>
						<button class="btn sm no" onclick={() => (rejectingDoc = !rejectingDoc)} aria-expanded={rejectingDoc}>{t('i2_reject_doc')}</button>
					{/if}
				</span>
			</div>
			{#if onHold.length}<div class="note" role="note" style="margin:6px 12px" data-testid="unit-group-hold">{t('gd_grp_hold')}</div>{/if}
			{#if rejectingDoc && rows.length}
				<div class="rejdoc">
					<input autocomplete="off" class="p2in" bind:value={docReason} required placeholder={t('i2_reject_reason')} aria-label={t('i2_reject_reason')} />
					<ConfirmRow
						text={tf('i2_reject_doc_confirm', { name: docName(docId) || '—' })}
						confirmLabel={t('i2_reject_doc')}
						busy={busy || !docReason.trim()}
						onconfirm={rejectDoc}
						oncancel={() => (rejectingDoc = false)}
					/>
				</div>
			{/if}
			{#if near && docId}
				<div class="banner dupb" role="note" style="border-color:var(--line2);background:var(--raised)">
					<span class="muted" style="font-size:12px">{t('i2_dup')} {nearOf?.doc ? tf('fu_dup_doc', { doc: docLabel(nearOf.doc), date: day(nearOf.doc.collected_at) }) : t('fu_dup_unknown')} {tf('fu_dup_pages', { n: Number((near.payload as { pages?: number }).pages ?? 0) })}</span>
					<span class="p2row" style="margin-left:auto;gap:6px">
						{#if nearOf}<a class="btn sm" href="?doc={nearOf.id}">{t('fu_dup_compare')}</a>{/if}
						<button class="btn sm" disabled={busy} onclick={() => near && act(() => dismissReview(near.id, 'kept both'))}>{t('fu_dup_keep')}</button>
						{#if confirmDup}
							<button class="btn sm no" disabled={busy} onclick={() => act(async () => { const dup = near; confirmDup = false; await retractDocument(docId, `duplicate of ${nearOf?.id ?? 'an earlier document'}`); if (dup) await dismissReview(dup.id, 'duplicate retracted'); })}>{t('fu_dup_reject_yes')}</button>
							<button class="btn sm" onclick={() => (confirmDup = false)}>{t('i2_cancel')}</button>
						{:else}
							<button class="btn sm no" disabled={busy} onclick={() => (confirmDup = true)}>{t('fu_dup_reject')}</button>
						{/if}
					</span>
				</div>
				{#if confirmDup}<div class="note" style="margin:0 12px 8px">{t('fu_dup_reject_d')}</div>{/if}
			{/if}
			{#if duplicate}
				<div class="banner" style="margin:10px 12px;padding:7px 10px;border-color:var(--line2);background:var(--raised)">
					<span class="muted" style="font-size:12px">{t('i2_dup')} {duplicate.detail ?? ''}</span>
				</div>
			{/if}
			{@render dateQuestion()}
			{#if dayPick && docId}
				<div class="banner dorder dpick" role="group" aria-labelledby="dpick-title">
					<span style="font-size:12px"><b id="dpick-title" style="color:var(--watch)">{t('i2_dp_title')}</b>{#if dayOffer?.offered} · <span class="muted">{t('i2_dp_d')}</span>{/if}</span>
					<ul class="dprobs">
						{#each dayPick.problems as p (p)}<li>{t('i2_dp_' + p)}</li>{/each}
					</ul>
					<!-- Rows that also wait for something else are decided on their own row; the problems still show. -->
					{#if dayOffer?.offered}
						<span class="p2row" style="gap:6px">
							<label class="muted" style="font-size:12px" for="dpick-day">{t('i2_dp_day')}</label>
							<input
								id="dpick-day"
								class="p2in"
								type="date"
								max={todayUtc}
								value={dayValue}
								onfocus={() => (todayUtc = utcDay())}
								oninput={(e) => {
									todayUtc = utcDay();
									if (docId) pickedDay[docId] = e.currentTarget.value;
								}}
							/>
							<button
								class="btn sm ok"
								disabled={busy || drafts.busy || noAccept.length > 0 || !pickableDay(dayValue, todayUtc)}
								onclick={() => {
									const day = dayValue;
									const id = docId;
									todayUtc = utcDay();
									if (id && pickableDay(day, todayUtc)) acceptOnDay(id, day);
								}}>{dayOffer.n == null ? t('i2_dp_accept_doc') : tf('i2_dp_accept', { n: dayOffer.n })}</button
							>
						</span>
					{/if}
				</div>
			{/if}
			{#each docReasons as r (r)}
				<div class="banner" role="note" style="margin:10px 12px;padding:7px 10px;border-color:rgba(224,168,74,.5);background:var(--watch-bg)">
					<span style="font-size:12px"><b style="color:var(--watch)">{t('i2_reason_' + r)}</b> · <span class="muted">{t('i2_identity_hint')}</span></span>
				</div>
			{/each}
			{#key `${app.me?.user.id}:${prof?.slug}:${docId}`}
				<GroupedDecisions rows={items.filter((i) => i.document_id === docId)} threshold={THRESHOLD} dateWaits={(id) => waiting.has(id)} ready={orderKnown && openCount != null && loadedHere <= openCount} busy={busy || drafts.busy || stale.length > 0} {notLoaded} onhold={(ids) => (onHold = ids)} onaccept={acceptGroup} />
			{/key}
			<div class="xr h">
				{#if tickable.length}
					<input id="i2-select-all" type="checkbox" checked={allPicked} indeterminate={picked.length > 0 && !allPicked} onchange={(e) => pickAll(e.currentTarget.checked)} aria-label={t('i2_select_all')} title={t('i2_select_all')} />
					<label class="sa-l" for="i2-select-all" aria-hidden="true">{t('i2_select_all')}</label>
				{:else}<span></span>{/if}
				<span aria-hidden="true">{t('i2_h_name')}</span><span aria-hidden="true">{t('i2_h_loinc')}</span><span aria-hidden="true">{t('i2_h_value')}</span><span aria-hidden="true">{t('i2_h_conf')}</span><span aria-hidden="true" style="text-align:right">{t('i2_h_act')}</span></div>
			{#if tickable.length && notLoaded}<div class="note" role="note" style="margin:6px 12px">{tp('i2_sa_more', notLoaded, { n: fmtNum(notLoaded) })}</div>{/if}
			{#each rows as it (it.id)}
				<ReviewRow
					bind:this={rowOf[it.id]}
					item={it}
					threshold={THRESHOLD}
					selected={selected === it.id}
					noPick={stale.includes(it.id)}
					checked={!!checked[it.id]}
					oncheck={(on) => (checked[it.id] = on)}
					busy={busy || drafts.busy || stale.includes(it.id)}
					docName={docNameOf}
					{docReasons}
					ready={orderKnown || !rowDate(it.payload)}
					onHold={onHold.includes(it.id)}
					onask={dateOrder && waiting.has(it.id) ? toDateQuestion : undefined}
					onselect={() => pick(it.id)}
					onaccept={(edits, opened) =>
						rowAct(async () => {
							// the row leaves the list: say where its value went, unless another profile is on screen now
							if (await drafts.send(it, edits, opened)) notice = tf('i2_row_saved', { name: String((it.payload as { observation?: { printed_name?: string } }).observation?.printed_name ?? '') });
						})}
					onreject={(reason) => rowAct(() => rejectReview(it.id, reason))}
					ondiscard={() => rowAct(() => dismissReview(it.id, 'untrusted text'))}
					onalias={(b) => rowAct(async () => prof && addAlias({ profile: prof.slug, alias: String((it.payload as { observation?: { printed_name?: string } }).observation?.printed_name ?? ''), alias_group: b.alias_group, loinc: b.loinc, lang: i18n.lang }))}
				/>
			{:else}
				<!-- Until a count is known, nothing is said: the document can be missing from the list, and its own detail late or failed. -->
				{#if !docProposals.length && !amendedHere && (docFailed || cgm || openCount != null)}<div class="empty">{docFailed ? t('i2_doc_failed_rows') : cgm ? t('i2_doc_cgm_rows') : notLoaded ? tp('i2_doc_more', notLoaded, { n: fmtNum(notLoaded) }) : t('i2_doc_done')}</div>{/if}
			{/each}
			{@render proposals()}
			<div style="padding:10px 12px;display:flex;flex-direction:column;gap:6px">
				{#if agentCount}
					<div class="muted" style="font-size:11.5px"><span class="chip" style="color:var(--accent);border-color:rgba(60,186,221,.5)">{t('i2_agent_chip')}</span> {t('i2_agent_note')}</div>
				{/if}
				{#if scanNote}
					<div class="muted" style="font-size:11.5px" role="note">{t('i2_scanner_layer_' + scanNote)}</div>
				{/if}
				{#if untrusted}
					<div class="muted" style="font-size:11.5px" role="note">
						<span class="chip" style="color:var(--out);border-color:rgba(239,107,115,.5)" title={t('fu_untrusted_title')}>{t('fu_untrusted_chip')}</span>
						{flagged.length ? tf('i2_untrusted_note', { pages: flagged.join(', ') }) : t('i2_untrusted_doc')} <span class="mono">trust: untrusted_text</span>{t('i2_untrusted_note2')}
					</div>
				{/if}
			</div>
		</div>
		{/if}
	</div>
{/if}

{#if others.length}
	<div class="card" style="margin-top:12px;padding:8px 6px 2px">
		<h3 style="padding:0 8px">{t('i2_others')}<span class="r">{tf('i2_others_d', { n: others.reduce((n, l) => n + (l.rows?.length ?? 1), 0) })}</span></h3>
		<div class="tscroll">
		<table class="t stack others">
			<tbody>
				{#each others as line (line.item.id)}
					{@const it = line.item}
					{@const prows = proposalRows(it)}
					{@const change = mcpChange(it)}
					{@const log = it.kind === 'fhir_unmapped' ? reviewFields(it.payload) : null}
					{@const isTransfer = change?.draft.record_kind === 'inbox_import' || change?.draft.record_kind === 'wearable_derived_import'}
					{@const transferFormat = isTransfer && change?.draft.record_kind === 'wearable_derived_import' ? t('wd_file') : transferFormats[String(change?.draft.fields?.format ?? '')]}
					{@const transferFile = inspectingTransfer === it.id && transfer.data?.proposal_id === it.id && !transfer.error ? transfer.data : null}
					{@const hold = birthDateHold(it, i18n.lang)}
					{@const rdiff = rederiveDiff(it, i18n.lang)}
					{@const amended = amendedValue(it, fmtNum)}
					<tr class:agent={it.kind === 'agent_proposal' || !!change} id="oi-{it.id.slice(0, 8)}" data-row={it.id} tabindex={change || it.id === itemParam ? -1 : undefined}>
						<td class="kindcol" style="width:1%"><span class="chip" title={it.kind} style={it.kind === 'agent_proposal' ? 'color:var(--accent);border-color:rgba(60,186,221,.5)' : ''}>{t('i2_kind_' + it.kind)}</span></td>
						<td class="mtxt">
							{#if line.rows}
								<div>{tp('i2_doc_rows', line.rows.length, { doc: docNameOf(line.document_id) || '—' })}</div>
								<div class="dim" style="font-size:11.5px">{line.rows.map((r) => String((r.payload as { observation?: { printed_name?: string } }).observation?.printed_name ?? '')).filter(Boolean).join(' · ')}</div>
							{:else}
								<div>{it.kind === 'agent_proposal' ? '◆ ' : ''}{otherTitle(it)}</div>
								{#if (it.kind === 'fhir_unmapped' || it.kind === 'imaging_study') && it.reasons.length}<div style="font-size:11.5px;color:var(--watch)">{reasonsText(it)}</div>{/if}
								{#if heldVisitDetail(it)}<div style="font-size:11.5px;overflow-wrap:anywhere">{heldVisitDetail(it)}</div>{/if}
								{#if it.kind === 'imaging_study' && imagingAcceptable(it)}<div class="dim" style="font-size:11.5px">{t('i2_img_accept_d')}</div>{/if}
								{#if it.kind === 'fhir_unmapped_summary'}<div class="dim" style="font-size:11.5px">{t(unmappedKeys(unmappedSummary(it) ?? {}).note)}</div>{/if}
								{#if it.kind === 'family_proposal'}<div class="dim" style="font-size:11.5px">{t('i2_fp_d')}</div>{/if}
								{#if hold}<div style="font-size:11.5px">{tf(hold.confirmable ? 'i2_bd_d' : 'i2_bd_far_d', { export: hold.export, profile: hold.profile })}</div>{/if}
								{#if isFamilyKind(it.kind)}<SharedRelative item={it} {busy} onact={(fn) => act(fn)} />{/if}
								{#if syncGapMessage(it, i18n.lang)}<div style="font-size:11.5px">{syncGapMessage(it, i18n.lang)}</div>{/if}
								{#if prows}
									<ProposalRows rows={prows} {busy} documentId={it.document_id} onaccept={(edits) => act(() => acceptReview(it, edits))} onreject={() => act(() => rejectReview(it.id, 'rejected in review'))} />
								{:else if isTransfer}
									{#if transferFile}
										<p style="overflow-wrap:anywhere">{plain(transferFile.filename)}{transferFormat ? ` · ${transferFormat}` : ''} · {fileSize(transferFile.bytes)}</p>
										{#if transferFile.token_label}
											<p style="overflow-wrap:anywhere">{tf('i2_transfer_sender', { name: plain(transferFile.token_label) })}</p>
										{/if}
										{#if transferFile.daily}<DailyPreview preview={transferFile.daily} />{/if}
									{:else if inspectingTransfer === it.id && transfer.loading}
										<p role="status">{t('i2_transfer_loading')}</p>
									{:else if inspectingTransfer === it.id && transfer.error}
										<p role="status">{t('i2_transfer_failed')}</p>
									{/if}
								{:else if log}
									<dl class="mcp-change-fields">
										{#each log.fields as field (field.name)}
											<dt>{t(fieldKey(log.kind, field.name))}</dt>
											<dd>{reviewValue(log.kind, field.name, field.value)}</dd>
										{/each}
									</dl>
								{:else if amended}
									<dl class="mcp-change-fields">
										<dt>{t('wd_value')}</dt>
										<dd>
											{#if amended.before}<span class="dim">{t('i2_mc_before')} · {amended.before}{amended.beforeDay ? ` · ${day(amended.beforeDay)}` : ''}</span>{/if}
											{#if amended.corrected}<span class="dim">{t('i2_mc_corrected')}</span>{/if}
											<span>{amended.after || '—'}{amended.day ? ` · ${day(amended.day)}` : ''}</span>
										</dd>
										<!-- what else the accept replaces: only the fields that differ -->
										{#each earlierFields(it, fmtNum) as field (field.key)}
											<dt>{t(field.key)}</dt>
											<dd>
												<span class="dim">{t('i2_mc_before')} · {field.before || t(field.absent)}</span>
												<span>{field.after || t(field.absent)}</span>
											</dd>
										{/each}
									</dl>
								{:else if change}
									{@const logKind = kindUi(change.draft.record_kind)}
									{@const procedureTarget = change.draft.record_kind === 'procedure' && change.draft.target}
									{#if procedureTarget}
										<div class="dim">
											{t('i2_mc_target')} · {changeValue(change.previous_fields.text ?? procedureTarget.id)}
											{#if change.previous_fields.performed} · {changeValue(change.previous_fields.performed)}{/if}
										</div>
									{/if}
									{#if storedValuesUnknown(change)}<div class="dim" style="font-size:11.5px;color:var(--watch)">{t('i2_mc_stored_unknown')}</div>{/if}
									{#if change.draft.record_kind === 'wearable_derived_day'}
										<p>{changeValue(change.previous_fields.date)} · {t('wd_' + changeValue(change.previous_fields.metric))} · {t('wd_' + changeValue(change.previous_fields.statistic))} · {changeValue(change.previous_fields.unit)} · {t('wd_csv_row')} {changeValue(change.previous_fields.row)}</p>
										{#if dailySeriesLabel(change)}<p class="dim" style="overflow-wrap:anywhere">{t('wd_imported_source')} · {dailySeriesLabel(change)}</p>{/if}
									{/if}
									<dl class="mcp-change-fields">
										<!-- the fields the proposal names and the ones approval changes with them -->
										{#each changeRows(change) as row (row.field)}
											{#if !procedureTarget || change.draft.fields || (row.field !== 'text' && row.field !== 'performed')}
												<dt>{change.draft.record_kind === 'wearable_derived_day' ? t('wd_value') : logKind?.fields.some((f) => f.name === row.field) ? t(fieldKey(logKind.kind, row.field)) : kindWord('i2_mc_', row.field)}</dt>
												<dd>
													{#if row.hasBefore}
														<span class="dim">{t('i2_mc_before')} · {reviewValue(change.draft.record_kind, row.field, row.before)}</span>
													{/if}
													<span>{reviewValue(change.draft.record_kind, row.field, row.after)}</span>
												</dd>
											{/if}
										{/each}
									</dl>
									{#if change.draft.reason}<div class="dim">{t('i2_mc_reason')} · {change.draft.reason}</div>{/if}
									{#each change.checks as check (check.code)}
										<div class="dim">{kindWord('i2_mc_check_', check.code)}</div>
									{/each}
								{:else if otherText(it)}<pre class="p2untrusted" style="margin-top:4px">{otherText(it)}</pre>{/if}
								{#if clearsSchedule(it)}<div style="font-size:11.5px;color:var(--watch)">{t('i2_ag_clears_schedule')}</div>{/if}
								{#if it.kind === 'agent_proposal'}<AgentContext item={it} docName={docNameOf} />{:else if it.context_src_ids?.length}<div class="dim mono" style="font-size:10.5px">{t('i2_based_on')} {it.context_src_ids.join(', ')}</div>{/if}
							{/if}
						</td>
						<td class="dim"><span class="num" style="white-space:nowrap">{day(it.created_at)}</span></td>
						<td class="acts-cell" style="white-space:nowrap;text-align:right">
							{#if line.rows}
								<a class="btn sm" href="?doc={line.document_id}">{t('i2_open_doc')}</a>
							{:else if it.kind === 'pending_document' && prof}
								{#if it.document_id}<DocumentFileLink id={it.document_id} label={t('i2_open_doc')} docType={documentSummary(it.document_id)?.doc_type} filename={plain(documentSummary(it.document_id)?.filename) || undefined} profile={prof} class="btn sm" />{/if}
								{#if entering === it.id}
									<button class="btn sm pri" onclick={() => doneEntering(it)} disabled={busy || !enteredIds.length}>{t('me_done')}</button>
									<button class="btn sm" onclick={() => enter(null)} aria-expanded="true">{t('h1_close')}</button>
								{:else}
									<button class="btn sm pri" onclick={() => enter(it.id)} aria-expanded="false">{t('me_enter')}</button>
								{/if}
								<button class="btn sm no" onclick={() => (confirmDismiss = it.id)} disabled={busy}>{t('i2_dismiss')}</button>
							{:else if it.kind === 'fhir_unmapped_summary'}
								<!-- the pulled bundle, through the document route that checks this profile like the queue does -->
								{#if it.document_id}<DocumentFileLink id={it.document_id} label={t(unmappedKeys(unmappedSummary(it) ?? {}).open)} docType={documentSummary(it.document_id)?.doc_type} filename={plain(documentSummary(it.document_id)?.filename) || undefined} profile={prof} class="btn sm" />{/if}
								<button class="btn sm" onclick={() => act(() => dismissReview(it.id))} disabled={busy}>{t('i2_dismiss')}</button>
							{:else if isTransfer}
								<button class="btn sm" onclick={() => inspectTransfer(it.id)} aria-expanded={!!transferFile} disabled={busy || (inspectingTransfer === it.id && transfer.loading)}>{t('i2_transfer_details')}</button>
								{#if transferFile}
									<button class="btn sm ok" onclick={() => act(() => acceptReview(it))} disabled={busy}>{t('i2_accept')}</button>
								{/if}
								<button class="btn sm no" onclick={() => act(() => rejectReview(it.id, 'rejected in review'))} disabled={busy}>{t('i2_reject')}</button>
							{:else if heldFutureVisit(it)}
								<!-- a visit that took place cannot start on a future day: it can be kept as planned -->
								<button class="btn sm ok" onclick={() => act(() => acceptReview(it, { visit_status: 'planned' }))} disabled={busy}>{t('i2_visit_planned')}</button>
								<button class="btn sm no" onclick={() => act(() => rejectReview(it.id, 'rejected in review'))} disabled={busy}>{t('i2_reject')}</button>
							{:else if heldWithoutStatus(it)}
								<!-- the source did not say whether the visit took place: it is kept once a person says so -->
								<select class="p2in" style="max-width:220px" aria-label={t('i2_visit_status_pick')} bind:value={() => pickedStatus[it.id] ?? '', (v) => (pickedStatus[it.id] = v)} disabled={busy}>
									<option value="" disabled>{t('i2_visit_status_pick')}</option>
									{#each visitStatuses as [value, label] (value)}<option {value}>{t(label)}</option>{/each}
								</select>
								<button class="btn sm ok" onclick={() => act(() => acceptReview(it, { visit_status: pickedStatus[it.id] }))} disabled={busy || !pickedStatus[it.id]}>{t('i2_accept')}</button>
								<button class="btn sm no" onclick={() => act(() => rejectReview(it.id, 'rejected in review'))} disabled={busy}>{t('i2_reject')}</button>
							{:else if (it.kind === 'agent_proposal' && !prows) || it.kind === 'fhir_unmapped' || !!change}
								<button class="btn sm ok" onclick={() => act(() => acceptReview(it))} disabled={busy}>{t('i2_accept')}</button>
								<button class="btn sm no" onclick={() => act(() => rejectReview(it.id, 'rejected in review'))} disabled={busy}>{t('i2_reject')}</button>
							{:else if amended}
								<!-- a changed value waits for the date order of its report; rejected, it can be reopened -->
								{@const here = it.document_id === docId}
								{#if it.document_id && !here}<a class="btn sm" href={documentLink(it)}>{t('i2_open_doc')}</a>{/if}
								{#if it.document_id && (amendedAsks(it.payload, here && orderKnown ? waiting.has(it.id) : null) || (amended.takeOn === '' && here && orderKnown && !!dateOrder && otherOrderDates(doc.data?.flags)))}
									{#if here}<button class="btn sm ok" onclick={toDateQuestion} disabled={busy || !orderKnown}>{t('i2_accept')}</button>{/if}
								{:else if amended.takeOn === ''}
									<span class="dim">{t('i2_ar_no_day')}</span>
								{:else}
									<button class="btn sm ok" onclick={() => act(() => drafts.send(it, amended.takeOn ? { effective_at: `${amended.takeOn}T00:00:00+00:00` } : undefined), false, it)} disabled={busy || drafts.busy || (!!it.document_id && here && !orderKnown)}>{amended.takeOn ? tf('i2_ar_accept_on', { day: day(amended.takeOn) }) : t('i2_accept')}</button>
								{/if}
								<button class="btn sm no" onclick={() => act(() => rejectReview(it.id, 'rejected in review'))} disabled={busy || drafts.busy}>{t('i2_reject')}</button>
							{:else if it.kind === 'source_gap'}
								<a class="btn sm" href="/connections">{t('con_nav')}</a>
								<button class="btn sm" onclick={() => act(() => dismissReview(it.id))} disabled={busy}>{t('i2_dismiss')}</button>
							{:else if isFamilyKind(it.kind)}
								<!-- the item's own controls sit with its fields -->
							{:else if it.kind === 'family_proposal'}
								<button class="btn sm ok" onclick={() => act(() => acceptReview(it))} disabled={busy}>{t('i2_accept')}</button>
								<button class="btn sm" onclick={() => act(() => dismissReview(it.id))} disabled={busy}>{t('i2_dismiss')}</button>
							{:else if hold}
								<!-- an Apple Health export one day off the profile's birth date: kept and imported, or discarded; two or more days off: only discarded -->
								{#if hold.confirmable}<button class="btn sm ok" onclick={() => act(() => acceptReview(it, birthDateConfirmEdits(it)))} disabled={busy}>{t('i2_bd_yes')}</button>{/if}
								<button class="btn sm no" onclick={() => (confirmDiscard = it.id)} aria-expanded={confirmDiscard === it.id} disabled={busy}>{t('i2_bd_discard')}</button>
							{:else if it.kind === 'imaging_study'}
								<!-- a patient who is not the profile's, or one of several on the disc, can still be added; a UID that another record or patient holds cannot -->
								{#if imagingAcceptable(it)}<button class="btn sm ok" onclick={() => act(() => acceptReview(it))} disabled={busy}>{t('i2_accept')}</button>{/if}
								<button class="btn sm" onclick={() => act(() => dismissReview(it.id))} disabled={busy}>{t('i2_dismiss')}</button>
							{:else if rdiff}
								<button class="btn sm" onclick={() => (openDiff = openDiff === it.id ? null : it.id)} aria-expanded={openDiff === it.id}>{t(openDiff === it.id ? 'i2_rd_hide' : 'i2_rd_open')}</button>
								<button class="btn sm" onclick={() => act(() => dismissReview(it.id))} disabled={busy}>{t('i2_dismiss')}</button>
							{:else}
								<button class="btn sm" onclick={() => act(() => dismissReview(it.id))} disabled={busy}>{t('i2_dismiss')}</button>
							{/if}
						</td>
					</tr>
					{#if confirmDiscard === it.id && hold && it.document_id}
						{@const held = it.document_id}
						<tr class="sub" data-row-of={it.id}><td colspan="4">
							<!-- retracting the export closes its open items, this one with it -->
							<ConfirmRow text={t('i2_bd_discard_d')} confirmLabel={t('i2_bd_discard')} {busy} onconfirm={() => act(async () => { await retractDocument(held, 'Apple Health export discarded: its birth date differs from the profile'); confirmDiscard = null; })} oncancel={() => (confirmDiscard = null)} />
						</td></tr>
					{/if}
					{#if openDiff === it.id && rdiff}
						<tr class="sub" data-row-of={it.id}><td colspan="4">
							<div class="rdiff">
								{#each rdiff.groups as g (g.key)}
									<div class="rdiff-g">
										<div class="rdiff-doc dim">
											{#if g.document_name || (g.document_id && docName(g.document_id))}
												{plain(g.document_name || docName(g.document_id))}
											{:else if g.src}
												<span class="mono">{g.src}</span>
											{:else}
												{t('i2_rd_nodoc')}
											{/if}
										</div>
										{#each g.rows as r (r.id)}
											<div class="rdiff-r">
												<div class="rdiff-h">
													<b>{r.name}</b>
													{#if r.effective_at}<span class="dim num">{day(r.effective_at)}</span>{/if}
													{#if r.trendHref}<a class="btn sm" href={r.trendHref}>{t('i2_rd_trend')}</a>{/if}
												</div>
												<dl class="mcp-change-fields">
													{#each r.changes as c (c.field)}
														<dt>{kindWord('i2_rd_f_', c.field)}</dt>
														<dd>
															<span class="dim">{c.before ?? '—'}</span>
															{' → '}
															<span>{c.after ?? '—'}</span>
														</dd>
													{/each}
												</dl>
											</div>
										{/each}
									</div>
								{/each}
								{#each [{ heading: 'i2_rd_held_h', groups: rdiff.heldGroups }, { heading: 'i2_rd_specimen_h', groups: rdiff.specimenGroups }].filter((k) => k.groups.length) as kept (kept.heading)}
									<!-- kept rows: the stored value stands; a refused one was never applied, nor saved (#378) -->
									<div class="rdiff-held" data-held>
										<div style="font-size:11.5px;color:var(--watch)">{t(kept.heading)}</div>
										{#each kept.groups as g (g.key)}
											<div class="rdiff-g">
												<div class="rdiff-doc dim">
													{#if g.document_name || (g.document_id && docName(g.document_id))}
														{plain(g.document_name || docName(g.document_id))}
													{:else if g.src}
														<span class="mono">{g.src}</span>
													{:else}
														{t('i2_rd_nodoc')}
													{/if}
												</div>
												{#each g.rows as r (r.id)}
													<div class="rdiff-r">
														<div class="rdiff-h">
															<b>{r.name}</b>
															{#if r.effective_at}<span class="dim num">{day(r.effective_at)}</span>{/if}
															{#if r.trendHref}<a class="btn sm" href={r.trendHref}>{t('i2_rd_trend')}</a>{/if}
														</div>
														<dl class="mcp-change-fields">
																{#if kept.heading === 'i2_rd_specimen_h'}
																	<dt>{t('i2_rd_f_alias_group')}</dt>
																	<dd>{r.test ?? '—'}</dd>
																	<dt>{t('i2_rd_f_loinc')}</dt>
																	<dd>{r.loinc ?? '—'}</dd>
																{/if}
															{#each r.changes as c (c.field)}
																<dt>{kindWord('i2_rd_f_', c.field)}</dt>
																<dd>
																	<span>{t('i2_rd_kept')} · {c.before ?? '—'}</span>
																	{#if c.after !== null}<span class="dim">{t('i2_rd_refused')} · {c.after}</span>{/if}
																</dd>
															{/each}
														</dl>
													</div>
												{/each}
											</div>
										{/each}
									</div>
								{/each}
							</div>
						</td></tr>
					{/if}
					{#if confirmDismiss === it.id}
						<tr class="sub" data-row-of={it.id}><td colspan="4">
							<ConfirmRow text={t('i2_scan_dismiss_d')} confirmLabel={t('i2_dismiss')} {busy} onconfirm={() => act(async () => { await dismissReview(it.id); enter(null); })} oncancel={() => (confirmDismiss = null)} />
						</td></tr>
					{/if}
					{#if entering === it.id && prof}
						{@const summary = documentSummary(it.document_id)}
						{@const entryNote = scannerLayerNote(summary?.flags, doc.data && doc.data.id === it.document_id ? doc.data.pages_info : null)}
						<tr class="sub"><td colspan="4">
							<div class="entry">
								{#if it.document_id && summary && !isGenomeDocument(summary.doc_type)}<img class="scan" src={documentFileUrl(it.document_id)} alt={tf('i2_scan_alt', { doc: docName(it.document_id) || '—' })} />{/if}
								<div style="min-width:0">
									<div class="note" style="margin-bottom:6px">{t('i2_scan_d')}{#if enteredIds.length}{' '}<b class="p2ok">{tp('i2_scan_saved', enteredIds.length)}</b>{/if}</div>
									{#if entryNote}<div class="muted" style="font-size:11.5px;margin-bottom:6px" role="note">{t('i2_scanner_layer_' + entryNote)}</div>{/if}
									<ManualEntry
										profile={prof.slug}
										kinds={['observation', 'medication', 'immunization']}
										note={tf('me_from_doc', { doc: docName(it.document_id) || '—' })}
										date={(it.payload as { collected_at?: string | null }).collected_at?.slice(0, 10) ?? docOf(it.document_id)?.collected_at?.slice(0, 10) ?? ''}
										onsaved={(_k, id) => {
											if (id && !enteredIds.includes(id)) enteredIds = [...enteredIds, id];
										}}
										oncancel={() => enter(null)}
									/>
								</div>
							</div>
						</td></tr>
					{/if}
				{/each}
			</tbody>
		</table>
		</div>
	</div>
{/if}

<style>
	.mcp-change-fields { display: grid; grid-template-columns: fit-content(9rem) minmax(0, 1fr); gap: 3px 10px; margin: 6px 0; font-size: 0.9em; }
	.mcp-change-fields dt { color: var(--dim); }
	.mcp-change-fields dd { margin: 0; overflow-wrap: anywhere; }
	.mcp-change-fields dd span { display: block; white-space: pre-wrap; }
	.seg button {
		white-space: nowrap;
	}
	.cgmdoc ul {
		margin: 8px 0 0;
		padding: 0;
		list-style: none;
		overflow-wrap: anywhere;
	}
	tr.agent td {
		background: rgba(60, 186, 221, 0.05);
	}
	.imp {
		grid-template-columns: 430px minmax(0, 1fr);
		align-items: start;
	}
	.grpres {
		margin-bottom: 8px;
		padding: 7px 10px;
		display: flex;
		flex-direction: column;
		align-items: stretch;
		gap: 6px;
		font-size: 12px;
		border-color: var(--line2);
		background: var(--raised);
	}
	.grpres ul {
		margin: 0;
		padding-left: 18px;
	}
	.dochd {
		display: flex;
		gap: 8px;
		align-items: center;
		margin-bottom: 8px;
		flex-wrap: wrap;
	}
	.rowshd {
		display: flex;
		align-items: center;
		gap: 8px;
		padding: 10px 12px;
		border-bottom: 1px solid var(--line);
		flex-wrap: wrap;
	}
	.rowacts {
		margin-left: auto;
		display: flex;
		gap: 6px;
		flex-wrap: wrap;
		justify-content: flex-end;
	}
	.rejdoc {
		display: grid;
		gap: 6px;
		padding: 8px 12px;
		border-bottom: 1px solid var(--line);
	}
	.scan {
		display: block;
		max-width: 100%;
		max-height: 70vh;
		border: 1px solid var(--line);
		border-radius: 8px;
		background: #fff;
	}
	.entry {
		display: grid;
		grid-template-columns: minmax(0, 280px) minmax(0, 1fr);
		gap: 12px;
		align-items: start;
	}
	.entry .scan {
		max-height: 420px;
	}
	tr.sub td {
		background: var(--raised);
	}
	.dprobs {
		margin: 0;
		padding-left: 18px;
		font-size: 12px;
	}
	.dorder {
		margin: 10px 12px;
		padding: 7px 10px;
		flex-direction: column;
		align-items: stretch;
		gap: 6px;
		border-color: rgba(224, 168, 74, 0.5);
		background: var(--watch-bg);
	}
	.dotab {
		font-size: 12px;
		border-collapse: collapse;
	}
	.dotab th,
	.dotab td {
		padding: 2px 10px 2px 0;
		text-align: left;
		font-weight: normal;
	}
	.dotab thead th {
		color: var(--muted);
	}
	.dotab td.now {
		font-weight: 600;
	}
	.dupb {
		margin: 10px 12px;
		padding: 7px 10px;
		flex-wrap: wrap;
	}
	/* The tiles wrap onto more rows instead of running off the page; at 1440 the six still fit one row. */
	.inbox {
		flex-wrap: wrap;
	}
	.inbox .ib {
		flex: 1 1 170px;
		min-width: 0;
	}
	/* Title and count on the first line; the newest import under them, across the whole tile, so the word
	   under the count never takes the file name's room. The tiles of one row share a height, and the
	   newest-import lines sit at its bottom, so they line up when a long title wraps onto two lines. */
	.inbox .ib {
		display: grid;
		grid-template-columns: minmax(0, 1fr) auto;
		column-gap: 9px;
		row-gap: 1px;
		align-content: space-between;
	}
	.inbox .ibt {
		font-weight: 600;
		font-size: 12.5px;
		align-self: center;
	}
	.inbox .ibs {
		grid-column: 1 / -1;
		font-size: 11px;
		min-width: 0;
	}
	/* a file name gives way to the day, which a phone (no hover for the title) must still show */
	.inbox .ibs.job {
		display: flex;
		white-space: nowrap;
	}
	.inbox .ibs.job .nm {
		min-width: 0;
		overflow: hidden;
		text-overflow: ellipsis;
	}
	.inbox .ibs.job .dt {
		flex-shrink: 0;
	}
	/* a sentence (the agent channel, set up in Inbox) wraps onto a second line instead of losing its end */
	.inbox .ibs.wrap {
		white-space: normal;
		overflow-wrap: anywhere;
	}
	.inbox .ibw {
		grid-column: 1 / -1;
		font-size: 11px;
		color: var(--out);
	}
	.inbox .ib > .c {
		margin-left: 0;
		align-self: center;
	}
	.inbox .cnt {
		display: flex;
		flex-direction: column;
		align-items: flex-end;
		align-self: center;
		line-height: 1.15;
	}
	.inbox .cw {
		font-size: 10px;
		color: var(--dim);
		white-space: nowrap;
	}
	@media (max-width: 1100px) {
		.imp {
			grid-template-columns: minmax(0, 1fr);
		}
		/* Tablet: the text gets the width; the kind chip goes (the title line says it) and the buttons wrap. */
		.others td.kindcol {
			display: none;
		}
		.others td.acts-cell {
			white-space: normal !important;
			width: 30%;
		}
	}
	@media (max-width: 760px) {
		.entry {
			grid-template-columns: minmax(0, 1fr);
		}
		/* The raw kind chip column says nothing a person needs on a phone: the title line says it. */
		.others td.kindcol {
			display: none !important;
		}
		.others td.mtxt {
			display: block;
			width: 100%;
			margin: 0;
			color: var(--text);
			font-size: 12.5px;
			font-weight: 560;
		}
		/* A stacked row is one block: its buttons take the full width (right-aligned), and the agent
		   tint covers the whole row, not each stacked cell. */
		.others td.acts-cell {
			width: 100%;
		}
		tr.agent {
			background: rgba(60, 186, 221, 0.05);
		}
		tr.agent td {
			background: none;
		}
	}
	a.lnkt {
		color: inherit;
	}
	.archive-panel {
		display: grid;
		grid-template-columns: minmax(0, 1fr);
		gap: 12px;
		min-width: 0;
		overflow-wrap: anywhere;
	}
	.prop {
		padding: 8px 12px;
		border-top: 1px solid var(--line);
		background: rgba(60, 186, 221, 0.05);
	}
	a.lnkt:hover {
		border-color: var(--line2);
	}
	.rdiff {
		display: grid;
		gap: 10px;
		padding: 6px 4px;
	}
	.rdiff-g {
		display: grid;
		gap: 6px;
		padding-top: 6px;
		border-top: 1px solid var(--line);
	}
	.rdiff-g:first-child {
		padding-top: 0;
		border-top: 0;
	}
	.rdiff-doc {
		font-size: 11.5px;
		font-weight: 560;
	}
	.rdiff-r {
		display: grid;
		gap: 4px;
		padding-left: 8px;
	}
	.rdiff-h {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 8px;
		font-size: 12.5px;
	}
</style>
