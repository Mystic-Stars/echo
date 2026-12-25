//! 只接受至少含一个 Ctrl、Alt 或 Win 的组合，避免把普通打字当作快捷键。
use serde::{Deserialize, Deserializer};

pub const MOD_CTRL: u8 = 1;
pub const MOD_SHIFT: u8 = 2;
pub const MOD_ALT: u8 = 4;
pub const MOD_WIN: u8 = 8;

const DEFAULTS: &[&str] = &[
    "Ctrl+C",
    "Ctrl+V",
    "Ctrl+X",
    "Ctrl+Z",
    "Ctrl+Y",
    "Ctrl+S",
    "Ctrl+A",
    "Ctrl+F",
    "Ctrl+T",
    "Ctrl+W",
    "Ctrl+N",
    "Ctrl+P",
    "Ctrl+R",
    "Ctrl+Tab",
    "Ctrl+Shift+T",
    "Ctrl+Shift+Z",
    "Ctrl+Shift+Esc",
    "Alt+Tab",
    "Alt+F4",
    "Win+D",
    "Win+E",
    "Win+L",
    "Win+V",
    "Win+R",
    "Win+I",
    "Win+Tab",
    "Win+Shift+S",
    "Win+.",
    "Win+A",
    "Win+Up",
    "Win+Down",
    "Win+Left",
    "Win+Right",
    "Win+Ctrl+Up",
    "Win+Ctrl+Down",
    "Win+Ctrl+Left",
    "Win+Ctrl+Right",
    "Win+Space",
    "Win+Alt+Tab",
    "Ctrl+Space",
    "Ctrl+B",
    "Ctrl+Shift+C",
    "Ctrl+Shift+Tab",
    "Ctrl+Shift+P",
    "Ctrl+/",
    "Alt+Left",
    "Alt+Right",
];

pub fn defaults() -> Vec<String> {
    DEFAULTS.iter().map(|s| s.to_string()).collect()
}

const NAMED_KEYS: &[(&str, u8)] = &[
    ("Backspace", 8),
    ("Tab", 9),
    ("Enter", 13),
    ("Esc", 27),
    ("Space", 32),
    ("PgUp", 33),
    ("PgDn", 34),
    ("End", 35),
    ("Home", 36),
    ("Left", 37),
    ("Up", 38),
    ("Right", 39),
    ("Down", 40),
    ("Insert", 45),
    ("Delete", 46),
    (";", 0xba),
    ("=", 0xbb),
    (",", 0xbc),
    ("-", 0xbd),
    (".", 0xbe),
    ("/", 0xbf),
    ("`", 0xc0),
    ("[", 0xdb),
    ("\\", 0xdc),
    ("]", 0xdd),
    ("'", 0xde),
];

#[derive(Debug, PartialEq, Eq)]
pub struct Shortcut {
    pub mods: u8,
    pub vk: u8,
    pub name: String,
}

impl Shortcut {
    /// 规范化大小写和修饰键顺序。只允许最后一项是主键。
    pub fn parse(s: &str) -> Option<Self> {
        let (prefix, key) = s.rsplit_once('+')?;
        let modifiers = [
            ("Win", MOD_WIN),
            ("Ctrl", MOD_CTRL),
            ("Alt", MOD_ALT),
            ("Shift", MOD_SHIFT),
        ];
        let mut mods = 0;
        for m in prefix.split('+') {
            let &(_, bit) = modifiers
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(m.trim()))?;
            if mods & bit != 0 {
                return None;
            }
            mods |= bit;
        }
        if mods & (MOD_CTRL | MOD_WIN | MOD_ALT) == 0 {
            return None;
        }
        let mut name = String::new();
        for (n, bit) in modifiers {
            if mods & bit != 0 {
                name.push_str(n);
                name.push('+');
            }
        }
        let key = key.trim().to_ascii_uppercase();
        let vk = if let [b'A'..=b'Z' | b'0'..=b'9'] = key.as_bytes() {
            name.push_str(&key);
            key.as_bytes()[0]
        } else if let Some(n) = key.strip_prefix('F') {
            let i = n.parse::<u8>().ok()?;
            if !(1..=24).contains(&i) || n.starts_with('0') {
                return None;
            }
            name.push_str(&key);
            0x6f + i
        } else {
            let &(label, code) = NAMED_KEYS
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(&key))?;
            name.push_str(label);
            code
        };
        Some(Self { mods, vk, name })
    }
}

pub(crate) fn deserialize_list<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let mut names = Vec::new();
    for raw in Vec::<String>::deserialize(d)? {
        if let Some(combo) = Shortcut::parse(&raw)
            && !names.contains(&combo.name)
        {
            names.push(combo.name);
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn shortcuts_preserve_defaults_and_canonicalize_user_lists() {
        let old: Config = toml::from_str("[record]\nidle_minutes=10").unwrap();
        assert_eq!(old.record.shortcuts, defaults());
        let mut seen = std::collections::HashSet::new();
        for &name in DEFAULTS {
            let combo = Shortcut::parse(name).unwrap();
            assert_eq!(combo.name, name);
            assert!(seen.insert((combo.mods, combo.vk)));
        }
        let c: Config = toml::from_str(
            r#"[record]
shortcuts=[" shift + CTRL + c ", "Ctrl+Shift+C", "a", "ctrl+win+LEFT", "alt+1"]"#,
        )
        .unwrap();
        assert_eq!(
            c.record.shortcuts,
            ["Ctrl+Shift+C", "Win+Ctrl+Left", "Alt+1"]
        );
        assert_eq!(
            toml::from_str::<Config>(&toml::to_string(&c).unwrap()).unwrap(),
            c
        );
        assert!(
            toml::from_str::<Config>("[record]\nshortcuts=[]")
                .unwrap()
                .record
                .shortcuts
                .is_empty()
        );
    }

    #[test]
    fn shortcuts_require_an_unambiguous_non_typing_chord() {
        for s in [
            "",
            "A",
            "Shift+A",
            "Ctrl",
            "Ctrl+Alt",
            "Ctrl+Ctrl+A",
            "Alt++A",
            "Win+A+B",
            "Win+F0",
            "Alt+F25",
            "Alt+F01",
            "Ctrl+中文",
        ] {
            assert!(Shortcut::parse(s).is_none(), "{s}");
        }
        assert_eq!(Shortcut::parse("Ctrl+/").unwrap().vk, 0xbf);
        assert_eq!(Shortcut::parse("ALT+f24").unwrap().vk, 0x87);
    }
}
