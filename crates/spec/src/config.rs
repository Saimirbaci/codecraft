//! `specs/config.toml`: how much the spec drives the work. A tiny hand-written reader for the
//! few `key = "value"` lines it holds; it never fails (unknown keys and bad values are ignored,
//! the defaults apply).

use serde::{Deserialize, Serialize};

/// The config file, under the `specs/` directory.
pub const CONFIG_FILE: &str = "config.toml";

/// Config files larger than this are read as empty.
const MAX_CONFIG_BYTES: usize = 64 * 1024;
const MAX_ROUNDS_LIMIT: u32 = 10;
const DEFAULT_ROUNDS: u32 = 3;

/// How far specs steer the project.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    /// Specs are only documents.
    #[default]
    Off,
    /// Agents are offered the specs as context.
    Assist,
    /// Work starts from the specs.
    Driven,
}

/// How a requirement is shown to be met.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Verification {
    #[default]
    Tests,
    Strong,
    Formal,
}

/// How much an agent may do without asking.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Autonomy {
    Manual,
    #[default]
    Guided,
    Autonomous,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SpecConfig {
    pub mode: Mode,
    pub verification: Verification,
    pub autonomy: Autonomy,
    /// Rounds of an implement-and-check loop, 1 to 10.
    pub max_rounds: u32,
}

impl Default for SpecConfig {
    fn default() -> Self {
        Self {
            mode: Mode::default(),
            verification: Verification::default(),
            autonomy: Autonomy::default(),
            max_rounds: DEFAULT_ROUNDS,
        }
    }
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Assist => "assist",
            Self::Driven => "driven",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "assist" => Some(Self::Assist),
            "driven" => Some(Self::Driven),
            _ => None,
        }
    }
}

impl Verification {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tests => "tests",
            Self::Strong => "strong",
            Self::Formal => "formal",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "tests" => Some(Self::Tests),
            "strong" => Some(Self::Strong),
            "formal" => Some(Self::Formal),
            _ => None,
        }
    }
}

impl Autonomy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Guided => "guided",
            Self::Autonomous => "autonomous",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "manual" => Some(Self::Manual),
            "guided" => Some(Self::Guided),
            "autonomous" => Some(Self::Autonomous),
            _ => None,
        }
    }
}

/// The value of a `key = value` line without a trailing `# comment` (a `#` inside quotes stays).
fn value_of(raw: &str) -> &str {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix('"') {
        return match rest.find('"') {
            Some(end) => rest.get(..end).unwrap_or(""),
            None => rest.trim(), // unterminated: used as is
        };
    }
    raw.split('#').next().unwrap_or("").trim()
}

/// Read a config file. Never fails: anything unreadable keeps its default.
pub fn parse_config(text: &str) -> SpecConfig {
    let mut config = SpecConfig::default();
    if text.len() > MAX_CONFIG_BYTES {
        return config;
    }
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value_of(value).to_ascii_lowercase();
        match key.trim() {
            "mode" => config.mode = Mode::parse(&value).unwrap_or_default(),
            "verification" => config.verification = Verification::parse(&value).unwrap_or_default(),
            "autonomy" => config.autonomy = Autonomy::parse(&value).unwrap_or_default(),
            "max_rounds" => {
                config.max_rounds = value.parse::<u32>().map_or(DEFAULT_ROUNDS, |n| n.clamp(1, MAX_ROUNDS_LIMIT));
            }
            _ => {}
        }
    }
    config
}

/// The text of a config file for `c`, commented.
pub fn render_config(c: &SpecConfig) -> String {
    format!(
        "# CodeCraft spec settings.\n\
         \n\
         # off: specs are documents only; assist: agents get them as context; driven: work starts from them.\n\
         mode = \"{}\"\n\
         \n\
         # How a requirement is shown to be met: tests, strong or formal.\n\
         verification = \"{}\"\n\
         \n\
         # How much an agent may do without asking: manual, guided or autonomous.\n\
         autonomy = \"{}\"\n\
         \n\
         # Most implement-and-check rounds (1 to 10).\n\
         max_rounds = {}\n",
        c.mode.as_str(),
        c.verification.as_str(),
        c.autonomy.as_str(),
        c.max_rounds.clamp(1, MAX_ROUNDS_LIMIT),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let d = SpecConfig::default();
        assert_eq!(
            (d.mode, d.verification, d.autonomy, d.max_rounds),
            (Mode::Off, Verification::Tests, Autonomy::Guided, 3)
        );
        assert_eq!(parse_config(""), d);
    }

    #[test]
    fn reads_values_comments_and_ignores_the_rest() {
        let c = parse_config(
            "# hi\nmode = \"driven\"  # why\nverification=\"Formal\"\n\nautonomy = 'x'\nmax_rounds = 7 # n\nunknown = 1\n[table]\nnoequals\n",
        );
        assert_eq!(c.mode, Mode::Driven);
        assert_eq!(c.verification, Verification::Formal);
        assert_eq!(c.autonomy, Autonomy::Guided, "bad value falls back");
        assert_eq!(c.max_rounds, 7);
    }

    #[test]
    fn max_rounds_is_clamped_and_bad_values_default() {
        assert_eq!(parse_config("max_rounds = 0").max_rounds, 1);
        assert_eq!(parse_config("max_rounds = 99").max_rounds, 10);
        assert_eq!(parse_config("max_rounds = \"4\"").max_rounds, 4);
        assert_eq!(parse_config("max_rounds = -2").max_rounds, 3);
        assert_eq!(parse_config("max_rounds = lots").max_rounds, 3);
        assert_eq!(parse_config("max_rounds = 99999999999999999999").max_rounds, 3);
    }

    #[test]
    fn hostile_input_never_fails() {
        let huge = format!("mode = \"{}\"", "a".repeat(10 * 1024 * 1024));
        assert_eq!(parse_config(&huge), SpecConfig::default());
        for t in ["mode = \"", "= =", "\u{0}\u{1}\u{2}", "mode", "mode = \"driven", "\"\"\"", "[", "é = é"] {
            let _ = parse_config(t);
        }
        assert_eq!(parse_config(&"x".repeat(100_000)), SpecConfig::default());
        assert_eq!(parse_config("mode = \"driven").mode, Mode::Driven);
    }

    #[test]
    fn render_round_trips() {
        for mode in [Mode::Off, Mode::Assist, Mode::Driven] {
            for verification in [Verification::Tests, Verification::Strong, Verification::Formal] {
                for autonomy in [Autonomy::Manual, Autonomy::Guided, Autonomy::Autonomous] {
                    for max_rounds in [1, 3, 10] {
                        let c = SpecConfig { mode, verification, autonomy, max_rounds };
                        assert_eq!(parse_config(&render_config(&c)), c);
                    }
                }
            }
        }
        assert!(render_config(&SpecConfig::default()).contains("# "));
    }
}
