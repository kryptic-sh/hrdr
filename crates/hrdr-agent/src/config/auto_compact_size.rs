//! The `auto_compact_size` setting: a share of the context window or a token
//! count, with its parser and deserializer.

/// A proactive-compaction size (`auto_compact_size`): a share of the model's
/// context window (`"50%"`) or an absolute token count (`100000`).
///
/// Not persisted in a session and not part of [`crate::SessionState`] — it is config,
/// re-parsed on every load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoCompactSize {
    /// A percentage of the context window, `1..=100`.
    Percent(u8),
    /// An absolute token count, at least 1.
    Tokens(u32),
}

/// The one error text for a malformed [`AutoCompactSize`], in either accepted
/// form — used by the parser and the config-file deserializer.
const AUTO_COMPACT_SIZE_EXPECTED: &str =
    "auto_compact_size must be a percentage like \"50%\" or a token count like 100000";

impl AutoCompactSize {
    /// Parse the config/env spelling: an integer percentage (`"50%"`) or a
    /// whole token count (`"100000"`), surrounding whitespace trimmed. Floats,
    /// booleans, arrays and the empty string are refused.
    pub fn parse(value: &str) -> Result<Self, String> {
        let value = value.trim();
        if let Some(percent) = value.strip_suffix('%') {
            let percent: u8 = percent
                .parse()
                .map_err(|_| AUTO_COMPACT_SIZE_EXPECTED.to_string())?;
            if !(1..=100).contains(&percent) {
                return Err(AUTO_COMPACT_SIZE_EXPECTED.to_string());
            }
            return Ok(Self::Percent(percent));
        }
        let tokens: u32 = value
            .parse()
            .map_err(|_| AUTO_COMPACT_SIZE_EXPECTED.to_string())?;
        if tokens == 0 {
            return Err(AUTO_COMPACT_SIZE_EXPECTED.to_string());
        }
        Ok(Self::Tokens(tokens))
    }

    /// The token count this setting means, when it can be resolved: an absolute
    /// count always can; a share needs the model's context window.
    pub fn tokens(self, window: Option<u32>) -> Option<u32> {
        match self {
            Self::Percent(percent) => {
                window.map(|w| ((u64::from(w) * u64::from(percent)) / 100) as u32)
            }
            Self::Tokens(tokens) => Some(tokens),
        }
    }

    /// The config spelling, round-tripping [`parse`](Self::parse).
    pub fn as_str(self) -> String {
        match self {
            Self::Percent(percent) => format!("{percent}%"),
            Self::Tokens(tokens) => tokens.to_string(),
        }
    }
}

/// Deserialize `auto_compact_size` from the file: a string (`"50%"`) or an
/// unsigned integer (`100000`), routed through [`AutoCompactSize::parse`] so a
/// bad value reports the parser's one message. Every other TOML type is refused
/// with that same text.
pub(crate) fn de_auto_compact_size<'de, D>(d: D) -> Result<Option<AutoCompactSize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{
        Error as _,
        Visitor,
    };

    struct SizeVisitor;

    impl<'de> Visitor<'de> for SizeVisitor {
        type Value = AutoCompactSize;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(AUTO_COMPACT_SIZE_EXPECTED)
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            AutoCompactSize::parse(v).map_err(E::custom)
        }

        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            AutoCompactSize::parse(&v.to_string()).map_err(E::custom)
        }

        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
            AutoCompactSize::parse(&v.to_string()).map_err(E::custom)
        }

        // `16384.0` stringifies to "16384", so routing it through the parser
        // would accept a TOML float as a token count. The docs promise floats
        // are refused; refuse them here.
        fn visit_f64<E: serde::de::Error>(self, _v: f64) -> Result<Self::Value, E> {
            Err(E::custom(AUTO_COMPACT_SIZE_EXPECTED))
        }

        fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
            AutoCompactSize::parse(&v.to_string()).map_err(E::custom)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, _seq: A) -> Result<Self::Value, A::Error> {
            Err(A::Error::custom(AUTO_COMPACT_SIZE_EXPECTED))
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, _map: A) -> Result<Self::Value, A::Error> {
            Err(A::Error::custom(AUTO_COMPACT_SIZE_EXPECTED))
        }
    }

    d.deserialize_any(SizeVisitor).map(Some)
}
