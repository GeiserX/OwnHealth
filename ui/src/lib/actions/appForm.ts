// The one validation of every form in the app: <form use:appForm onsubmit={...}>.
// The browser's own bubbles ("Please fill out this field.") speak the browser's language, not the
// app's. This action checks the fields in the app's language instead; how is in ./formCheck.ts.
// A field can name its format with data-hint="<dict key>" (or a title, as the browser would use it).
// tests/forms.test.ts fails when a form in src/ does not use this action.
import type { Action } from 'svelte/action';
import { fmtNum, t } from '#lib/i18n/index.svelte';
import { attachFormCheck } from './formCheck';

export const appForm: Action<HTMLFormElement> = (form) => attachFormCheck(form, { t, num: (n) => fmtNum(n, 0) });
