// Endpoints the "manage" pages read (lane I owns this file): wearables, import & review, family, MCP & access.
// Backends: lane C (wearables.py, records.py), lane B (documents.py), lane G (tokens.py, audit.py, family.py),
// lane F (mcp_usage.py). Review and uploads are in core.ts.
import { del, get, p, post, put, request, requestBlob } from './core';
import type { Lang } from '../i18n/langs';
import type { Relationship } from '../logic/people';
import type {
	AuditChainOut,
	AuditOut,
	AuditWhoOut,
	AuthState,
	DocumentDetail,
	DocumentSummary,
	DrugCheckView,
	GenomeEvents,
	GenomeFiles,
	GenomeView,
	GenomeWithdrawn,
	Household,
	IsoDateTime,
	PasskeyOut,
	RecordOut,
	Role,
	SessionReportOut,
	Scope,
	TokenOut,
	TokenUsage,
	Uuid,
	WearablesSummary
} from './types';

/** `days`: the window the summary reads (7 to 366, the server's 90 when absent). `asOf`: its last day,
 * the reader's own calendar date (YYYY-MM-DD), so a day starts and ends where the person lives. */
export const getWearables = (profile: string, lang?: string, days?: number, asOf?: string) =>
	get<WearablesSummary>(`${p(profile)}/wearables/summary`, { lang, days, as_of: asOf });

/** `latest: 'fhir'`: only the documents a FHIR import read (a file or a connector pull), the newest stored first. */
export const listDocuments = (profile: string, q: { q?: string; type?: string; latest?: 'fhir'; limit?: number } = {}) =>
	get<{ items: DocumentSummary[] }>(`${p(profile)}/documents`, q);
export const getDocument = (id: Uuid) => get<DocumentDetail>(`/documents/${id}`);
const filePath = (id: Uuid) => `/documents/${id}/file`;
const pageImagePath = (id: Uuid, page: number) => `/documents/${id}/pages/${page}.png`;
export const pageImageUrl = (id: Uuid, page: number) => `/api${pageImagePath(id, page)}`;
export const documentFileUrl = (id: Uuid) => `/api${filePath(id)}`;
export const requestDocumentFile = (id: Uuid, filename: string) => requestBlob('GET', filePath(id), undefined, filename);
export const requestPageImage = (id: Uuid, page: number) => requestBlob('GET', pageImagePath(id, page), undefined, 'page.png');

/** `history` adds the superseded and retracted versions of every current record. */
export const listRecords = (profile: string, kind: RecordOut['kind'], history = false) =>
	get<{ items: RecordOut[] }>(`${p(profile)}/records/${kind}`, history ? { history: true } : undefined);

// Manual entry and corrections (backend api/records.py). A correction is a new version; the old one stays.
export type ManualObservationIn = { name: string; value: string; value_cmp?: '<' | '<=' | '>' | '>=' | null; unit?: string | null; ref_low?: string | number | null; ref_high?: string | number | null; ref_text?: string | null; effective_at: string; note?: string | null; loinc?: string | null; category?: string | null; value_code?: string | null; corrects?: Uuid; clear_range?: boolean; lab?: string | null; reason?: string };
export const addManualObservation = (profile: string, body: ManualObservationIn) =>
	post<{ id: Uuid; src: string; status: string; range_cleared?: boolean }>(`${p(profile)}/manual-observations`, body);
/** Withdraw a lab value (typed in error, or read wrongly): it turns retracted with the reason; nothing is deleted. */
export const retractObservation = (profile: string, id: Uuid, reason: string) =>
	post<{ id: Uuid; status: string; status_reason: string | null }>(`${p(profile)}/observations/${id}/retract`, { reason });
export const createRecord = (profile: string, kind: RecordOut['kind'], body: Record<string, unknown>) => post<RecordOut>(`${p(profile)}/records/${kind}`, body);
export const correctRecord = (profile: string, kind: RecordOut['kind'], id: Uuid, body: Record<string, unknown> & { reason: string }) =>
	post<RecordOut>(`${p(profile)}/records/${kind}/${id}/correct`, body);
export const retractRecord = (profile: string, kind: RecordOut['kind'], id: Uuid, reason: string) =>
	post<RecordOut>(`${p(profile)}/records/${kind}/${id}/retract`, { reason });
/** A photo of a medicine or supplement label (PNG, JPEG or WebP), stored as a document and linked to the record. */
export function addMedicationLabel(profile: string, id: Uuid, file: File, filename = file.name): Promise<{ medication_id: Uuid; document_id: Uuid }> {
	const form = new FormData();
	form.set('file', file, filename);
	return request('POST', `${p(profile)}/records/medication/${id}/label`, { body: form });
}

export const listTokens = () => get<{ items: TokenOut[] }>('/tokens');
export const createToken = (body: {
	label: string;
	scopes: Scope[];
	profiles: string[];
	default_profile?: string;
	days?: number;
	identity_mode?: TokenOut['identity_mode'];
	lang?: TokenOut['lang'];
	units?: TokenOut['units'];
}) => post<{ token: TokenOut; plaintext: string }>('/tokens', body);
export const revokeToken = (id: Uuid) => del<{ id: Uuid; revoked: true }>(`/tokens/${id}`);
export const getTokenUsage = (id: Uuid) => get<TokenUsage>(`/tokens/${id}/usage`);

export const listAudit = (q: { profile?: string; limit?: number; before?: number; via?: string } = {}) => get<{ items: AuditOut[] }>('/audit', q);
export const getAuditChain = () => get<AuditChainOut>('/audit/chain');
export const listAuditWho = (profile: string) => get<AuditWhoOut>('/audit/who', { profile });

export const getSessionReport = () => get<SessionReportOut>('/mcp/session-report');
export const setSessionReportConsent = (enabled: boolean) => put<{ enabled: boolean }>('/mcp/session-report/consent', { enabled });

export const getHousehold = () => get<Household>('/household');
// People (backend api/family.py): a profile without a login, an invite for a new login, deleting a profile.
export type RelativeIn = {
	display_name: string;
	role: 'guardian';
	relationship?: Relationship | null;
	birth_date?: string | null;
	sex_at_birth?: 'female' | 'male' | 'unknown' | null;
	country?: string | null;
	slug?: string | null;
};
export const addRelative = (body: RelativeIn) => post<{ id: Uuid; slug: string }>('/household/profiles', body);
// A profile's name, birth date, sex at birth and country: what a lab report is matched against. All four
// are replaced (null clears); the slug stays. Owner or guardian, fresh step-up; 409 `minor` when the date
// would lift the minor rule. `changed` lists the fields that moved (an empty list writes no audit row);
// correcting your own name renames your login and a household named after you too.
export type IdentityIn = { display_name: string; birth_date: string | null; sex_at_birth: 'female' | 'male' | 'unknown' | null; country: string | null };
export const putIdentity = (profile: string, body: IdentityIn) =>
	put<{ ok: true; slug: string; changed: (keyof IdentityIn | 'account_name' | 'household_name')[] }>(`${p(profile)}/identity`, body);
export const inviteMember = (body: { display_name: string; locale: Lang; claim_profile?: string | null }) =>
	post<{ user_id: Uuid; code: string; url: string; expires_in_days: number }>('/household/invites', body);
export const renameMember = (userId: Uuid, display_name: string) =>
	put<{ user_id: Uuid; display_name: string }>(`/household/members/${encodeURIComponent(userId)}`, { display_name });
export const removeMember = (userId: Uuid) =>
	request<{ user_id: Uuid; removed: boolean }>('DELETE', `/household/members/${encodeURIComponent(userId)}`);
/** Needs a fresh step-up; `confirm` repeats the slug. */
export const deleteProfile = (slug: string) =>
	request<{ deleted: string; rows: number; blobs: number; blobs_pending: number; folders_pending: number; keyring_pending?: boolean }>('DELETE', p(slug), { query: { confirm: slug } });
/** Full export: FHIR R4 NDJSON plus the original files in one zip. Needs a fresh step-up. */
export const exportProfile = (slug: string) => requestBlob('POST', `${p(slug)}/export`, { fmt: 'zip' }, `ownhealth-${slug}.zip`);
/** The views of the printed doctor summary (data/summary/specialties.yaml), in their order; `ips` is the IPS export's printed twin. */
export const SUMMARY_SPECIALTIES = ['gp', 'cardiology', 'endocrinology', 'hematology', 'ips'] as const;
export type SummarySpecialty = (typeof SUMMARY_SPECIALTIES)[number];
/** The printed doctor summary (two A4 pages, a PDF). Needs a fresh step-up. `print` is its reference for `checkSummary`. */
export async function printSummary(slug: string, body: { lang: Lang; specialty: SummarySpecialty; include_sensitive: boolean }) {
	const { blob, filename, headers } = await requestBlob('POST', `${p(slug)}/summary.pdf`, body, `ownhealth-summary-${slug}.pdf`);
	return { blob, filename, print: headers.get('x-ownhealth-summary') };
}
/** Whether a value on a summary this person made was corrected or withdrawn since. New records do not count. No step-up. */
export const checkSummary = (slug: string, print: string) =>
	get<{ may_be_outdated: boolean }>(`${p(slug)}/summary/${encodeURIComponent(print)}/check`);
/** The International Patient Summary as a FHIR document Bundle (JSON), in the sheet's language. Needs a fresh step-up. */
export const exportIps = (slug: string, lang: Lang) => requestBlob('POST', `${p(slug)}/export`, { fmt: 'ips', lang }, `ownhealth-ips-${slug}.json`);
export const setLocks = (profile: string, locks: Scope[]) => put<{ ok: true }>(`${p(profile)}/locks`, { locks });

// ---- lane I-ui-2: genome, drug check, documents, review helpers, auth, settings ----

export const getGenomeView = (profile: string, lang?: string) => get<GenomeView>(`${p(profile)}/genome`, { lang });
/** Where each genome dataset on file keeps its raw files. */
export const getGenomeFiles = (profile: string) => get<GenomeFiles>(`${p(profile)}/genome/files`);
export const getGenomeEvents = (profile: string) => get<GenomeEvents>(`${p(profile)}/genome/events`);
/** Needs a fresh step-up (withStepUp). */
export const setGenomeConsent = (profile: string, body: { ui?: boolean; agents?: boolean }) =>
	post<{ ui: boolean; agents: boolean }>(`${p(profile)}/genome/consent`, body);
export const lookupVariant = (profile: string, rsid: string) => get<Record<string, unknown>>(`${p(profile)}/genome/variant`, { rsid });
/** The findings withdrawn now, with their reasons; findings the gate withholds are only counted. */
export const getGenomeWithdrawn = (profile: string) => get<GenomeWithdrawn>(`${p(profile)}/genome/withdrawn`);
/** Withdraw one genome finding known to be wrong. It leaves the page, the drug check, the summary and MCP. */
export const withdrawGenomeFinding = (profile: string, factId: string, reason: string) =>
	post<{ fact_id: string; withdrawal_id: string; reason: string; withdrawn_at: IsoDateTime }>(`${p(profile)}/genome/findings/${encodeURIComponent(factId)}/withdraw`, { reason });
/** Restore a withdrawn finding. `withdrawalId` names the withdrawal reviewed; a newer one answers 409. */
export const restoreGenomeFinding = (profile: string, factId: string, withdrawalId: string) =>
	post<{ fact_id: string; withdrawal_id: string; restored_at: IsoDateTime }>(
		`${p(profile)}/genome/findings/${encodeURIComponent(factId)}/restore`,
		{ withdrawal_id: withdrawalId }
	);

/** The drug table's coded match for a medicine name typed by hand (404 drug_unknown when it has none). */
export const lookupDrug = (name: string) => get<{ name: string; code_system: string; code: string }>('/drugs/lookup', { name });
export const getDrugCheckView = (profile: string, drug: string, lang?: string) =>
	get<DrugCheckView>(`${p(profile)}/drug-check`, { drug, lang });

export const retractDocument = (id: Uuid, reason: string, acceptUnverifiedRecovery = false) =>
	post<{ document_id: Uuid; status: 'retracted' }>(`/documents/${id}/retract`, {
		reason,
		...(acceptUnverifiedRecovery ? { accept_unverified_recovery: true } : {})
	});
export const addAlias = (body: { profile: string; alias: string; alias_group: string; lang?: string; loinc?: string | null; unit?: string | null }) =>
	post<{ id: Uuid; alias_group: string; rederived: number }>('/aliases', body);

export const deleteGrant = (userId: Uuid, profile: string) =>
	request<{ ok: true }>('DELETE', '/grants', { query: { user_id: userId, profile } });
export const putGrant = (body: { user_id: Uuid; profile: string; role: Role; categories?: Scope[] | null; expires_at?: string | null }) => put<{ ok: true }>('/grants', body);
export const putLocks = (profile: string, locks: Scope[]) => put<{ ok: true; locks: Scope[] }>(`${p(profile)}/locks`, { locks });
export const putSensitive = (profile: string, body: { ui?: boolean; agents?: boolean }) =>
	put<{ ok: true; ui: boolean; agents: boolean }>(`${p(profile)}/sensitive`, body);

// auth (lane G, api/auth.py). WebAuthn options and credentials travel as JSON (base64url).
type Json = Record<string, unknown>;
type Setup = { household_name?: string; display_name: string; locale: Lang; birth_date?: string | null; sex_at_birth?: string | null; country?: string | null };
export const getAuthState = () => get<AuthState>('/auth/state');
// Enrolment from an invite link (/enroll?code=).
export type InviteInfo = { display_name: string; household: string; claims_profile: boolean; passkeys_possible: boolean; password_allowed: boolean; oidc: boolean };
export const getInvite = (code: string) => get<InviteInfo>(`/auth/invite/${encodeURIComponent(code)}`);
export const enrollBegin = (code: string) => post<Json>('/auth/enroll/begin', { code });
export const enrollFinish = (code: string, credential: Json, label?: string) =>
	post<{ user_id: Uuid; recovery_codes: string[] }>('/auth/enroll/finish', { code, credential, label });
export const enrollPassword = (code: string, password: string) =>
	post<{ user_id: Uuid; recovery_codes: string[] }>('/auth/enroll/password', { code, password });
export const setupBegin = (body: Setup) => post<Json>('/auth/setup/begin', body);
export const setupFinish = (credential: Json, label?: string) =>
	post<{ user_id: Uuid; profile: string; recovery_codes: string[] }>('/auth/setup/finish', { credential, label });
export const setupPassword = (body: Setup & { password: string }) =>
	post<{ user_id: Uuid; profile: string; recovery_codes: string[] }>('/auth/setup/password', body);
export const loginBegin = () => post<Json>('/auth/login/begin');
export const loginFinish = (credential: Json) => post<{ user_id: Uuid }>('/auth/login/finish', { credential });
export const recoveryLogin = (code: string) => post<{ user_id: Uuid; recovery_codes_left: number }>('/auth/recovery', { code });
export const passwordLogin = (name: string, password: string) => post<{ user_id: Uuid }>('/auth/password/login', { name, password });
export const logout = () => post<{ ok: true }>('/auth/logout');
export const stepUpBegin = () => post<{ method: 'passkey' | 'password' | 'oidc'; options?: Json; url?: string }>('/auth/step-up/begin');
export const stepUpFinish = (body: { credential?: Json; password?: string }) => post<{ ok: true; valid_seconds: number }>('/auth/step-up/finish', body);
export const listPasskeys = () => get<{ items: PasskeyOut[] }>('/auth/passkeys');
export const addPasskeyBegin = () => post<Json>('/auth/passkeys/begin');
export const addPasskeyFinish = (credential: Json, label?: string) => post<{ items: PasskeyOut[] }>('/auth/passkeys/finish', { credential, label });
export const removePasskey = (id: string) => del<{ ok: true }>(`/auth/passkeys/${encodeURIComponent(id)}`);
export const newRecoveryCodes = () => post<{ recovery_codes: string[] }>('/auth/recovery-codes');
