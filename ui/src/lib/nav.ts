// The ten screens of the mockup, in its order, with its icons, plus the v0.2 Inbox. Paths are the real app's routes.
// The menu draws them in sections (NAV_GROUPS), so a new person finds Import & review right under the dashboard.
export type NavGroup = 'home' | 'data' | 'records' | 'care' | 'share';

export interface NavItem {
	path: string;
	key: string; // i18n key of the label
	group: NavGroup; // the menu section it sits in
	mockup: string; // hash in docs/mockup/index.html
	icon: string; // SVG inner markup from the mockup
	countFromReview?: boolean;
	/** Shown only to someone who may share at least one profile (owner or guardian). */
	sharers?: boolean;
}

export const NAV: NavItem[] = [
	{ path: '/', key: 'nav_dash', group: 'home', mockup: 'dashboard', icon: '<path d="M3 13h8V3H3zM13 21h8V11h-8zM3 21h8v-6H3zM13 3v6h8V3z"/>' },
	// 0.4.0: the printed doctor summary (not one of the ten mockup screens; mockup #doctor-summary)
	{ path: '/summary', key: 'sum_nav', group: 'share', mockup: 'doctor-summary', icon: '<path d="M6 3h9l3 3v15H6z"/><path d="M9 10h6M9 14h6M9 18h4"/>' },
	// v1.0: SMART Health Links the owner or a guardian sends to a doctor (not a mockup screen; a link
	// carries what #doctor-summary prints). /share is the inbound share target, so this is /links.
	{
		path: '/links',
		key: 'shl_nav',
		group: 'share',
		mockup: 'doctor-summary',
		icon: '<path d="M10 14a4 4 0 0 0 5.66 0l3-3a4 4 0 0 0-5.66-5.66l-1 1"/><path d="M14 10a4 4 0 0 0-5.66 0l-3 3a4 4 0 0 0 5.66 5.66l1-1"/>',
		sharers: true
	},
	{ path: '/biomarkers', key: 'nav_bio', group: 'records', mockup: 'biomarker', icon: '<path d="M3 3v18h18"/><path d="m7 15 4-5 3 3 5-6"/>' },
	{ path: '/timeline', key: 'nav_tl', group: 'records', mockup: 'timeline', icon: '<path d="M12 3v18M7 7h5M12 12h5M7 17h5"/>' },
	{
		path: '/genome',
		key: 'nav_gen',
		group: 'records',
		mockup: 'genome',
		icon: '<path d="M7 3c0 6 10 6 10 12s-10 6-10 6M17 3c0 6-10 6-10 12"/><path d="M8 7h8M8 17h8"/>'
	},
	{
		path: '/drug-check',
		key: 'med_nav', // the Medications screen; the route and the mockup hash keep the drug-check name
		group: 'care',
		mockup: 'drug-check',
		icon: '<rect x="3" y="9" width="18" height="7" rx="3.5" transform="rotate(-35 12 12.5)"/><path d="m9 9 5 6"/>'
	},
	{
		path: '/care-plans',
		key: 'cp_nav',
		group: 'care',
		mockup: 'care-plans',
		icon: '<rect x="3" y="5" width="18" height="16" rx="2"/><path d="M7 3v4m10-4v4M3 10h18m-9 3v5m-2.5-2.5h5"/>'
	},
	// Health log: doses taken or skipped, and the other records a person logs over time (not a mockup screen; it sits beside Care plans).
	{
		path: '/health-log',
		key: 'hl_nav',
		group: 'care',
		mockup: 'care-plans',
		icon: '<path d="M4 5h16v15H4z"/><path d="M8 3v4m8-4v4M8 12h3m-3 4h8"/><circle cx="16" cy="12" r="1.5"/>'
	},
	// Notes: the current state, the profile narrative and visit preparation (not a mockup screen; it sits beside Care plans).
	{
		path: '/notes',
		key: 'notes_nav',
		group: 'care',
		mockup: 'care-plans',
		icon: '<path d="M6 3h9l3 3v15H6z"/><path d="M9 9h6M9 13h6M9 17h3"/><path d="m14 17 4-4"/>'
	},
	// Cycle history: logged days and stored periods, private (read:records + read:sensitive); not a mockup screen.
	{
		path: '/cycle',
		key: 'cy_nav',
		group: 'records',
		mockup: 'timeline',
		icon: '<circle cx="12" cy="12" r="8"/><path d="M12 4a8 8 0 0 1 0 16"/>'
	},
	// 0.4.0: screenings, vaccines and lab gaps (not one of the ten mockup screens; mockup #due)
	{
		path: '/due',
		key: 'due_nav',
		group: 'care',
		mockup: 'due',
		icon: '<rect x="5" y="4" width="14" height="17" rx="2"/><path d="M9 4h6v3H9zM9 13l2 2 4-4"/>'
	},
	{
		path: '/wearables',
		key: 'nav_wear',
		group: 'records',
		mockup: 'wearables',
		icon: '<rect x="7" y="6" width="10" height="12" rx="3"/><path d="M9 6V3h6v3M9 18v3h6v-3"/>'
	},
	{ path: '/imaging', key: 'nav_img', group: 'records', mockup: 'imaging', icon: '<rect x="3" y="4" width="18" height="16" rx="2"/><circle cx="12" cy="12" r="4"/>' },
	{
		path: '/import-review',
		key: 'nav_imp',
		group: 'data',
		mockup: 'import-review',
		icon: '<path d="M12 3v12M7 10l5 5 5-5"/><path d="M4 17v3h16v-3"/>',
		countFromReview: true
	},
	// v0.2: the inbox registry and the quarantine (not a mockup screen; its tiles sit on #import-review).
	{
		path: '/inbox',
		key: 'fu_inbox',
		group: 'data',
		mockup: 'import-review',
		icon: '<path d="M4 13h4l2 3h4l2-3h4"/><path d="M5 5h14l1 8v6H4v-6z"/>'
	},
	// v1.0: health records and devices that sign in at their vendor (not a mockup screen; it sits beside the Inbox).
	{
		path: '/connections',
		key: 'con_nav',
		group: 'data',
		mockup: 'import-review',
		icon: '<path d="M9 15 15 9"/><path d="M11 6.5 13 4.5a4 4 0 0 1 6.5 6.5L17.5 13M13 17.5 11 19.5A4 4 0 0 1 4.5 13L6.5 11"/>'
	},
	{
		path: '/family',
		key: 'nav_fam',
		group: 'share',
		mockup: 'family',
		icon: '<circle cx="8" cy="8" r="3"/><circle cx="17" cy="9" r="2.5"/><path d="M3 20c0-3 2.5-5 5-5s5 2 5 5M13 20c0-2.5 1.8-4 4-4s4 1.5 4 4"/>'
	},
	{ path: '/mcp-access', key: 'nav_mcp', group: 'share', mockup: 'mcp-access', icon: '<rect x="4" y="11" width="16" height="10" rx="2"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/>' }
];

/** The menu's sections, in order. The first has no heading: the dashboard stands alone at the top. */
export const NAV_GROUPS: { id: NavGroup; key?: string }[] = [
	{ id: 'home' },
	{ id: 'data', key: 'ng_data' },
	{ id: 'records', key: 'ng_records' },
	{ id: 'care', key: 'ng_care' },
	{ id: 'share', key: 'ng_share' }
];

/** The given views split into the menu's sections, in NAV order within each; empty sections drop out. */
export const navGroups = (items: NavItem[]) =>
	NAV_GROUPS.map((g) => ({ ...g, items: items.filter((n) => n.group === g.id) })).filter((g) => g.items.length > 0);

/** The views menu of a person: Share links only when they may share at least one profile. */
export const navFor = (sharer: boolean): NavItem[] => NAV.filter((n) => !n.sharers || sharer);
