import { get, p, post } from './core';

export type DailyKey = { metric: string; statistic: string; unit: string };
export type DailyRange = DailyKey & { first_day: string; last_day: string };
export type DailyMethod = {
	method_key: string;
	method_version: string;
	config_digest: string | null;
	timezone: string;
	boundary: 'day' | 'night';
};
export type DailyPoint = {
	date: string;
	value: number | null;
	coverage: number | null;
	sample_count: number | null;
	starts_at: string;
	ends_at: string;
	row: number;
};
export type DailyPreview = {
	checksum: string;
	columns: string[];
	days: (DailyKey & DailyPoint)[];
	series: DailyKey[];
	missing: number;
	source: string;
	providers: string[];
	method: DailyMethod;
	sensitive: boolean;
};
export type DailySeries = DailyMethod & {
	id: string;
	document_id: string;
	source: string;
	providers: string[];
	series: DailyRange[];
};
export type Comparison = {
	items: DailyPoint[];
	device: Pick<DailyPoint, 'date' | 'value'>[];
};

const path = (slug: string) => `${p(slug)}/wearables/derived`;
export const listDailySeries = (slug: string) => get<DailySeries[]>(path(slug));
export const compareDaily = (slug: string, id: string, query: { metric: string; statistic: string; from: string; to: string; device: number | null; device_metric?: string }) =>
	get<Comparison>(`${path(slug)}/${id}`, query);

export const previewDaily = (slug: string, filename: string, csv: string) =>
	post<DailyPreview>(`${path(slug)}/preview`, { filename, csv });
export const importDaily = (slug: string, filename: string, csv: string, checksum: string) =>
	post<{ id: string }>(`${path(slug)}/import`, { filename, csv, checksum });

export const SAMPLE_CSV = [
	'date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive',
	'2026-03-28,hrv_rmssd,median,42,ms,Sample phone,apple_health,rmssd,1,null,Europe/Madrid,night,0.8,12,false',
	'2026-03-29,hrv_rmssd,median,null,ms,Sample phone,apple_health,rmssd,1,null,Europe/Madrid,night,null,null,false',
	''
].join('\n');
