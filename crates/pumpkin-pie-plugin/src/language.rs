// Adapted from PVault’s file-driven language loader (GPL-3.0-or-later).
mod files;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Mutex;

use pumpkin_pie::protocol::MAX_TEXT_LENGTH;
use pumpkin_plugin_api::{command::CommandSender, common::Locale, i18n, player::Player};
use serde::de::{self, Deserializer, MapAccess, Visitor};
use tracing::warn;

use files::{DEFAULT, normalize};

include!(concat!(env!("OUT_DIR"), "/languages.rs"));

type Messages = BTreeMap<String, String>;
type Tables = BTreeMap<String, Messages>;
type Index = BTreeMap<String, BTreeMap<String, usize>>;

const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_TOTAL_BYTES: usize = 8 * 1024 * 1024;
static ACTIVE: Mutex<Index> = Mutex::new(Index::new());

pub struct Language(Cow<'static, str>);

pub const ENGLISH: Language = Language(Cow::Borrowed(DEFAULT));

fn bundled() -> Result<Tables, String> {
    BUNDLED
        .iter()
        .map(|&(locale, json)| {
            let messages = parse(json.as_bytes()).map_err(|e| format!("{locale}.json: {e}"))?;
            Ok((locale.to_owned(), messages))
        })
        .collect()
}

pub fn install(folder: &str) -> Result<(), String> {
    let dir = Path::new(folder).join("lang");
    let tables = read(&dir, true).or_else(|error| {
        warn!("cannot load language directory, using bundled translations: {error}");
        bundled()
    })?;
    publish(tables)?;
    Ok(())
}

pub fn reload(dir: &Path) -> Result<usize, String> {
    publish(read(dir, false)?)
}

fn read(dir: &Path, startup: bool) -> Result<Tables, String> {
    if startup {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let files = files::discover(dir)?;
    let mut tables = bundled()?;
    if !startup {
        tables.retain(|locale, _| locale == DEFAULT);
    }

    let mut remaining = MAX_TOTAL_BYTES;
    for (locale, path) in &files {
        let mut messages = match read_messages(path, &mut remaining) {
            Ok(messages) => messages,
            Err(error) if startup => {
                warn!(
                    "cannot read {}, using fallback translations: {error}",
                    path.display()
                );
                continue;
            }
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        // Only publish keys understood by this version of PumpkinPIE.
        messages.retain(|key, _| tables[DEFAULT].contains_key(key));
        if locale == DEFAULT {
            tables.entry(locale.clone()).or_default().extend(messages);
        } else {
            tables.insert(locale.clone(), messages);
        }
    }
    if startup {
        let mut count = files.len();
        for &(locale, json) in BUNDLED {
            if files.contains_key(locale) {
                continue;
            }
            let path = dir.join(format!("{locale}.json"));
            if count >= files::MAX_PACKS || json.len() > remaining {
                warn!("no room for {}, using bundled translations", path.display());
                continue;
            }
            if let Err(error) =
                File::create_new(&path).and_then(|mut f| f.write_all(json.as_bytes()))
            {
                warn!("cannot write {}: {error}", path.display());
            }
            count += 1;
            remaining -= json.len();
        }
    }
    Ok(tables)
}

// Pumpkin merges translations without removing old keys. Reuse numbered entries in one
// namespace and expose only those referenced by the latest successful scan.
fn prepare(tables: Tables) -> Result<(Index, String), String> {
    let mut index = Index::new();
    let mut translations = BTreeMap::new();
    for (locale, messages) in tables {
        let mut keys = BTreeMap::new();
        for (key, value) in messages {
            let slot = translations.len();
            keys.insert(key, slot);
            translations.insert(slot, value);
        }
        index.insert(locale, keys);
    }
    let json = serde_json::to_string(&translations).map_err(|e| e.to_string())?;
    Ok((index, json))
}

fn publish(tables: Tables) -> Result<usize, String> {
    let (index, json) = prepare(tables)?;
    i18n::load_translations("pumpkinpie", &json, Locale::EnUs);
    let mut active = ACTIVE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *active = index;
    Ok(active.len())
}

fn resolve(index: &Index, locale: &str, key: &str) -> Option<usize> {
    let family = locale.split_once('_').map(|(language, _)| language);
    [Some(locale), family, Some(DEFAULT)]
        .into_iter()
        .flatten()
        .find_map(|name| index.get(name)?.get(key).copied())
}

impl Language {
    fn for_player(player: &Player) -> Self {
        Self(Cow::Owned(normalize(&player.get_locale())))
    }

    pub fn for_sender(sender: &CommandSender) -> Self {
        sender
            .as_player()
            .as_ref()
            .map_or(ENGLISH, Self::for_player)
    }

    pub fn text(&self, key: &str) -> String {
        let active = ACTIVE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = resolve(&active, &self.0, key);
        drop(active);
        match slot {
            Some(slot) => i18n::translate(&format!("pumpkinpie:{slot}"), Locale::EnUs),
            None => key.to_owned(),
        }
    }

    pub fn builtin(&self, id: &str) -> String {
        self.text(&format!("builtin.{id}"))
    }

    pub fn format(&self, key: &str, args: &[(&str, &str)]) -> String {
        interpolate(&self.text(key), args)
    }
}

fn read_messages(path: &Path, remaining: &mut usize) -> io::Result<Messages> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "language file exceeds 256 KiB",
        ));
    }
    *remaining = remaining
        .checked_sub(bytes.len())
        .ok_or_else(|| io::Error::other("language files exceed 8 MiB in total"))?;
    parse(&bytes).map_err(io::Error::other)
}

// Inspect entries before serde_json can silently replace a duplicate key.
fn parse(bytes: &[u8]) -> serde_json::Result<Messages> {
    struct TranslationMap;

    impl<'de> Visitor<'de> for TranslationMap {
        type Value = Messages;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an object containing string translations")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Messages, M::Error> {
            let mut messages = Messages::new();
            while let Some((key, value)) = map.next_entry::<String, String>()? {
                if value.len() > MAX_TEXT_LENGTH {
                    return Err(de::Error::custom(format!(
                        "translation {key} exceeds {MAX_TEXT_LENGTH} bytes"
                    )));
                }
                if messages.insert(key.to_lowercase(), value).is_some() {
                    return Err(de::Error::custom(format!(
                        "duplicate translation key {key}"
                    )));
                }
            }
            Ok(messages)
        }
    }

    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let messages = decoder.deserialize_map(TranslationMap)?;
    decoder.end()?;
    Ok(messages)
}

// Inserted IDs and extension names must stay literal, even if they contain braces.
fn interpolate(template: &str, args: &[(&str, &str)]) -> String {
    let mut result = String::with_capacity(template.len().min(MAX_TEXT_LENGTH));
    for part in template.split_inclusive('}') {
        let pieces = if let Some((prefix, name)) =
            part.strip_suffix('}').and_then(|s| s.rsplit_once('{'))
            && let Some((_, value)) = args.iter().find(|(key, _)| *key == name)
        {
            [prefix, *value]
        } else {
            [part, ""]
        };
        for piece in pieces {
            let remaining = MAX_TEXT_LENGTH - result.len();
            if piece.len() > remaining {
                result.push_str(&piece[..piece.floor_char_boundary(remaining)]);
                result.truncate(result.floor_char_boundary(MAX_TEXT_LENGTH - '…'.len_utf8()));
                result.push('…');
                return result;
            }
            result.push_str(piece);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use pumpkin_pie::builtins::BUILTINS;

    #[test]
    fn bundled_packs_cover_builtin_descriptions_and_match_template_arguments() -> Result<(), String>
    {
        fn arguments(template: &str) -> Vec<&str> {
            let mut names: Vec<_> = template
                .split('{')
                .skip(1)
                .filter_map(|s| s.split_once('}').map(|(name, _)| name))
                .collect();
            names.sort_unstable();
            names
        }

        let tables = bundled()?;
        let english = &tables[DEFAULT];
        for builtin in BUILTINS {
            let key = format!("builtin.{}", builtin.id);
            assert_eq!(english[&key], builtin.description, "{key}");
        }
        for (locale, messages) in &tables {
            assert!(messages.keys().eq(english.keys()), "{locale}");
            for (key, text) in messages {
                assert!(!text.trim().is_empty(), "{locale}.{key}");
                assert_eq!(arguments(text), arguments(&english[key]), "{locale}.{key}");
            }
        }
        Ok(())
    }

    #[test]
    fn reload_resolves_each_key_again_after_edits_and_deletions()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("pumpkinpie-lang-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let english = dir.join("EN-us.json");
        let family = dir.join("fr.json");
        let region = dir.join("fr-CA.json");
        fs::write(&english, r#"{"help.usage":"English"}"#)?;
        read(&dir, true)?;
        assert!(!dir.join("en_us.json").exists());
        assert!(dir.join("zh_cn.json").is_file());

        let lookup = || -> Result<String, Box<dyn std::error::Error>> {
            let (index, json) = prepare(read(&dir, false)?)?;
            let slot = resolve(&index, &normalize("FR_ca"), "help.usage").ok_or("missing help")?;
            let messages: Messages = serde_json::from_str(&json)?;
            Ok(messages[&slot.to_string()].clone())
        };
        fs::write(&family, r#"{"help.usage":"French"}"#)?;
        fs::write(&region, r#"{"Help.Usage":"Canadian French"}"#)?;
        assert_eq!(lookup()?, "Canadian French");
        fs::write(&region, "{}")?;
        assert_eq!(lookup()?, "French");
        fs::remove_file(family)?;
        assert_eq!(lookup()?, "English");
        fs::write(&region, "{")?;
        assert!(read(&dir, false).is_err_and(|e| e.contains("fr-CA.json")));
        assert_eq!(fs::read_to_string(&region)?, "{");
        fs::write(&region, "{}")?;
        fs::write(dir.join("fr_ca.json"), "{}")?;
        assert!(
            read(&dir, false).is_err_and(|e| e.contains("fr_ca.json") && e.contains("fr-CA.json"))
        );
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn rejects_ambiguous_or_non_string_translations() {
        for invalid in [
            r#"{"help.usage":"a","help.usage":"b"}"#,
            r#"{"Help.Usage":"a","help.usage":"b"}"#,
            r#"{"parse.unresolved":false}"#,
            r#"{} {}"#,
        ] {
            assert!(parse(invalid.as_bytes()).is_err(), "{invalid}");
        }
    }

    #[test]
    fn repeated_arguments_are_bounded_at_a_utf8_boundary() {
        let limit = pumpkin_pie::protocol::MAX_TEXT_LENGTH;
        let description = "中".repeat(limit / 3);
        let rendered = interpolate(
            "{description}{description}",
            &[("description", &description)],
        );
        assert!(rendered.len() <= limit);
        assert!(rendered.ends_with('…'));
        assert_eq!(
            interpolate("{id}", &[("id", &"a".repeat(limit))]).len(),
            limit
        );
    }

    #[test]
    fn interpolates_only_the_template_and_leaves_percent_tokens_alone() {
        let message = interpolate(
            "%{id}% {description} {unknown} {id}",
            &[
                ("id", "player_name"),
                ("description", "玩家 {id} %server_tps%"),
            ],
        );
        assert_eq!(
            message,
            "%player_name% 玩家 {id} %server_tps% {unknown} player_name"
        );
    }
}
