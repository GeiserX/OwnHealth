// Endpoints the "manage" pages read (lane I owns this file): wearables, import & review, family, MCP & access.
// Backends: lane C (wearables.py, records.py), lane B (documents.py), lane G (tokens.py, audit.py, family.py),
// lane F (mcp_usage.py). Review and uploads are in core.ts.
import { del, get, p, post, put, request, requestBlob } from './core';
import type { Lang } from '../i18n/langs';
import type { Relationship } from '../logic/people';
import type {
	AuditChainOut,
	AuditIntegrityOut,
	AuditOut,
	AuditWhoOut,
	AuthState,
	DocumentDetail,
	DocumentSummary,
	DrugCheckView,
	GenomeEvents,
	GenomeView,
	Household,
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

/** `days`: the window the summary reads (7 to 366, the server's 90 when absent). */
export const getWearables = (profile: string, lang?: string, days?: number) =>
	get<WearablesSummary>(`${p(profile)}/wearables/summary`, { lang, days });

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
export type ManualObservationIn = { name: string; value: string; value_cmp?: '<' | '<=' | '>' | '>=' | null; unit?: string | null; ref_low?: string | number | null; ref_high?: string | number | null; ref_text?: string | null; effective_at: string; note?: string | null; loinc?: string | null; category?: string | null; value_code?: string | null };
export const addManualObservation = (profile: string, body: ManualObservationIn) =>
	post<{ id: Uuid; src: string; status: string }>(`${p(profile)}/manual-observations`, body);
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
/** The whole chain: the instance operator only (403 `operator_only` for anyone else). */
export const getAuditChain = () => get<AuditChainOut>('/audit/chain');
/** The household's own entries of the chain, for everyone else. */
export const getAuditIntegrity = () => get<AuditIntegrityOut>('/audit/integrity');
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
/** Needs a fresh step-up; `confirm` repeats the slug. */
export const deleteProfile = (slug: string) =>
	request<{ deleted: string; rows: number; blobs: number; blobs_pending: number; folders_pending: number; keyring_pending?: boolean }>('DELETE', p(slug), { query: { confirm: slug } });
/** Full export: FHIR R4 NDJSON plus the original files in one zip. Needs a fresh step-up. */
export const exportProfile = (slug: string) => requestBlob('POST', `${p(slug)}/export`, { fmt: 'zip' }, `ownhealth-${slug}.zip`);
/** The views of the printed doctor summary (data/summary/specialties.yaml), in their order; `ips` is the IPS export's printed twin. */
export const SUMMARY_SPECIALTIES = ['gp', 'cardiology', 'endocrinology', 'hematology', 'ips'] as const;
export type SummarySpecialty = (typeof SUMMARY_SPECIALTIES)[number];
/** The printed doctor summary (two A4 pages, a PDF). Needs a fresh step-up. */
export const printSummary = (slug: string, body: { lang: Lang; specialty: SummarySpecialty; include_sensitive: boolean }) =>
	requestBlob('POST', `${p(slug)}/summary.pdf`, body, `ownhealth-summary-${slug}.pdf`);
/** The International Patient Summary as a FHIR document Bundle (JSON), in the sheet's language. Needs a fresh step-up. */
export const exportIps = (slug: string, lang: Lang) => requestBlob('POST', `${p(slug)}/export`, { fmt: 'ips', lang }, `ownhealth-ips-${slug}.json`);
export const setLocks = (profile: string, locks: Scope[]) => put<{ ok: true }>(`${p(profile)}/locks`, { locks });

// ---- lane I-ui-2: genome, drug check, documents, review helpers, auth, settings ----

export const getGenomeView = (profile: string, lang?: string) => get<GenomeView>(`${p(profile)}/genome`, { lang });
export const getGenomeEvents = (profile: string) => get<GenomeEvents>(`${p(profile)}/genome/events`);
/** Needs a fresh step-up (withStepUp). */
export const setGenomeConsent = (profile: string, body: { ui?: boolean; agents?: boolean }) =>
	post<{ ui: boolean; agents: boolean }>(`${p(profile)}/genome/consent`, body);
export const lookupVariant = (profile: string, rsid: string) => get<Record<string, unknown>>(`${p(profile)}/genome/variant`, { rsid });

export const getDrugCheckView = (profile: string, drug: string, lang?: string) =>
	get<DrugCheckView>(`${p(profile)}/drug-check`, { drug, lang });

export const retractDocument = (id: Uuid, reason: string) => post<{ document_id: Uuid; status: 'retracted' }>(`/documents/${id}/retract`, { reason });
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
// Another household on this server (backend instance.rs, auth.rs): the operator's single-use links, and
// the page such a link opens (/join#code=), which founds a household of its own for the person who
// completes it. Only the instance operator reaches /instance; anyone else gets 403 `operator_only`.
export type HouseholdLink = { id: Uuid; display_name: string; created_at: string; expires_at: string };
export const listHouseholdLinks = () => get<{ enrollments: HouseholdLink[] }>('/instance/enrollments');
/** Needs a fresh step-up. */
export const makeHouseholdLink = (body: { display_name: string; locale: Lang }) =>
	post<{ id: Uuid; code: string; url: string; expires_in_days: number }>('/instance/enrollments', body);
export const cancelHouseholdLink = (id: Uuid) => del<{ ok: true }>(`/instance/enrollments/${id}`);
export type HostAccess = { private_network: boolean; local_files: boolean; drop_dir: string | null; imaging: boolean };
export type HostedHousehold = { id: Uuid; name: string; created_at: string; open_logins: number; yours: boolean; host_access: HostAccess };
export type InstanceOut = { hosts_households: boolean; inbox_dir_set: boolean; imaging_on: boolean; households: HostedHousehold[] };
export const getInstance = () => get<InstanceOut>('/instance');
/** Needs a fresh step-up. */
export const putHostAccess = (household: Uuid, body: HostAccess) =>
	put<{ household_id: Uuid; host_access: HostAccess }>(`/instance/households/${household}/host-access`, body);
/** Needs a fresh step-up: hands the operator role to another login of the operator's household. */
export const putOperator = (user_id: Uuid) => put<{ operator: Uuid }>('/instance/operator', { user_id });
export type HouseholdLinkInfo = {
	operator: string;
	display_name: string;
	locale: Lang;
	expires_at: string;
	passkeys_possible: boolean;
	password_allowed: boolean;
};
/** The code travels in the body, never in a URL a proxy could log. */
export const getHouseholdLink = (code: string) => post<HouseholdLinkInfo>('/auth/household-enroll/info', { code });
type Joined = { user_id: Uuid; profile: string; recovery_codes: string[]; login_name: string | null };
export const joinBegin = (code: string, body: Setup) => post<Json>('/auth/household-enroll/begin', { ...body, code });
export const joinFinish = (code: string, credential: Json, label?: string) =>
	post<Joined>('/auth/household-enroll/finish', { code, credential, label });
export const joinPassword = (code: string, body: Setup & { password: string }) =>
	post<Joined>('/auth/household-enroll/password', { ...body, code });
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
