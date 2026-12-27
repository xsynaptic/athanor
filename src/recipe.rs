use std::collections::BTreeMap;
use std::io;

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::output::hex;
use crate::policy::{self, Recipe, STREAM_BITRATES_KBPS};

const RECIPE_HEX: usize = 8;

#[derive(Serialize)]
struct Inputs<'settings, Settings> {
    name: &'static str,
    settings: &'settings Settings,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Recipes {
    base: String,
    waveform: String,
    fingerprint: String,
    flac: String,
    aiff: String,
    mp3: String,
    stream: BTreeMap<u32, String>,
}

pub(crate) fn current() -> io::Result<Recipes> {
    let compiled = policy::DEFAULT;
    let mut stream = BTreeMap::new();
    for bitrate in STREAM_BITRATES_KBPS {
        if let Some(settings) = policy::stream(bitrate) {
            stream.insert(bitrate, of(&settings)?);
        }
    }
    Ok(Recipes {
        base: of(&compiled.base)?,
        waveform: of(&compiled.waveform)?,
        fingerprint: of(&compiled.fingerprint)?,
        flac: of(&compiled.derive.flac)?,
        aiff: of(&compiled.derive.aiff)?,
        mp3: of(&compiled.derive.mp3)?,
        stream,
    })
}

// Keys sorted by hand, since a dependency enabling serde_json's `preserve_order` would otherwise move every recipe
pub(crate) fn of<Settings: Recipe>(settings: &Settings) -> io::Result<String> {
    let inputs = serde_json::to_value(Inputs {
        name: Settings::NAME,
        settings,
    })?;
    let mut text = String::new();
    canonical(&inputs, &mut text);
    let mut digest = hex(&Sha256::digest(text.as_bytes()));
    digest.truncate(RECIPE_HEX);
    Ok(digest)
}

fn canonical(value: &Value, text: &mut String) {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(key, _)| *key);
            text.push('{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    text.push(',');
                }
                text.push_str(&Value::String(key.clone()).to_string());
                text.push(':');
                canonical(item, text);
            }
            text.push('}');
        }
        Value::Array(items) => {
            text.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    text.push(',');
                }
                canonical(item, text);
            }
            text.push(']');
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            text.push_str(&value.to_string());
        }
    }
}
