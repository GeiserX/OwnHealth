// v1.0 the Connections screen (slice 55): the health list it reads (routes/inboxes.rs) and the
// connector routes it calls (routes/connectors.rs), and the add wizard's calls (slice 19).
import { del, get, post, put } from './core';
import type { ConnectionRow } from '#lib/logic/connections';
import type { BrandsFound, BrandsOpened, ConnectorProfiles, SavedClient, Uuid } from './types';

/** How a disconnect ended at the vendor; `revoke_page` is the vendor's own page when ours could not finish it, and always for Blue Button (Medicare lists the app until it is removed there). */
export type Revocation = 'revoked' | 'not_offered' | 'failed' | 'no_token';
export interface DisconnectOut {
	id: Uuid;
	revocation: Revocation;
	revoke_page: string | null;
}

/** Every source the person may see, with its health and the connection fields. */
export const listSourceHealth = () => get<ConnectionRow[]>('/inboxes/health');
/** Where to send the browser for a new grant on the same connection. */
export const reconnectConnector = (id: Uuid) => post<{ authorize_url: string }>(`/connectors/${id}/reconnect`);
/** Revoke at the vendor when it offers that, then delete the tokens and the cursor. */
export const disconnectConnector = (id: Uuid) => del<DisconnectOut>(`/connectors/${id}`);
/** List the visits that only a claim of this Blue Button connection shows as gaps, or stop. */
export const setClaimPrompts = (id: Uuid, on: boolean) => put<{ id: Uuid; claim_prompts: boolean }>(`/connectors/${id}/claim-prompts`, { on });
/** Hide a switched-off connection whose client was deleted. */
export const hideConnection = (id: Uuid) => post<{ id: Uuid }>(`/connectors/${id}/hide`);

/** The US connection wizard was opened: makes the household's directory source on the first call. */
export const openBrands = () => post<BrandsOpened>('/brands');
/** Searches the directory by facility name, of `vendor` only when given (the server picks it before
 * the limit); never makes the source. */
export const searchBrands = (q: string, limit?: number, vendor?: string) => get<BrandsFound>("/brands", { q, vendor, limit });

/** The vendor profiles the add wizard offers, and the redirect URI every vendor app registers. */
export const getConnectorProfiles = () => get<ConnectorProfiles>('/connectors/profiles');
/** The household's own vendor clients; never a secret. */
export const listConnectorClients = () => get<{ clients: SavedClient[] }>('/connectors/clients');
/** Save the household's client for one vendor (and server): the secret is sealed and never comes back. */
/** Save the household's client; `replaces` names the saved client a Replace overwrites (the server refuses when it is not the one for this server). */
export const saveConnectorClient = (body: { vendor: string; client_id: string; client_secret?: string; issuer?: string | null; replaces?: Uuid }) =>
	post<{ client: SavedClient; replaced: boolean }>('/connectors/clients', body);
/** Remove an unused client and its sealed secret. */
export const deleteConnectorClient = (id: Uuid) => del<{ id: Uuid }>(`/connectors/clients/${encodeURIComponent(id)}`);
/** Where to send the browser for the first grant of a new connection. */
export const launchConnector = (kind: string, body: { profile_id: Uuid; client_id: Uuid; issuer?: string; label?: string }) =>
	post<{ authorize_url: string }>(`/connectors/launch/${encodeURIComponent(kind)}`, body);
