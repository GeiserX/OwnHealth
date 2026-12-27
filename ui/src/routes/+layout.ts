// Single-page app: everything renders in the browser; FastAPI serves index.html for every route.
import { langReady } from '#lib/i18n/index.svelte';

export const ssr = false;
export const prerender = false;

// The strings of the reader's language come before the first screen.
export const load = () => langReady;
