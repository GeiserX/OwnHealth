// See https://svelte.dev/docs/kit/types#app.d.ts
declare global {
	namespace App {
		/** A health term handed to a page; never in the address (#490). */
		interface PageState {
			/** the top-bar term for Documents, Genome or Biomarkers */
			q?: string;
			/** the drug the drug check is asked about */
			drug?: string;
		}
	}
	/** ui/package.json's version, set by vite.config.ts. */
	const __APP_VERSION__: string;
}

export {};
