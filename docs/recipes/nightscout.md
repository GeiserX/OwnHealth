# Nightscout

If your continuous glucose monitor (CGM) feeds a Nightscout site, OwnHealth can pull the readings and keep a 14-day CGM summary: mean glucose, glucose management indicator (GMI), time in ranges and sensor wear. FreeStyle Libre readers that reach Nightscout through nightscout-connect (LibreLinkUp) arrive the same way.

## How it works

- Every 5 minutes OwnHealth asks your Nightscout site for readings newer than the last one it has, with a read-only token.
- It speaks the v1 API (`/api/v1/entries/sgv.json`) or the v3 API (`/api/v3/entries`, after exchanging the token for a short-lived JWT).
- Readings become CGM samples under LOINC 99504-3. Values below 39 mg/dL are sensor status codes, not readings, and are dropped, as Nightscout's own reports drop them.
- The first run goes back a number of days (the backfill) and later runs carry on from the newest reading.
- Errors name the HTTP status, never the URL, because the URL carries the token.

## The summary

`GET /api/profiles/<profile>/cgm/summary?days=14` and the profile's wearables page show:

| Measure | Code |
|---|---|
| Mean glucose | LOINC 97507-8 |
| GMI | from the mean, as the international consensus defines it |
| Time in ranges: very low (under 54 mg/dL), low (54 to 69), in range (70 to 180), high (181 to 250), very high (over 250) | panel LOINC 106793-3 |
| Sensor wear | percent of expected readings present |
| `readings` | how many readings with a number the figures count |
| `outside_range` | how many Low and High marks of the same days the figures leave out |

A summary counts as valid only over 14 days with at least 70% sensor wear, per the international time-in-range consensus. Otherwise OwnHealth says why (`no_readings`, `short_window`, `insufficient_wear`) instead of giving numbers. These are numbers about your data, not a diagnosis.

### Low and High marks

A LibreView or Dexcom Clarity export writes a reading outside the sensor's range as `Low` or `High`, with no number. OwnHealth keeps the mark and its time, and gives it no number. No figure counts it: the mean, GMI and every percentage use the readings with a number only, and sensor wear counts the time of a mark as time without a reading. So a window with many `Low` marks shows less time under range than there was. `outside_range` says how many marks were left out:

- `below` and `above`: the marks under and over the sensor's range. When two files hold the same mark of one sensor, it counts once.
- `exports_not_counted`: the files that were imported before OwnHealth kept marks and may hold some for these days. While there are any, `below` and `above` are the least there are, and a count of none is given as `null` (not known), never as 0. Upload the same file again and its marks are counted.

Nightscout sends no such marks, so these counts cover the CSV exports only.

## You need

- A Nightscout site (any recent version) that OwnHealth can reach.
- OwnHealth with `OWNHEALTH_SECRETS_KEY` set. OwnHealth seals the Nightscout token with it.

## 1. A read-only token in Nightscout

In Nightscout, open **Admin Tools**, add a subject (for example `ownhealth`) with the role `readable`, and copy its access token (it looks like `ownhealth-1a2b3c4d5e6f7a8b`). A readable token cannot change your Nightscout data.

## 2. The source in OwnHealth

Each connection keeps the profile and address it started with. To change either, switch off the old connection and add another. It will start its own history and backfill. If readings went to the wrong profile, review the affected dates there. Switching off a connection leaves its previous readings in place.

In OwnHealth, open **Inbox**, add a source of kind **Nightscout** and fill in:

| Field | Example | Notes |
|---|---|---|
| Profile | Lucía | Whose readings these are |
| Nightscout URL | `https://lucia-ns.example.com` | The site's base address |
| Token | the readable token | Stored encrypted, never shown again |
| Allow a private address | off | Turn it on only for a site on your LAN. With it off the site must be `https://`: the token is never sent over plain http to a public address |

Two settings have no field in the form and keep their defaults unless you set them in the source's `config` with `PATCH /api/inboxes/<id>`: `api` (`v1` by default, `v3` also works) and `backfill_days`, how far back the first run reads (90 by default). A PATCH replaces the whole `config`, so send `base_url` and `allow_private` with them. Saving the source later in **Inbox** keeps both.

## 3. Check it

**Sync now** on the source runs one pull. The run shows how many readings were new. The CGM summary appears on the profile once there is data. Compare it with Nightscout's own **Reports**, **Distribution** for the same 14 days. Time in range should match within one percentage point.

If the pull fails, the source's last error says why: `401` or `403` means the token is wrong or lacks the readable role. A refused private address means the URL is on your LAN and the source does not allow that.

## Notes

- One source per person and site.
- OwnHealth only reads. It never writes treatments, profiles or notes back to Nightscout.
- To be told when readings stop arriving, see [Monitoring the inboxes](https://github.com/GeiserX/OwnHealth/blob/main/deploy/README.md#monitoring-the-inboxes).
