// Which words a person reads for an error. The server answers in English with a stable code; the UI shows
// its own sentence for the code or for a common cause, and falls back to the server's message.
// errText() in components/pages1/util.svelte.ts wraps this with t(); this file stays pure for the tests.

// Common causes, matched on the message after its 'XxxError: ' prefix. Order matters: first match wins.
const PATTERNS: [RegExp, string][] = [
	// a pedigree save whose parent link another writer changed meanwhile (logic/pedigree.ts saveMemberAndParentLink)
	[/^Parent link changed concurrently/i, 'err_parent_link_changed'],
	[/^pdf_password:/i, 'ir_pdf_password'],
	[/^Detach the documents in a separate request, then make this relative shared\.$/, 'err_family_promotion_separate_detach'],
	[/^A relative from an imported file stays on this profile and cannot be shared\. It can be added again as a new shared relative\.$/, 'err_family_promotion_imported'],
	// a C-CDA file the import refused (slice 20): saved as UTF-16, a body with no coded sections, then
	// broken, too large, a DOCTYPE or too deep. Before the connection patterns: the parser's
	// message can name a tag such as 'certificate'
	[/^not a readable C-CDA document: the file is saved as UTF-16/i, 'err_ccda_utf16'],
	[/^not a readable C-CDA document: the body is a nonXMLBody/i, 'err_ccda_unstructured'],
	[/^not a readable C-CDA document: the file carries more than \d+ different security labels/i, 'err_ccda_too_many_labels'],
	[/^not a readable C-CDA document: the file's records would carry more than \d+ security labels in all/i, 'err_ccda_too_many_label_copies'],
	[/^not a readable C-CDA document/i, 'err_ccda_unreadable'],
	// Apple Health refusals, also before the connection patterns: the two-exports message names member
	// paths and the birth-date one the profile's slug, either of which can hold 'certificate' or 'tls'
	[/the zip holds \d+ Apple Health exports/i, 'err_apple_two_exports'],
	[/the export's birth date does not match profile/i, 'err_apple_wrong_profile'],
	[/connection refused/i, 'err_refused'],
	[/error sending request|failed to connect|connection (timed out|reset)|operation timed out/i, 'err_unreachable'],
	[/failed to lookup address|nodename nor servname|name or service not known|dns error/i, 'err_dns'],
	[/\btls\b|certificate|handshake/i, 'err_tls'],
	[/wrong name or password/i, 'err_login'],
	[/^wrong password/i, 'err_stepup_pw'],
	[/unknown or used recovery code/i, 'err_recovery'],
	[/authenticat(e|ion) failed|login (was )?rejected|invalid credentials|\bLOGIN\b.*\bNO\b/i, 'err_auth_rejected'],
	[/already on the list for another profile/i, 'err_sender_other'],
	[/already on the list/i, 'err_sender_dup'],
	[/already reads this folder/i, 'err_folder_overlap'],
	[/not a PDF, image/i, 'err_unsupported_file'],
	[/^garmin_zip_unreadable$/i, 'err_garmin_zip_unreadable'],
	[/ZIP could not be read/i, 'err_zip_unreadable'],
	[/ZIP holds too many files to import/i, 'err_zip_too_many'],
	[/^garmin_zip_limit$/i, 'err_garmin_zip_limit'],
	[/^strava_zip_unreadable$/i, 'err_strava_zip_unreadable'],
	[/^strava_zip_limit$/i, 'err_strava_zip_limit'],
	[/^not a readable LibreView or Dexcom Clarity export/i, 'err_cgm_unreadable'],
	[/^the export holds more than \d+ readings/i, 'err_cgm_too_many'],
	[/^the export is larger than \d+ MB/i, 'err_cgm_too_large'],
	[/^the export names more than \d+ sensors/i, 'err_cgm_too_many_sensors'],
	[/^this file is already stored on this profile as another kind of document/i, 'err_cgm_other_type'],
	[/^this file was read in the time zone .*, which this database does not know/i, 'err_cgm_zone_unknown'],
	[/^not a decimal|^the value is not a number/i, 'err_decimal'],
	[/^the value is not read as a number/i, 'err_obs_value'],
	[/^reference low is not lower/i, 'err_ref_order'],
	[/^reference range could not be understood/i, 'err_ref_text'],
	[/^loinc and alias_group cannot be changed here:/i, 'err_review_analyte_derived'],
	[/^loinc cannot be changed here:/i, 'err_review_loinc_derived'],
	[/^alias_group cannot be changed here:/i, 'err_review_alias_group_derived'],
	[/^the date is in the future/i, 'err_future_date'],
	// a relative's condition that starts later in life than the relative has lived (core family.rs)
	[/^conditions: onset_age \d+ is above the relative's age/i, 'err_onset_after_age'],
	[/^the birth date is in the future/i, 'err_birth_future'],
	[/^the birth date is before 1900/i, 'err_birth_old'],
	[/^the country is two letters/i, 'err_country'],
	[/^failed to fetch$|networkerror|load failed/i, 'err_no_connection'],
	[/source is switched off/i, 'err_switched_off'],
	[/demo never reads the inbox folder/i, 'err_demo_folder'],
	// a FIT activity file the import refused (slice 29)
	// a profile delete's retry that gave up (ownhealth-auth household.rs unlink_job)
	[/^\d+ files, folders or keyring entries could not be removed yet/i, 'err_delete_cleanup'],
	[/^not a readable FIT file: it is cut short/i, 'err_fit_cut'],
	[/^not a readable FIT file/i, 'err_fit_damaged'],
	[/^the FIT file holds no activity/i, 'err_fit_empty'],
	[/^the FIT file is larger than/i, 'err_fit_too_big'],
	// an import that waits for the monthly split of the wearable samples (server partition job, slice 65)
	[/^some samples are dated on or after the day the wearable samples are being split by month/i, 'err_wearable_split_wait'],
	// an import that found a report held by another change (ownhealth-core jobs.rs, BusyError)
	[/^another change holds a document that this import needs/i, 'err_import_busy'],
	// the same a day later: the run counts as a failed attempt (BusyWaitError)
	[/^another change still holds a document that this import needs/i, 'err_import_busy_over']
];

// The browser's WebAuthn refusals (a DOMException name), which it words in its own language.
const BROWSER: Record<string, string> = {
	SecurityError: 'wa_security',
	NotAllowedError: 'wa_not_allowed',
	InvalidStateError: 'wa_invalid_state',
	AbortError: 'wa_abort'
};

/** Our code for a browser error name ('SecurityError' → 'wa_security'), or null. */
export function browserErrorCode(name: string): string | null {
	return BROWSER[name] ?? null;
}

/** The message without a leading exception name ('ImapError: connect: …' → 'connect: …'). */
export function stripErrorName(message: string): string {
	return message.replace(/^\s*\w*(Error|Exception):\s*/, '');
}

/** The prefix name of a message ('PasswordError'), or null. */
export function errorName(message: string): string | null {
	const m = /^\s*(\w*(?:Error|Exception)):/.exec(message);
	return m ? m[1] : null;
}

/**
 * The dict key that says this error in plain words, or null to show the server's own message.
 * `has` tells whether a key exists in the dict.
 */
// Raw genome data is refused with the same code as any unknown file, but the person needs to hear what to
// run instead, so these messages win over the code.
const BEFORE_CODE: [RegExp, string][] = [
	[/OwnHealth does not analyse raw genome data/i, 'err_genome_raw'],
	[/a VCF that is not bgzipped/i, 'err_genome_raw'],
	[/a VCF or index on its own/i, 'err_genome_vcf_alone'],
];

export function errKey(code: string | null | undefined, message: string, has: (k: string) => boolean): string | null {
	for (const [re, key] of BEFORE_CODE) if (re.test(message) && has(key)) return key;
	if (code && has('err_' + code)) return 'err_' + code;
	if (errorName(message) === 'PasswordError') return 'err_pdf_password';
	const m = stripErrorName(message);
	if (m.startsWith('fitbit_takeout_') && has('err_' + m)) return 'err_' + m;
	for (const [re, key] of PATTERNS) if (re.test(m) && has(key)) return key;
	return null;
}

/** The type names the server puts before the error of a job about space (ownhealth-core jobs.rs). */
const STORAGE_JOB: Record<string, 'again' | 'over'> = { StorageFullError: 'again', StorageWaitError: 'over' };

/** A disk of the server without enough space. */
export interface StorageFull {
	disk: 'documents' | 'temporary' | 'database' | 'server';
	/** What happens next: a job runs `again` by itself, its wait is `over`, or a refused request changed `nothing`. */
	then: 'again' | 'over' | 'nothing';
}

/** The names of the server's disks (ownhealth-core storage.rs `Volume`). */
const DISKS: [string, StorageFull['disk']][] = [
	['document storage', 'documents'],
	['temporary files', 'temporary'],
	['the database', 'database'],
	['server storage', 'server']
];

/** The full disk an error is about, by the type name of a job's error or the code of an answer, or null. */
export function storageFull(message: string, code?: string | null): StorageFull | null {
	const then = STORAGE_JOB[errorName(message) ?? ''] ?? (code === 'storage_full' ? 'nothing' : null);
	// only the name right after these words: a mailbox adds the name of its folder, which can be any text
	const [, named = ''] = message.split('not enough free space for ');
	const disk = DISKS.find(([name]) => named.startsWith(name));
	return then && disk ? { disk: disk[1], then } : null;
}

/**
 * The code and message of a validation answer, `{"detail": [{"loc": [...], "msg": "..."}]}`: the last
 * part of the place that failed, then what is wrong ('password: String should have at least 12 characters').
 */
export function validationDetail(detail: unknown[]): { code: string; message: string } {
	const last = detail[detail.length - 1] as { loc?: unknown[]; msg?: string } | undefined;
	const loc = Array.isArray(last?.loc) ? last.loc.filter((x) => x !== 'body') : [];
	const field = loc.length ? String(loc[loc.length - 1]) : '';
	const msg = last?.msg ?? 'invalid';
	return { code: 'invalid', message: field ? `${field}: ${msg}` : msg };
}
