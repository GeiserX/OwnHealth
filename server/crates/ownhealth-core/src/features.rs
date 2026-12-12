//! The optional features of an install: on or off, and the settings that turn each one on.
//!
//! One list for every place that asks. The routes refuse a feature that is off with [`Feature::on`],
//! and `GET /api/me` sends [`report`], so a page shows that a feature is off before a person fills a
//! form or picks a file, and names the settings that turn it on.

use serde_json::{Map, Value, json};

use crate::config::Settings;

/// A feature whose server settings may leave it off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feature {
    /// SMART Health Links and the online emergency card: `OWNHEALTH_SHARE_URL`.
    Sharing,
    /// DICOM import and the OHIF viewer: Orthanc (the `imaging` Compose profile).
    Imaging,
    /// Reading scans and photos with the local OCR engine (the `ocr` Compose profile).
    Ocr,
    /// The watched folder inbox: `OWNHEALTH_INBOX_DIR`.
    InboxFolder,
    /// Oura, Whoop, Polar and Withings through the Open Wearables sidecar (the `wearables` profile).
    /// Compose also needs the profile or the explicit CLI override. See [`Settings::ow_on`].
    Wearables,
}

impl Feature {
    pub const ALL: [Feature; 5] = [
        Feature::Sharing,
        Feature::Imaging,
        Feature::Ocr,
        Feature::InboxFolder,
        Feature::Wearables,
    ];

    /// The key in [`report`] and in the UI.
    pub fn key(self) -> &'static str {
        match self {
            Feature::Sharing => "sharing",
            Feature::Imaging => "imaging",
            Feature::Ocr => "ocr",
            Feature::InboxFolder => "inbox_folder",
            Feature::Wearables => "wearables",
        }
    }

    /// Whether the settings turn the feature on.
    pub fn on(self, settings: &Settings) -> bool {
        match self {
            Feature::Sharing => settings.share_url.is_some(),
            Feature::Imaging => settings.orthanc.is_some(),
            Feature::Ocr => settings.ocr,
            Feature::InboxFolder => settings.inbox_dir.is_some(),
            Feature::Wearables => settings.ow_on,
        }
    }

    /// The settings (in `.env`) that turn the feature on.
    pub fn settings(self) -> &'static [&'static str] {
        match self {
            Feature::Sharing => &["OWNHEALTH_SHARE_URL"],
            Feature::Imaging => &[
                "COMPOSE_PROFILES=imaging",
                "OWNHEALTH_ORTHANC_URL",
                "OWNHEALTH_ORTHANC_PASSWORD",
            ],
            Feature::Ocr => &["COMPOSE_PROFILES=ocr", "OWNHEALTH_OCR=1"],
            Feature::InboxFolder => &["OWNHEALTH_INBOX_DIR"],
            // Compose supplies the URL. A standalone server needs it explicitly.
            Feature::Wearables => &["COMPOSE_PROFILES=wearables", "openwearables.env", "OWNHEALTH_OW_URL"],
        }
    }
}

/// `{"<key>": {"on": bool, "settings": [...]}}` for every feature, as `GET /api/me` sends it.
pub fn report(settings: &Settings) -> Value {
    let mut out = Map::new();
    for f in Feature::ALL {
        out.insert(f.key().into(), json!({"on": f.on(settings), "settings": f.settings()}));
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_follows_the_settings() {
        let off = Settings {
            share_url: None,
            ocr: false,
            ..Settings::default()
        };
        let r = report(&off);
        assert_eq!(r["sharing"], json!({"on": false, "settings": ["OWNHEALTH_SHARE_URL"]}));
        assert_eq!(r["ocr"]["on"], json!(false));
        let on = Settings {
            share_url: Some("https://share.example".into()),
            ocr: true,
            ..Settings::default()
        };
        let r = report(&on);
        assert_eq!(r["sharing"]["on"], json!(true));
        assert_eq!(r["ocr"]["on"], json!(true));
        let keys: Vec<&str> = r
            .as_object()
            .map(|o| o.keys().map(String::as_str).collect())
            .unwrap_or_default();
        assert_eq!(keys.len(), Feature::ALL.len());
    }

    /// The default Compose URL alone must not turn wearables on.
    #[test]
    fn wearables_are_off_on_a_compose_install_without_the_profile() {
        use std::collections::HashMap;
        let compose = |profiles: &str| -> HashMap<String, String> {
            [
                ("OWNHEALTH_OW_URL", "http://ow-app:8000"),
                ("OWNHEALTH_OW_COMPOSE_FALLBACK", "http://localhost:8080"),
                ("COMPOSE_PROFILES", profiles),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
        };
        let on = |env: &HashMap<String, String>| {
            let s = Settings::from(env).expect("settings");
            report(&s)["wearables"]["on"].clone()
        };
        for profiles in ["", "ocr", "imaging,ocr"] {
            assert_eq!(on(&compose(profiles)), json!(false), "{profiles:?}");
        }
        for profiles in ["wearables", "ocr, wearables", "*"] {
            assert_eq!(on(&compose(profiles)), json!(true), "{profiles:?}");
        }
        // outside Compose, the URL alone turns them on; without it they are off
        let mut bare = compose("");
        bare.remove("OWNHEALTH_OW_COMPOSE_FALLBACK");
        assert_eq!(on(&bare), json!(true));
        bare.remove("OWNHEALTH_OW_URL");
        assert_eq!(on(&bare), json!(false));
    }

    #[test]
    fn wearables_guidance_covers_compose_and_standalone() {
        assert_eq!(
            report(&Settings::default())["wearables"]["settings"],
            json!(["COMPOSE_PROFILES=wearables", "openwearables.env", "OWNHEALTH_OW_URL"])
        );
    }
}
