use std::collections::HashMap;
use std::sync::OnceLock;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const DEFAULT_LANGUAGE_CODE: &str = "zh-Hans";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Language {
    #[default]
    ZhHans,
    En,
}

impl Language {
    pub fn code(self) -> &'static str {
        match self {
            Language::ZhHans => "zh-Hans",
            Language::En => "en",
        }
    }

    pub fn from_code(raw: &str) -> Self {
        let normalized = raw.trim().to_ascii_lowercase();
        if normalized == "en" || normalized.starts_with("en-") || normalized.starts_with("en_") {
            Language::En
        } else {
            Language::ZhHans
        }
    }
}

impl Serialize for Language {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.code())
    }
}

impl<'de> Deserialize<'de> for Language {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Option::<String>::deserialize(deserializer)?;
        Ok(raw
            .as_deref()
            .map(Language::from_code)
            .unwrap_or(Language::ZhHans))
    }
}

static ZH_TABLE: OnceLock<HashMap<String, String>> = OnceLock::new();
static EN_TABLE: OnceLock<HashMap<String, String>> = OnceLock::new();

fn zh_table() -> &'static HashMap<String, String> {
    ZH_TABLE.get_or_init(|| {
        serde_json::from_str(include_str!("../locales/zh-Hans.json"))
            .expect("valid zh-Hans.json localization resource")
    })
}

fn en_table() -> &'static HashMap<String, String> {
    EN_TABLE.get_or_init(|| {
        serde_json::from_str(include_str!("../locales/en.json"))
            .expect("valid en.json localization resource")
    })
}

pub fn tr(lang: Language, key: &str) -> String {
    let table = match lang {
        Language::ZhHans => zh_table(),
        Language::En => en_table(),
    };
    if let Some(value) = table.get(key) {
        return value.clone();
    }
    zh_table()
        .get(key)
        .cloned()
        .unwrap_or_else(|| key.to_string())
}

pub fn tr_fmt(lang: Language, key: &str, args: &[&str]) -> String {
    let mut output = tr(lang, key);
    for (idx, arg) in args.iter().enumerate() {
        let placeholder = format!("{{{idx}}}");
        output = output.replace(&placeholder, arg);
    }
    output
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn extract_placeholders(value: &str) -> HashSet<String> {
        let mut set = HashSet::new();
        let bytes = value.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'{' {
                if let Some(end) = value[i..].find('}') {
                    set.insert(value[i..=i + end].to_string());
                    i += end + 1;
                    continue;
                }
            }
            i += 1;
        }
        set
    }

    #[test]
    fn default_language_is_simplified_chinese() {
        assert_eq!(Language::default(), Language::ZhHans);
        assert_eq!(Language::from_code(""), Language::ZhHans);
        assert_eq!(Language::from_code("unknown"), Language::ZhHans);
        assert_eq!(Language::from_code("zh-CN"), Language::ZhHans);
        assert_eq!(Language::from_code("en"), Language::En);
        assert_eq!(Language::from_code("en-US"), Language::En);
    }

    #[test]
    fn bilingual_resources_have_identical_keys_and_placeholders() {
        let zh = zh_table();
        let en = en_table();
        let zh_keys: HashSet<&String> = zh.keys().collect();
        let en_keys: HashSet<&String> = en.keys().collect();
        assert_eq!(zh_keys, en_keys, "zh-Hans.json and en.json key mismatch");

        for (key, zh_val) in zh {
            let en_val = en.get(key).unwrap();
            assert!(!zh_val.trim().is_empty(), "empty zh value for {key}");
            assert!(!en_val.trim().is_empty(), "empty en value for {key}");
            assert_eq!(
                extract_placeholders(zh_val),
                extract_placeholders(en_val),
                "placeholder mismatch for key {key}"
            );
        }
    }
}
