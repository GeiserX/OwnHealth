// See https://svelte.dev/docs/kit/types#app.d.ts
declare global {
	namespace App {
		/** A top-bar search term handed to Documents or Genome; never in the address (#490). */
		interface PageState {
			q?: string;
		}
	}
	/** ui/package.json's version, set by vite.config.ts. */
	const __APP_VERSION__: string;
}

export {};
