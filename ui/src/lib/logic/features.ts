// Optional features of the install (server: ownhealth-core features.rs, sent in GET /api/me). A page
// reads them before it offers a form or a file picker, so a feature that is off says so first, with
// the settings that turn it on, instead of failing after the person filled the form.

export const FEATURES = ['sharing', 'imaging', 'ocr', 'inbox_folder', 'wearables'] as const;
export type Feature = (typeof FEATURES)[number];

/** What /api/me says of one feature: on or off, and the `.env` settings that turn it on. */
export interface FeatureState {
	on: boolean;
	settings: string[];
}
export type Features = Partial<Record<Feature, FeatureState>>;

const DEPLOY = 'https://github.com/GeiserX/OwnHealth/blob/main/deploy/README.md';

/** Where the setup steps of each feature are. */
export const FEATURE_DOCS: Record<Feature, string> = {
	sharing: `${DEPLOY}#sharing-a-summary`,
	imaging: 'https://github.com/GeiserX/OwnHealth/blob/main/docs/quickstart.md#optional-features',
	ocr: `${DEPLOY}#inboxes-and-ocr`,
	inbox_folder: `${DEPLOY}#inboxes-and-ocr`,
	wearables: `${DEPLOY}#wearables`
};

/**
 * Whether a feature is on. Only an explicit `on: false` turns it off: while /me is loading, or from
 * an older server that sends no list, nothing is blocked and the route answers as before.
 */
export function featureOn(features: Features | null | undefined, f: Feature): boolean {
	return features?.[f]?.on !== false;
}

/** The id of the FeatureOff note of a feature, which the controls it turns off point at. */
export function featureOffId(f: Feature): string {
	return `feat-off-${f}`;
}

/**
 * The attributes of a control a feature turns off: `aria-describedby` points at the FeatureOff note,
 * so a screen reader reads why, and `title` shows the note's title on hover. Nothing while it is on.
 */
export function offAttrs(on: boolean, f: Feature, title: string): { 'aria-describedby'?: string; title?: string } {
	return on ? {} : { 'aria-describedby': featureOffId(f), title };
}

/** The settings to show for a feature that is off: the server's list. */
export function featureSettings(features: Features | null | undefined, f: Feature): string[] {
	return features?.[f]?.settings ?? [];
}
