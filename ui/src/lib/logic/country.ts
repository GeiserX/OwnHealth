// Countries for a person's profile: the ISO 3166-1 alpha-2 codes the server stores, named in the reader's
// language (Intl.DisplayNames), and the first guess for a new one from the browser's own region.

/** Every ISO 3166-1 alpha-2 code with a country or territory behind it. */
export const COUNTRY_CODES = [
	'AD', 'AE', 'AF', 'AG', 'AI', 'AL', 'AM', 'AO', 'AQ', 'AR', 'AS', 'AT', 'AU', 'AW', 'AX', 'AZ', 'BA', 'BB', 'BD', 'BE', 'BF', 'BG', 'BH', 'BI',
	'BJ', 'BL', 'BM', 'BN', 'BO', 'BQ', 'BR', 'BS', 'BT', 'BV', 'BW', 'BY', 'BZ', 'CA', 'CC', 'CD', 'CF', 'CG', 'CH', 'CI', 'CK', 'CL', 'CM', 'CN',
	'CO', 'CR', 'CU', 'CV', 'CW', 'CX', 'CY', 'CZ', 'DE', 'DJ', 'DK', 'DM', 'DO', 'DZ', 'EC', 'EE', 'EG', 'EH', 'ER', 'ES', 'ET', 'FI', 'FJ', 'FK',
	'FM', 'FO', 'FR', 'GA', 'GB', 'GD', 'GE', 'GF', 'GG', 'GH', 'GI', 'GL', 'GM', 'GN', 'GP', 'GQ', 'GR', 'GS', 'GT', 'GU', 'GW', 'GY', 'HK', 'HM',
	'HN', 'HR', 'HT', 'HU', 'ID', 'IE', 'IL', 'IM', 'IN', 'IO', 'IQ', 'IR', 'IS', 'IT', 'JE', 'JM', 'JO', 'JP', 'KE', 'KG', 'KH', 'KI', 'KM', 'KN',
	'KP', 'KR', 'KW', 'KY', 'KZ', 'LA', 'LB', 'LC', 'LI', 'LK', 'LR', 'LS', 'LT', 'LU', 'LV', 'LY', 'MA', 'MC', 'MD', 'ME', 'MF', 'MG', 'MH', 'MK',
	'ML', 'MM', 'MN', 'MO', 'MP', 'MQ', 'MR', 'MS', 'MT', 'MU', 'MV', 'MW', 'MX', 'MY', 'MZ', 'NA', 'NC', 'NE', 'NF', 'NG', 'NI', 'NL', 'NO', 'NP',
	'NR', 'NU', 'NZ', 'OM', 'PA', 'PE', 'PF', 'PG', 'PH', 'PK', 'PL', 'PM', 'PN', 'PR', 'PS', 'PT', 'PW', 'PY', 'QA', 'RE', 'RO', 'RS', 'RU', 'RW',
	'SA', 'SB', 'SC', 'SD', 'SE', 'SG', 'SH', 'SI', 'SJ', 'SK', 'SL', 'SM', 'SN', 'SO', 'SR', 'SS', 'ST', 'SV', 'SX', 'SY', 'SZ', 'TC', 'TD', 'TF',
	'TG', 'TH', 'TJ', 'TK', 'TL', 'TM', 'TN', 'TO', 'TR', 'TT', 'TV', 'TW', 'TZ', 'UA', 'UG', 'UM', 'US', 'UY', 'UZ', 'VA', 'VC', 'VE', 'VG', 'VI',
	'VN', 'VU', 'WF', 'WS', 'YE', 'YT', 'ZA', 'ZM', 'ZW'
] as const;

const KNOWN = new Set<string>(COUNTRY_CODES);

/**
 * The country of the first browser language that names a region ('en-US' gives 'US', 'pt-BR' gives 'BR'), or
 * '' when none does. A bare language ('en') says nothing about where a person lives, so it gives no guess.
 */
export function browserCountry(languages: readonly string[] | undefined): string {
	for (const tag of languages ?? []) {
		let region: string | undefined;
		try {
			region = new Intl.Locale(tag).region;
		} catch {
			continue;
		}
		if (region && KNOWN.has(region.toUpperCase())) return region.toUpperCase();
	}
	return '';
}

/** A country's name in a language ('ES' in English is 'Spain'); the code itself when there is none. */
export function countryName(code: string | null | undefined, locale: string): string {
	if (!code) return '';
	try {
		return new Intl.DisplayNames([locale], { type: 'region' }).of(code.toUpperCase()) ?? code;
	} catch {
		return code;
	}
}

/**
 * The picker's options, sorted by name in the reader's language. A stored code the list lacks (an older or
 * user-assigned one) stays as an option, so opening a form never changes a value nobody touched.
 */
export function countryOptions(locale: string, keep?: string | null): { code: string; name: string }[] {
	const codes: string[] = [...COUNTRY_CODES];
	const k = keep?.trim().toUpperCase();
	if (k && !KNOWN.has(k)) codes.push(k);
	const names = codes.map((code) => ({ code, name: countryName(code, locale) }));
	const collator = new Intl.Collator(locale);
	return names.sort((a, b) => collator.compare(a.name, b.name));
}
