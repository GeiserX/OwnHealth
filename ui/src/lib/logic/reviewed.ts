/** Snapshot JSON request fields before an asynchronous decision or authentication
 * challenge. Never retain a Svelte proxy, live selection or mutable nested value. */
export function reviewed<T extends { profile: string; target: string; fields: object }>(input: T): Readonly<T> {
	return JSON.parse(JSON.stringify(input), (_, value) =>
		value && typeof value === 'object' ? Object.freeze(value) : value
	);
}

export function belongsTo(row: { profile_id: string | null; id: string } | null, profile?: string, id?: string | null) {
	return !!profile && row?.profile_id === profile && row.id === id;
}
