# Health Auto Export

The iOS app Health Auto Export can push Apple Health data to a URL on a schedule. Point it at OwnHealth and steps, heart rate, sleep, weight and the rest arrive every 15 minutes, with no export file to upload.

## How it works

- The app posts JSON (export version 2) to `POST /api/ingest/health-auto-export` with the source's push token.
- Each push is stored as received, then mapped to wearable samples for the source's profile. The stored push is removed after 30 days; the samples it brought stay. A push that is not Health Auto Export JSON is refused, and its file is removed. Pushes re-send the last day every 15 minutes, so keeping every one would grow by gigabytes a year.
- Pushes overlap on purpose, and the hour still running at one push is sent again, larger, at the next. OwnHealth keeps one sample per profile, metric, source and time, and updates a bucket that grew. Seven days of 15-minute pushes give zero duplicate samples.
- All samples of one source are filed under that source, whatever device the app names (iPhone, Watch or both). The same bucket can arrive as iPhone at one push and as iPhone and Watch at the next, and it is still one sample. OwnHealth does not keep the Watch and the iPhone apart.
- Metrics OwnHealth does not chart yet (workouts, nutrition, symptoms) are skipped and named in the log, without values.

## You need

- Health Auto Export with its REST API automation (a paid feature of the app).
- An iPhone that can reach OwnHealth: on your LAN, or through Tailscale or another VPN on the phone. The app pushes only when iOS lets it run, which is more often with the phone unlocked and charging.

## 1. The source in OwnHealth

In OwnHealth, open **Inbox** and add a source of kind **Health Auto Export**. Pick the profile the data belongs to (one source per person and phone). Save, then create the push token. It starts with `oh_ing_`, is shown once, and works only for this source on this route.

## 2. The automation in the app

In Health Auto Export, add an automation of type **REST API**:

| Setting | Value |
|---|---|
| URL | `https://health.example.lan/api/ingest/health-auto-export` |
| Headers | `Authorization` = `Bearer oh_ing_...` |
| Export format | JSON |
| Export version | 2 |
| Data | Health Metrics (pick the ones you want) |
| Date range | a range that overlaps the last push, for example the last day |
| Sync cadence | every 15 minutes |

Menu names change between app versions. What matters is the URL, the header, JSON and version 2.

## 3. Check it

Run the automation once by hand from the app. The source in **Inbox** shows a successful run with how many samples were new and how many were already there. Run it again and the second run adds no new samples. The values appear under the profile's wearables.

If the push fails:

- `401`: the token is wrong, or the source is switched off.
- `403 wrong_inbox`: the token belongs to another kind of source.
- No run at all: the phone cannot reach the server, or iOS did not let the app run. Open the app to push now.

## When readings stop

The app can stop sending without any error. OwnHealth can tell you, if you ask it to. In **Connections**, under **Phone feeds**, set how long may pass without new readings. When it takes longer, one notice opens in the review queue of the profile. Only the people who manage the profile see it. The notice says since when nothing new arrived, and that the reason is not known. It closes by itself when new readings arrive.

- **The interval.** From 6 hours to 30 days, for each phone. 36 hours is a suggestion. Over the API it is `expected_hours` in the source's `config`, a whole number from 6 to 720. Without it, OwnHealth opens no notice and says nothing about the feed.
- **A phone that is already silent.** If no readings came for longer than the interval you set, its notice opens within a minute.
- **A push without new readings does not count.** An empty push, or one that repeats readings OwnHealth already has, is a successful run and brings nothing new.
- **A pause.** Switch the source off when you expect no readings. A source that is off opens no notice, and the interval starts again when you switch it on.
- **Days without readings stay empty.** They are never stored or shown as zero. With an interval set, the Wearables page and the `get_wearables` tool say since when no new readings arrived.

To be told outside OwnHealth, alert on the source's last successful sync: [Monitoring the inboxes](https://github.com/GeiserX/OwnHealth/blob/main/deploy/README.md#monitoring-the-inboxes). That alert reads the last successful push, so it does not see pushes that arrive empty.

## Notes

- One source per person. A shared iPad pushing two people's data cannot be split by OwnHealth.
- The original Apple Health export (`export.zip`) still works as an upload, for history older than what the app sends.
