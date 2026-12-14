// The only Node globals the e2e folder reads; it does not pull in @types/node for them.
declare const process: { env: Record<string, string | undefined> };
// The one Node call the e2e makes: psql inside the test Postgres container (connections, share links).
declare module 'node:child_process' {
	export function execFileSync(file: string, args: readonly string[], options: { encoding: 'utf8' }): string;
}

// The audit checks write the anchor file a backup would write, in the folder the config picks; the
// recovery code checks read the .txt file the browser downloaded.
declare module 'node:fs' {
	export function mkdirSync(path: string, options: { recursive: true; mode?: number }): string | undefined;
	export function writeFileSync(path: string, data: string, options?: { mode?: number }): void;
	export function readFileSync(path: string, encoding: 'utf8' | 'latin1'): string;
	export function readFileSync(path: string): Uint8Array;
}
declare module 'node:os' {
	export function tmpdir(): string;
}
// The CGM import checks upload the synthetic exports in the repository's fixtures/cgm folder.
declare module 'node:url' {
	export function fileURLToPath(url: URL): string;
}
// The GEDCOM, cycle and Apple Health checks create files in memory, including a legacy single-byte CSV.
declare module 'node:buffer' {
	export const Buffer: {
		alloc(size: number, fill: number): Uint8Array;
		from(text: string, encoding: 'utf8' | 'latin1'): Uint8Array;
		concat(parts: readonly Uint8Array[]): Uint8Array;
	};
}
// The imaging checks pick the fake Orthanc's password and the synthetic rows' ids and hashes.
declare module 'node:crypto' {
	export function randomBytes(size: number): { toString(encoding: 'hex'): string };
}
