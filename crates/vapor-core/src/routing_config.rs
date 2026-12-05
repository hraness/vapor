//! Declarative routing configuration (`routing.toml` / `routing.json`) for Vapor dispatch.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use vapor_proto::ProviderKind;

/// Bound local policy parsing work and allocations.
pub const MAX_ROUTING_CONFIG_BYTES: usize = 64 * 1024;

/// A single declarative routing rule evaluated in order against a dispatch request.
///
/// All specified matcher fields must match for the rule to apply.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingRule {
    // Optional matchers (all specified matchers must match)
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub cwd_prefix: Option<String>,
    #[serde(default)]
    pub prompt_contains: Vec<String>,
    #[serde(default)]
    pub provider: Option<ProviderKind>,

    // Optional overrides
    #[serde(default)]
    pub set_project: Option<String>,
    #[serde(default)]
    pub set_cwd: Option<String>,
    #[serde(default)]
    pub set_session: Option<String>,
    #[serde(default)]
    pub set_window: Option<String>,
    #[serde(default)]
    pub set_pane: Option<String>,
    #[serde(default)]
    pub set_provider: Option<ProviderKind>,
    #[serde(default)]
    pub max_panes_per_window: Option<usize>,
}

/// Overrides applied on top of a base [`crate::RoutePlan`], used both by declarative
/// [`RoutingRule`] entries and by `route_dispatch` capability plugins.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteOverride {
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default, alias = "session")]
    pub session_label: Option<String>,
    #[serde(default, alias = "window")]
    pub window_label: Option<String>,
    #[serde(default, alias = "pane")]
    pub pane_label: Option<String>,
    #[serde(default)]
    pub provider: Option<ProviderKind>,
    #[serde(default)]
    pub max_panes_per_window: Option<usize>,
}

impl RoutingRule {
    /// Returns `true` if all specified matchers match the given dispatch context.
    pub fn matches(
        &self,
        project: &str,
        cwd: &str,
        prompt: &str,
        provider: Option<ProviderKind>,
    ) -> bool {
        if let Some(ref expected_project) = self.project
            && !project.eq_ignore_ascii_case(expected_project.trim())
        {
            return false;
        }

        if let Some(ref prefix) = self.cwd_prefix {
            let trimmed = prefix.trim();
            let prefix = trimmed.trim_end_matches('/');
            if !prefix.is_empty()
                && cwd != prefix
                && !cwd
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('/'))
            {
                return false;
            }
        }

        if !self.prompt_contains.is_empty() {
            let prompt_lower = prompt.to_ascii_lowercase();
            let matched = self.prompt_contains.iter().any(|kw| {
                let needle = kw.trim().to_ascii_lowercase();
                !needle.is_empty() && prompt_lower.contains(&needle)
            });
            if !matched {
                return false;
            }
        }

        if let Some(expected_provider) = self.provider
            && provider != Some(expected_provider)
        {
            return false;
        }

        true
    }

    /// Converts this rule's override fields into a [`RouteOverride`].
    pub fn to_route_override(&self) -> RouteOverride {
        RouteOverride {
            project: self.set_project.clone(),
            cwd: self.set_cwd.clone(),
            session_label: self.set_session.clone(),
            window_label: self.set_window.clone(),
            pane_label: self.set_pane.clone(),
            provider: self.set_provider,
            max_panes_per_window: self.max_panes_per_window,
        }
    }
}

/// Top-level declarative routing configuration loaded from `~/.config/vapor/routing.toml`
/// or `routing.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingConfig {
    #[serde(default)]
    pub max_panes_per_window: Option<usize>,
    #[serde(default)]
    pub default_provider: Option<ProviderKind>,
    #[serde(default)]
    pub buckets: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub rules: Vec<RoutingRule>,
}

impl RoutingConfig {
    /// Parses a JSON routing configuration.
    pub fn parse_json(raw: &str) -> Result<Self, String> {
        check_size(raw)?;
        let cfg: Self =
            serde_json::from_str(raw).map_err(|err| format!("invalid routing JSON: {err}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Parses a TOML routing configuration using a zero-dependency TOML subset parser.
    ///
    /// Supports top-level keys (`max_panes_per_window`, `default_provider`),
    /// `[buckets]` (`name = ["kw1", "kw2"]`), and `[[rules]]` array-of-tables.
    pub fn parse_toml(raw: &str) -> Result<Self, String> {
        check_size(raw)?;
        let mut parser = TomlParser::new(raw);
        let mut config = Self::default();
        let mut section = Section::Root;
        let mut seen_keys = BTreeSet::new();
        let mut saw_buckets = false;

        while let Some(item) = parser.next_item()? {
            match item {
                TomlItem::TableHeader { name, line } => {
                    if name == "buckets" {
                        if saw_buckets {
                            return Err(format!("line {line}: duplicate [buckets] table"));
                        }
                        saw_buckets = true;
                        seen_keys.clear();
                        section = Section::Buckets;
                    } else {
                        return Err(format!("line {line}: unsupported table section '[{name}]'"));
                    }
                }
                TomlItem::ArrayTableHeader { name, line } => {
                    if name == "rules" {
                        config.rules.push(RoutingRule::default());
                        seen_keys.clear();
                        section = Section::Rule;
                    } else {
                        return Err(format!(
                            "line {line}: unsupported array-of-tables section '[[{name}]]'"
                        ));
                    }
                }
                TomlItem::KeyValue { key, value, line } => {
                    if !seen_keys.insert(key.clone()) {
                        return Err(format!("line {line}: duplicate key '{key}'"));
                    }
                    match section {
                        Section::Root => match key.as_str() {
                            "max_panes_per_window" => {
                                config.max_panes_per_window = Some(value.into_usize(&key, line)?);
                            }
                            "default_provider" => {
                                let s = value.into_string(&key, line)?;
                                config.default_provider = Some(parse_provider(&s, &key, line)?);
                            }
                            _ => {
                                return Err(format!("line {line}: unknown routing key '{key}'"));
                            }
                        },
                        Section::Buckets => {
                            let keywords = value.into_string_array(&key, line)?;
                            config.buckets.insert(key, keywords);
                        }
                        Section::Rule => {
                            let rule = config
                                .rules
                                .last_mut()
                                .ok_or_else(|| format!("line {line}: missing [[rules]] header"))?;
                            match key.as_str() {
                                "project" => rule.project = Some(value.into_string(&key, line)?),
                                "cwd_prefix" => {
                                    rule.cwd_prefix = Some(value.into_string(&key, line)?)
                                }
                                "prompt_contains" => {
                                    rule.prompt_contains = value.into_string_array(&key, line)?;
                                }
                                "provider" => {
                                    let s = value.into_string(&key, line)?;
                                    rule.provider = Some(parse_provider(&s, &key, line)?);
                                }
                                "set_project" => {
                                    rule.set_project = Some(value.into_string(&key, line)?);
                                }
                                "set_cwd" => rule.set_cwd = Some(value.into_string(&key, line)?),
                                "set_session" => {
                                    rule.set_session = Some(value.into_string(&key, line)?);
                                }
                                "set_window" => {
                                    rule.set_window = Some(value.into_string(&key, line)?)
                                }
                                "set_pane" => rule.set_pane = Some(value.into_string(&key, line)?),
                                "set_provider" => {
                                    let s = value.into_string(&key, line)?;
                                    rule.set_provider = Some(parse_provider(&s, &key, line)?);
                                }
                                "max_panes_per_window" => {
                                    rule.max_panes_per_window = Some(value.into_usize(&key, line)?);
                                }
                                _ => {
                                    return Err(format!("line {line}: unknown rule key '{key}'"));
                                }
                            }
                        }
                    }
                }
            }
        }

        config.validate()?;
        Ok(config)
    }

    /// Evaluates `self.rules` in order and returns the first matching rule.
    pub fn matching_rule(
        &self,
        project: &str,
        cwd: &str,
        prompt: &str,
        provider: Option<ProviderKind>,
    ) -> Option<&RoutingRule> {
        self.rules
            .iter()
            .find(|rule| rule.matches(project, cwd, prompt, provider))
    }

    fn validate(&self) -> Result<(), String> {
        if self.max_panes_per_window == Some(0) {
            return Err("max_panes_per_window must be >= 1".to_string());
        }
        for (idx, rule) in self.rules.iter().enumerate() {
            if rule.max_panes_per_window == Some(0) {
                return Err(format!("rules[{idx}].max_panes_per_window must be >= 1"));
            }
        }
        Ok(())
    }
}

fn check_size(raw: &str) -> Result<(), String> {
    if raw.len() > MAX_ROUTING_CONFIG_BYTES {
        return Err("routing config exceeds 64 KiB".into());
    }
    Ok(())
}

fn parse_provider(raw: &str, key: &str, line: usize) -> Result<ProviderKind, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" => Ok(ProviderKind::Claude),
        "codex" => Ok(ProviderKind::Codex),
        "antigravity" => Ok(ProviderKind::Antigravity),
        other => Err(format!(
            "line {line}: invalid provider '{other}' for '{key}' (expected claude, codex, or antigravity)"
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Root,
    Buckets,
    Rule,
}

#[derive(Debug)]
enum TomlValue {
    String(String),
    Integer(u64),
    StringArray(Vec<String>),
}

impl TomlValue {
    fn into_string(self, key: &str, line: usize) -> Result<String, String> {
        match self {
            Self::String(s) => Ok(s),
            _ => Err(format!("line {line}: expected string for '{key}'")),
        }
    }

    fn into_string_array(self, key: &str, line: usize) -> Result<Vec<String>, String> {
        match self {
            Self::StringArray(items) => Ok(items),
            _ => Err(format!(
                "line {line}: expected array of strings for '{key}'"
            )),
        }
    }

    fn into_usize(self, key: &str, line: usize) -> Result<usize, String> {
        match self {
            Self::Integer(n) => usize::try_from(n)
                .map_err(|_| format!("line {line}: '{key}' value {n} out of range")),
            _ => Err(format!("line {line}: expected integer for '{key}'")),
        }
    }
}

#[derive(Debug)]
enum TomlItem {
    TableHeader {
        name: String,
        line: usize,
    },
    ArrayTableHeader {
        name: String,
        line: usize,
    },
    KeyValue {
        key: String,
        value: TomlValue,
        line: usize,
    },
}

struct TomlParser<'a> {
    src: &'a str,
    pos: usize,
    line: usize,
}

impl<'a> TomlParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            pos: 0,
            line: 1,
        }
    }

    fn remaining(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.remaining().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
        }
        Some(ch)
    }

    fn skip_horizontal_ws(&mut self) {
        while let Some(ch) = self.peek() {
            if ch == ' ' || ch == '\t' || ch == '\r' {
                self.bump();
            } else {
                break;
            }
        }
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            match self.peek() {
                Some(' ' | '\t' | '\r' | '\n') => {
                    self.bump();
                }
                Some('#') => {
                    while let Some(ch) = self.bump() {
                        if ch == '\n' {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
    }

    fn expect_line_end(&mut self, context: &str) -> Result<(), String> {
        self.skip_horizontal_ws();
        match self.peek() {
            None => Ok(()),
            Some('\n') => {
                self.bump();
                Ok(())
            }
            Some('#') => {
                while let Some(ch) = self.bump() {
                    if ch == '\n' {
                        break;
                    }
                }
                Ok(())
            }
            Some(other) => Err(format!(
                "line {}: unexpected trailing character {:?} after {}",
                self.line, other, context
            )),
        }
    }

    fn next_item(&mut self) -> Result<Option<TomlItem>, String> {
        self.skip_ws_and_comments();
        let Some(ch) = self.peek() else {
            return Ok(None);
        };

        let start_line = self.line;
        if ch == '[' {
            self.bump();
            let is_array = if self.peek() == Some('[') {
                self.bump();
                true
            } else {
                false
            };
            self.skip_horizontal_ws();
            let name = self.parse_key()?;
            self.skip_horizontal_ws();
            if self.bump() != Some(']') {
                return Err(format!(
                    "line {start_line}: expected ']' after section name '{name}'"
                ));
            }
            if is_array && self.bump() != Some(']') {
                return Err(format!(
                    "line {start_line}: expected ']]' after array section name '{name}'"
                ));
            }
            self.expect_line_end("section header")?;
            return Ok(Some(if is_array {
                TomlItem::ArrayTableHeader {
                    name,
                    line: start_line,
                }
            } else {
                TomlItem::TableHeader {
                    name,
                    line: start_line,
                }
            }));
        }

        let key = self.parse_key()?;
        self.skip_horizontal_ws();
        match self.bump() {
            Some('=') => {}
            Some(other) => {
                return Err(format!(
                    "line {}: expected '=' after key '{}', found {:?}",
                    self.line, key, other
                ));
            }
            None => {
                return Err(format!(
                    "line {}: unexpected end of input after key '{}'",
                    self.line, key
                ));
            }
        }
        self.skip_horizontal_ws();
        let value = self.parse_value()?;
        self.expect_line_end(&format!("value for '{key}'"))?;
        Ok(Some(TomlItem::KeyValue {
            key,
            value,
            line: start_line,
        }))
    }

    fn parse_key(&mut self) -> Result<String, String> {
        match self.peek() {
            Some('"') => self.parse_basic_string(),
            Some('\'') => self.parse_literal_string(),
            _ => {
                let start = self.pos;
                while let Some(ch) = self.peek() {
                    if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                        self.bump();
                    } else {
                        break;
                    }
                }
                if self.pos == start {
                    return Err(format!(
                        "line {}: expected key, found {:?}",
                        self.line,
                        self.peek()
                    ));
                }
                Ok(self.src[start..self.pos].to_string())
            }
        }
    }

    fn parse_value(&mut self) -> Result<TomlValue, String> {
        match self.peek() {
            Some('"') => Ok(TomlValue::String(self.parse_basic_string()?)),
            Some('\'') => Ok(TomlValue::String(self.parse_literal_string()?)),
            Some('[') => Ok(TomlValue::StringArray(self.parse_string_array()?)),
            Some(ch) if ch.is_ascii_digit() => Ok(TomlValue::Integer(self.parse_u64()?)),
            Some(other) => Err(format!(
                "line {}: unexpected character {:?} at start of value",
                self.line, other
            )),
            None => Err(format!(
                "line {}: expected value, found end of input",
                self.line
            )),
        }
    }

    fn parse_basic_string(&mut self) -> Result<String, String> {
        let start_line = self.line;
        debug_assert_eq!(self.peek(), Some('"'));
        self.bump();

        let mut out = String::new();
        while let Some(ch) = self.bump() {
            match ch {
                '"' => return Ok(out),
                '\\' => match self.bump() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        return Err(format!(
                            "line {}: unsupported escape sequence '\\{}'",
                            self.line, other
                        ));
                    }
                    None => {
                        return Err(format!(
                            "line {start_line}: unterminated escape sequence in string"
                        ));
                    }
                },
                '\n' => {
                    return Err(format!("line {start_line}: unterminated string literal"));
                }
                other => out.push(other),
            }
        }

        Err(format!("line {start_line}: unterminated string literal"))
    }

    fn parse_literal_string(&mut self) -> Result<String, String> {
        let start_line = self.line;
        debug_assert_eq!(self.peek(), Some('\''));
        self.bump();

        let mut out = String::new();
        while let Some(ch) = self.bump() {
            match ch {
                '\'' => return Ok(out),
                '\n' => {
                    return Err(format!(
                        "line {start_line}: unterminated single-quoted string literal"
                    ));
                }
                other => out.push(other),
            }
        }

        Err(format!(
            "line {start_line}: unterminated single-quoted string literal"
        ))
    }

    fn parse_string_array(&mut self) -> Result<Vec<String>, String> {
        let start_line = self.line;
        debug_assert_eq!(self.peek(), Some('['));
        self.bump();

        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments();
            match self.peek() {
                Some(']') => {
                    self.bump();
                    return Ok(items);
                }
                Some('"') => items.push(self.parse_basic_string()?),
                Some('\'') => items.push(self.parse_literal_string()?),
                Some(other) => {
                    return Err(format!(
                        "line {}: expected string or ']' in array, found {:?}",
                        self.line, other
                    ));
                }
                None => {
                    return Err(format!("line {start_line}: unterminated array"));
                }
            }

            self.skip_ws_and_comments();
            match self.peek() {
                Some(',') => {
                    self.bump();
                }
                Some(']') => {
                    self.bump();
                    return Ok(items);
                }
                Some(other) => {
                    return Err(format!(
                        "line {}: expected ',' or ']' after array element, found {:?}",
                        self.line, other
                    ));
                }
                None => {
                    return Err(format!("line {start_line}: unterminated array"));
                }
            }
        }
    }

    fn parse_u64(&mut self) -> Result<u64, String> {
        let start_line = self.line;
        let start = self.pos;
        while let Some(ch) = self.peek() {
            if ch.is_ascii_digit() || ch == '_' {
                self.bump();
            } else {
                break;
            }
        }
        let raw = &self.src[start..self.pos];
        let cleaned: String = raw.chars().filter(|&c| c != '_').collect();
        cleaned
            .parse::<u64>()
            .map_err(|err| format!("line {start_line}: invalid integer '{raw}': {err}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_toml_with_buckets_and_rules() {
        let raw = r#"
            # Global routing defaults
            max_panes_per_window = 3
            default_provider = "codex"

            [buckets]
            deploy = ["deploy", "k8s", "helm"]
            db = [
                'migration',
                'postgres', # inline comment
            ]

            [[rules]]
            project = "vapor"
            prompt_contains = ["release", "tag"]
            set_window = "release"
            set_pane = "cut-release"
            set_provider = "claude"
            max_panes_per_window = 1

            [[rules]]
            cwd_prefix = "/Users/dev/infra"
            provider = "codex"
            set_session = "ops"
        "#;

        let cfg = RoutingConfig::parse_toml(raw).expect("parse toml");
        assert_eq!(cfg.max_panes_per_window, Some(3));
        assert_eq!(cfg.default_provider, Some(ProviderKind::Codex));
        assert_eq!(cfg.buckets.len(), 2);
        assert_eq!(
            cfg.buckets.get("deploy"),
            Some(&vec![
                "deploy".to_string(),
                "k8s".to_string(),
                "helm".to_string()
            ])
        );
        assert_eq!(
            cfg.buckets.get("db"),
            Some(&vec!["migration".to_string(), "postgres".to_string()])
        );
        assert_eq!(cfg.rules.len(), 2);
        assert_eq!(cfg.rules[0].project.as_deref(), Some("vapor"));
        assert_eq!(cfg.rules[0].set_window.as_deref(), Some("release"));
        assert_eq!(cfg.rules[0].set_pane.as_deref(), Some("cut-release"));
        assert_eq!(cfg.rules[0].set_provider, Some(ProviderKind::Claude));
        assert_eq!(cfg.rules[0].max_panes_per_window, Some(1));
        assert_eq!(cfg.rules[1].cwd_prefix.as_deref(), Some("/Users/dev/infra"));
        assert_eq!(cfg.rules[1].provider, Some(ProviderKind::Codex));
        assert_eq!(cfg.rules[1].set_session.as_deref(), Some("ops"));
    }

    #[test]
    fn parses_json_and_roundtrips() {
        let json = r#"{
            "max_panes_per_window": 4,
            "default_provider": "antigravity",
            "buckets": {
                "perf": ["bench", "flamegraph"]
            },
            "rules": [
                {
                    "project": "vapor",
                    "prompt_contains": ["bench"],
                    "set_window": "perf",
                    "set_provider": "codex"
                }
            ]
        }"#;

        let cfg = RoutingConfig::parse_json(json).expect("parse json");
        assert_eq!(cfg.max_panes_per_window, Some(4));
        assert_eq!(cfg.default_provider, Some(ProviderKind::Antigravity));
        assert_eq!(cfg.buckets.len(), 1);
        assert_eq!(cfg.rules.len(), 1);
        assert_eq!(cfg.rules[0].set_window.as_deref(), Some("perf"));

        let serialized = serde_json::to_string(&cfg).expect("serialize");
        let reparsed = RoutingConfig::parse_json(&serialized).expect("reparse");
        assert_eq!(cfg, reparsed);
    }

    #[test]
    fn rejects_invalid_toml_and_zero_pane_cap() {
        assert!(RoutingConfig::parse_toml("max_panes_per_window = 0").is_err());
        assert!(RoutingConfig::parse_toml("default_provider = \"unknown\"").is_err());
        assert!(RoutingConfig::parse_toml("[unknown_section]\na = \"b\"").is_err());
        assert!(RoutingConfig::parse_toml("[[rules]\nproject = \"x\"").is_err());
        assert!(RoutingConfig::parse_json(r#"{"max_panes_per_window": 0}"#).is_err());
    }

    #[test]
    fn rule_matching_is_case_insensitive_and_first_match_wins() {
        let cfg = RoutingConfig {
            rules: vec![
                RoutingRule {
                    project: Some("Vapor".to_string()),
                    prompt_contains: vec!["deploy".to_string(), "release".to_string()],
                    set_window: Some("release".to_string()),
                    ..Default::default()
                },
                RoutingRule {
                    project: Some("vapor".to_string()),
                    set_window: Some("fallback".to_string()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let m1 = cfg
            .matching_rule(
                "vapor",
                "/Users/dev/src/vapor",
                "please DEPLOY now",
                Some(ProviderKind::Claude),
            )
            .expect("first rule should match");
        assert_eq!(m1.set_window.as_deref(), Some("release"));

        let m2 = cfg
            .matching_rule(
                "vapor",
                "/Users/dev/src/vapor",
                "fix typo",
                Some(ProviderKind::Claude),
            )
            .expect("second rule should match");
        assert_eq!(m2.set_window.as_deref(), Some("fallback"));

        assert!(
            cfg.matching_rule("rex", "/Users/dev/src/rex", "deploy", None)
                .is_none()
        );
    }
    #[test]
    fn unsupported_and_duplicate_policy_keys_are_rejected() {
        for raw in [
            "max_panes_per_window = 2\nmax_panes_per_window = 3",
            "[[rules]]\nset_account = 'unused'",
            "[[rules]]\nset_host = 'unused'",
            "[[rules]]\nset_window = 'a'\nset_window = 'b'",
        ] {
            assert!(RoutingConfig::parse_toml(raw).is_err(), "accepted {raw}");
        }
        assert!(RoutingConfig::parse_json(r#"{"rules":[{"set_host":"unused"}]}"#).is_err());
    }

    #[test]
    fn cwd_prefix_matches_path_components() {
        let rule = RoutingRule {
            cwd_prefix: Some("/home/dev/app/".into()),
            ..Default::default()
        };
        assert!(rule.matches("app", "/home/dev/app", "task", None));
        assert!(rule.matches("app", "/home/dev/app/src", "task", None));
        assert!(!rule.matches("app", "/home/dev/application", "task", None));
    }
}
