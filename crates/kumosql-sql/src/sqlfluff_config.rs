//! Reading a project's `.sqlfluff` for `kumosql format` and `kumosql fix`.
//!
//! [`SqlfluffConfig`] holds one or more `.sqlfluff` files layered root first (the nearest file
//! wins, key by key). [`SqlfluffConfig::format_settings`] turns them into the
//! [`FormatPreferences`] the formatter honors, and lists, by rule name, every configured rule or
//! setting the formatter cannot honor ([`NotHonored`]) so that nothing is ignored silently.
//! [`SqlfluffConfig::fix_settings`] does the same for the codes `fix` applies.
//!
//! Honored: `dialect` (only `bigquery` is understood), `rules`, `exclude_rules`,
//! `max_line_length`, `indent_unit`, `tab_space_size`, the `capitalisation_policy` of the keyword,
//! function, literal and type rules (`consistent`, `upper`, `lower`, `capitalise`), comma and
//! operator line position, and the default values of the other layout settings.
//!
//! A project that has a `.sqlfluff` is formatted with SQLFluff's own defaults for every key it
//! leaves out (`consistent` capitalisation, four-space indents). Without any file the KumoSQL
//! defaults of [`FormatPreferences::default`] apply.
//!
//! The file is parsed as the INI SQLFluff reads: `[section]` headers, `key = value` or
//! `key: value`, `#` and `;` comments, and indented continuation lines. Nothing is evaluated.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::formatting::{
    format_rules, CommaPosition, FormatPreferences, FormatRule, IndentUnit, KeywordCase,
};

type Ini = BTreeMap<String, BTreeMap<String, String>>;

/// A configured rule or setting that cannot be honored.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct NotHonored {
    /// The rule name or code as written (`capitalisation.identifiers`, `AL01`) or `dialect`.
    pub rule: String,
    /// The setting of that rule, when only a setting is not honored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setting: Option<String>,
    pub reason: String,
}

fn not_honored(rule: &str, setting: Option<&str>, reason: &str) -> NotHonored {
    NotHonored {
        rule: rule.to_string(),
        setting: setting.map(str::to_string),
        reason: reason.to_string(),
    }
}

/// What `kumosql format` does with a project's configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct FormatSettings {
    /// The preferences to format with. `rules` holds the active rule codes.
    pub preferences: FormatPreferences,
    /// Names of the rules that will be applied (`layout.indent`, `capitalisation.keywords`).
    pub active: Vec<String>,
    pub not_honored: Vec<NotHonored>,
}

/// What `kumosql fix` does with a project's configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixSettings {
    /// The SQLFluff codes to fix, in the order `fix` applies them.
    pub codes: Vec<String>,
    pub not_honored: Vec<NotHonored>,
}

/// The fix rules: code, name, group.
const FIX_RULES: &[(&str, &str, &str)] = &[
    ("RF02", "references.qualification", "references"),
    ("ST09", "structure.join_condition_order", "structure"),
    ("AM04", "ambiguous.column_count", "ambiguous"),
    ("AM06", "ambiguous.column_references", "ambiguous"),
    ("ST03", "structure.unused_cte", "structure"),
    ("ST11", "structure.unused_join", "structure"),
    ("AM05", "ambiguous.join", "ambiguous"),
    ("ST05", "structure.subquery", "structure"),
];

const CP02_REASON: &str = "re-casing unquoted identifiers can change which table or column a BigQuery name refers to, so kumosql never does it";

/// Layered `.sqlfluff` files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SqlfluffConfig {
    ini: Ini,
    layers: usize,
}

fn parse_ini(text: &str, into: &mut Ini) {
    let mut section = String::new();
    let mut last_key: Option<String> = None;
    for raw in text.trim_start_matches('\u{feff}').lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        let indented = raw.starts_with(' ') || raw.starts_with('\t');
        if indented {
            if let Some(key) = &last_key {
                let value = strip_inline_comment(trimmed);
                if let Some(slot) = into.get_mut(&section).and_then(|s| s.get_mut(key)) {
                    slot.push('\n');
                    slot.push_str(value);
                }
                continue;
            }
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed[1..trimmed.len() - 1].trim().to_ascii_lowercase();
            into.entry(section.clone()).or_default();
            last_key = None;
            continue;
        }
        let split = trimmed.find(['=', ':']);
        let (key, value) = match split {
            Some(i) => (
                trimmed[..i].trim(),
                strip_inline_comment(trimmed[i + 1..].trim()),
            ),
            None => (trimmed, ""),
        };
        let key = key.to_ascii_lowercase();
        into.entry(section.clone())
            .or_default()
            .insert(key.clone(), value.to_string());
        last_key = Some(key);
    }
}

fn strip_inline_comment(value: &str) -> &str {
    let bytes = value.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if (*b == b'#' || *b == b';') && i > 0 && bytes[i - 1].is_ascii_whitespace() {
            return value[..i].trim_end();
        }
    }
    value
}

fn truthy(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

fn list(value: &str) -> Vec<String> {
    value
        .split([',', '\n'])
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect()
}

fn case_policy(value: &str) -> Option<KeywordCase> {
    match value.trim().to_ascii_lowercase().as_str() {
        "consistent" => Some(KeywordCase::Consistent),
        "upper" => Some(KeywordCase::Upper),
        "lower" => Some(KeywordCase::Lower),
        "capitalise" | "capitalize" => Some(KeywordCase::Capitalise),
        _ => None,
    }
}

impl SqlfluffConfig {
    /// Layer the texts of `.sqlfluff` files, the one nearest the root first.
    pub fn from_layers(texts: &[&str]) -> Self {
        let mut ini = Ini::new();
        for text in texts {
            parse_ini(text, &mut ini);
        }
        SqlfluffConfig {
            ini,
            layers: texts.len(),
        }
    }

    /// Whether any file was read.
    pub fn is_present(&self) -> bool {
        self.layers > 0
    }

    fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.ini
            .get(section)
            .and_then(|s| s.get(key))
            .map(String::as_str)
    }

    fn rules_setting(&self) -> Option<Vec<String>> {
        self.get("sqlfluff", "rules")
            .map(list)
            .filter(|l| !l.is_empty())
    }

    fn excluded(&self) -> Vec<String> {
        self.get("sqlfluff", "exclude_rules")
            .map(list)
            .unwrap_or_default()
    }

    fn not_default_dialect(&self) -> Option<NotHonored> {
        let dialect = self.get("sqlfluff", "dialect")?.trim().to_ascii_lowercase();
        (!dialect.is_empty() && dialect != "bigquery").then(|| {
            not_honored(
                "dialect",
                None,
                &format!("kumosql parses GoogleSQL (bigquery), not `{dialect}`"),
            )
        })
    }

    /// The settings `kumosql format` applies, with every configured rule it cannot honor.
    pub fn format_settings(&self) -> FormatSettings {
        if !self.is_present() {
            let mut preferences = FormatPreferences::default();
            let codes = expand_all(&preferences.rules);
            preferences.rules = codes.iter().map(|c| c.to_string()).collect();
            return FormatSettings {
                active: names_of(&codes),
                preferences,
                not_honored: Vec::new(),
            };
        }
        let rules = format_rules();
        let mut nh: BTreeSet<NotHonored> = BTreeSet::new();
        if let Some(n) = self.not_default_dialect() {
            nh.insert(n);
        }
        // ---- which rules
        let mut selected: BTreeSet<&'static str> = BTreeSet::new();
        let mut cp02_configured = self
            .ini
            .contains_key("sqlfluff:rules:capitalisation.identifiers")
            || self.ini.contains_key("sqlfluff:rules:cp02");
        match self.rules_setting() {
            None => {
                selected.extend(rules.iter().map(|r| r.code).filter(|c| *c != "CP02"));
            }
            Some(tokens) => {
                for token in &tokens {
                    let codes = expand(token);
                    if codes.is_empty() {
                        nh.insert(not_honored(
                            token,
                            None,
                            "kumosql format applies only the LT01 to LT15 layout rules and the CP01 to CP05 capitalisation rules; use `kumosql fix` for the structure and ambiguity rules",
                        ));
                    }
                    cp02_configured |= codes.contains(&"CP02");
                    selected.extend(codes);
                }
            }
        }
        let mut excluded: BTreeSet<&'static str> = BTreeSet::new();
        for token in self.excluded() {
            excluded.extend(expand(&token));
        }
        if cp02_configured && !excluded.contains("CP02") {
            nh.insert(not_honored("capitalisation.identifiers", None, CP02_REASON));
        }
        selected.remove("CP02");
        // ---- numbers and units
        let sections = ["sqlfluff:indentation", "sqlfluff:rules", "sqlfluff"];
        let lookup = |key: &str| -> Option<&str> { sections.iter().find_map(|s| self.get(s, key)) };
        let mut preferences = FormatPreferences {
            max_line_length: 80,
            indent_unit: IndentUnit::Space,
            tab_space_size: 4,
            keyword_case: KeywordCase::Consistent,
            function_case: Some(KeywordCase::Consistent),
            literal_case: Some(KeywordCase::Consistent),
            type_case: Some(KeywordCase::Consistent),
            comma_position: CommaPosition::Trailing,
            ..FormatPreferences::default()
        };
        let mut long_lines_off = false;
        if let Some(v) = lookup("max_line_length") {
            match v.trim().parse::<usize>() {
                Ok(0) => long_lines_off = true,
                Ok(n) if (20..=500).contains(&n) => preferences.max_line_length = n,
                _ => {
                    nh.insert(not_honored(
                        "layout.long_lines",
                        Some("max_line_length"),
                        "kumosql supports 0 (off) or 20 to 500; 80 is used",
                    ));
                }
            }
        }
        if let Some(v) = lookup("tab_space_size") {
            match v.trim().parse::<usize>() {
                Ok(n) if (1..=8).contains(&n) => preferences.tab_space_size = n,
                _ => {
                    nh.insert(not_honored(
                        "layout.indent",
                        Some("tab_space_size"),
                        "kumosql supports 1 to 8; 4 is used",
                    ));
                }
            }
        }
        if let Some(v) = lookup("indent_unit") {
            match v.trim().to_ascii_lowercase().as_str() {
                "space" => {}
                "tab" => preferences.indent_unit = IndentUnit::Tab,
                _ => {
                    nh.insert(not_honored(
                        "layout.indent",
                        Some("indent_unit"),
                        "kumosql supports `space` and `tab`; `space` is used",
                    ));
                }
            }
        }
        if long_lines_off {
            selected.remove("LT05");
        }
        for code in &excluded {
            selected.remove(code);
        }
        let active_on = |code: &str| selected.contains(code);
        // ---- per rule sections
        let mut leading_comma = None;
        for (section, keys) in &self.ini {
            let Some(id) = section.strip_prefix("sqlfluff:rules:") else {
                continue;
            };
            let known = rules
                .iter()
                .find(|r| r.code.eq_ignore_ascii_case(id) || r.name.eq_ignore_ascii_case(id));
            let Some(rule) = known else {
                let skipped = self.excluded().iter().any(|e| e.eq_ignore_ascii_case(id));
                if !skipped {
                    nh.insert(not_honored(
                        id,
                        None,
                        "kumosql format does not implement this rule",
                    ));
                }
                continue;
            };
            if !active_on(rule.code) {
                continue;
            }
            for (key, value) in keys {
                if value.trim().is_empty() {
                    continue;
                }
                let mut report = |reason: &str| {
                    nh.insert(not_honored(rule.name, Some(key), reason));
                };
                match (rule.code, key.as_str()) {
                    (
                        "CP01" | "CP03" | "CP04" | "CP05",
                        "capitalisation_policy" | "extended_capitalisation_policy",
                    ) => match case_policy(value) {
                        Some(case) => match rule.code {
                            "CP01" => preferences.keyword_case = case,
                            "CP03" => preferences.function_case = Some(case),
                            "CP04" => preferences.literal_case = Some(case),
                            _ => preferences.type_case = Some(case),
                        },
                        None => report("kumosql supports consistent, upper, lower and capitalise"),
                    },
                    ("LT04", "comma_style") => match value.trim().to_ascii_lowercase().as_str() {
                        "trailing" => leading_comma = Some(false),
                        "leading" => leading_comma = Some(true),
                        _ => report("kumosql supports trailing and leading"),
                    },
                    ("LT03", "operator_new_lines") => {
                        if !value.trim().eq_ignore_ascii_case("before") {
                            report("kumosql puts a binary operator at the start of the next line");
                        }
                    }
                    ("LT09", "wildcard_policy") => {
                        if !value.trim().eq_ignore_ascii_case("single") {
                            report("kumosql supports only the `single` wildcard policy");
                        }
                    }
                    ("LT05", "ignore_comment_lines" | "ignore_comment_clauses") => {
                        if truthy(value) != Some(false) {
                            report("long comment lines are not exempted");
                        }
                    }
                    _ => report("kumosql does not read this setting"),
                }
            }
        }
        // ---- layout and indentation sections
        for (section, keys) in &self.ini {
            if let Some(kind) = section.strip_prefix("sqlfluff:layout:type:") {
                for (key, value) in keys {
                    let v = value.trim().to_ascii_lowercase();
                    match (kind, key.as_str(), v.as_str()) {
                        ("comma", "line_position", "trailing" | "leading") => {
                            leading_comma = Some(v == "leading");
                        }
                        ("comma", "spacing_before", "touch") => {}
                        ("binary_operator" | "comparison_operator", "line_position", "leading") => {
                        }
                        _ => {
                            let (name, code) = if key.starts_with("spacing") {
                                ("layout.spacing", "LT01")
                            } else if matches!(kind, "binary_operator" | "comparison_operator") {
                                ("layout.operators", "LT03")
                            } else if kind == "comma" {
                                ("layout.commas", "LT04")
                            } else {
                                ("layout.keyword_newline", "LT14")
                            };
                            if active_on(code) {
                                nh.insert(not_honored(
                                    name,
                                    Some(&format!("layout:type:{kind}.{key}")),
                                    "kumosql applies SQLFluff's default layout for this element",
                                ));
                            }
                        }
                    }
                }
            } else if let Some(kind) = section.strip_prefix("sqlfluff:layout:") {
                if active_on("LT01") || active_on("LT02") {
                    for key in keys.keys() {
                        nh.insert(not_honored(
                            "layout.spacing",
                            Some(&format!("layout:{kind}.{key}")),
                            "kumosql applies SQLFluff's default layout for this element",
                        ));
                    }
                }
            }
        }
        if let Some(keys) = self.ini.get("sqlfluff:indentation") {
            const DEFAULTS: &[(&str, &str)] = &[
                ("indented_joins", "false"),
                ("indented_ctes", "false"),
                ("indented_using_on", "true"),
                ("indented_on_contents", "true"),
                ("indented_then", "true"),
                ("indented_then_contents", "true"),
                ("allow_implicit_indents", "false"),
                ("template_blocks_indent", "true"),
                ("skip_indentation_in", "script_content"),
                ("trailing_comments", "before"),
            ];
            for (key, value) in keys {
                if matches!(key.as_str(), "indent_unit" | "tab_space_size") {
                    continue;
                }
                let default = DEFAULTS.iter().find(|(k, _)| k == key).map(|(_, d)| *d);
                let v = value.trim().to_ascii_lowercase();
                let same = match default {
                    Some(d) if d == "true" || d == "false" => {
                        truthy(&v).map(|b| b.to_string()) == Some(d.to_string())
                    }
                    Some(d) => v == d,
                    None => false,
                };
                if !same && active_on("LT02") {
                    nh.insert(not_honored(
                        "layout.indent",
                        Some(key),
                        "kumosql indents with SQLFluff's default for this setting",
                    ));
                }
            }
        }
        preferences.comma_position = if leading_comma == Some(true) {
            CommaPosition::Leading
        } else {
            CommaPosition::Trailing
        };
        let codes: Vec<&'static str> = rules
            .iter()
            .map(|r| r.code)
            .filter(|c| selected.contains(c))
            .collect();
        preferences.rules = codes.iter().map(|c| c.to_string()).collect();
        preferences.exclude_rules = Vec::new();
        FormatSettings {
            active: names_of(&codes),
            preferences,
            not_honored: nh.into_iter().collect(),
        }
    }

    /// The codes `kumosql fix` applies with no `--rule`, and the rules it cannot honor.
    pub fn fix_settings(&self) -> FixSettings {
        let mut nh: BTreeSet<NotHonored> = BTreeSet::new();
        let mut chosen: BTreeSet<&'static str> = BTreeSet::new();
        match self.rules_setting() {
            None => chosen.extend(FIX_RULES.iter().map(|r| r.0)),
            Some(tokens) => {
                for token in tokens {
                    let t = token.to_ascii_lowercase();
                    let hits: Vec<&'static str> = FIX_RULES
                        .iter()
                        .filter(|(c, n, g)| {
                            t == "all"
                                || c.eq_ignore_ascii_case(&t)
                                || *n == t
                                || *g == t
                                || n.starts_with(&format!("{t}."))
                        })
                        .map(|r| r.0)
                        .collect();
                    if hits.is_empty() {
                        let reason = if expand(&token).is_empty() {
                            "kumosql fix applies only RF02, ST09, AM04, AM06, ST03, ST11, AM05 and ST05"
                        } else {
                            "this rule is applied by `kumosql format`, not `kumosql fix`"
                        };
                        nh.insert(not_honored(&token, None, reason));
                    }
                    chosen.extend(hits);
                }
            }
        }
        for token in self.excluded() {
            let t = token.to_ascii_lowercase();
            for (c, n, g) in FIX_RULES {
                if c.eq_ignore_ascii_case(&t)
                    || *n == t
                    || *g == t
                    || n.starts_with(&format!("{t}."))
                {
                    chosen.remove(c);
                }
            }
        }
        if let Some(n) = self.not_default_dialect() {
            nh.insert(n);
        }
        FixSettings {
            codes: FIX_RULES
                .iter()
                .map(|r| r.0)
                .filter(|c| chosen.contains(c))
                .map(str::to_string)
                .collect(),
            not_honored: nh.into_iter().collect(),
        }
    }
}

/// The formatting-rule codes a rules-setting token selects (`all`, `core`, a group, a code, a
/// name or a name prefix).
fn expand(token: &str) -> Vec<&'static str> {
    let t = token.trim().to_ascii_lowercase();
    format_rules()
        .iter()
        .filter(|r: &&FormatRule| {
            t == "all"
                || r.code.eq_ignore_ascii_case(&t)
                || r.name == t
                || r.groups.iter().any(|g| *g == t)
                || r.name.starts_with(&format!("{t}."))
        })
        .map(|r| r.code)
        .collect()
}

fn expand_all(tokens: &[String]) -> Vec<&'static str> {
    let mut codes: Vec<&'static str> = Vec::new();
    for token in tokens {
        for code in expand(token) {
            if !codes.contains(&code) {
                codes.push(code);
            }
        }
    }
    // CP02 re-cases identifiers and is only ever run when named.
    codes.retain(|c| *c != "CP02");
    codes.sort_unstable();
    codes
}

fn names_of(codes: &[&str]) -> Vec<String> {
    format_rules()
        .iter()
        .filter(|r| codes.contains(&r.code))
        .map(|r| r.name.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formatting::format_sql;

    fn config(text: &str) -> SqlfluffConfig {
        SqlfluffConfig::from_layers(&[text])
    }

    fn names(settings: &FormatSettings) -> Vec<(String, Option<String>)> {
        settings
            .not_honored
            .iter()
            .map(|n| (n.rule.clone(), n.setting.clone()))
            .collect()
    }

    #[test]
    fn no_file_means_the_kumosql_defaults_without_identifier_recasing() {
        let s = SqlfluffConfig::default().format_settings();
        assert_eq!(s.preferences.keyword_case, KeywordCase::Upper);
        assert_eq!(s.preferences.tab_space_size, 2);
        assert!(!s.preferences.rules.contains(&"CP02".to_string()));
        assert!(s.preferences.rules.contains(&"LT05".to_string()));
        assert!(s.not_honored.is_empty());
    }

    #[test]
    fn a_file_uses_sqlfluffs_own_defaults_for_what_it_leaves_out() {
        let s = config("[sqlfluff]\ndialect = bigquery\n").format_settings();
        let p = &s.preferences;
        assert_eq!(p.keyword_case, KeywordCase::Consistent);
        assert_eq!(p.function_case, Some(KeywordCase::Consistent));
        assert_eq!((p.tab_space_size, p.max_line_length), (4, 80));
        assert_eq!(p.indent_unit, IndentUnit::Space);
        assert!(s.not_honored.is_empty());
    }

    #[test]
    fn settings_are_read_from_every_section_sqlfluff_uses() {
        let s = config(
            "# comment\n[sqlfluff]\nmax_line_length = 100 # inline\nexclude_rules = LT05,\n    AL09\n\
             [sqlfluff:indentation]\nindent_unit = tab\ntab_space_size = 3\n\
             [sqlfluff:rules:capitalisation.keywords]\ncapitalisation_policy = lower\n\
             [sqlfluff:rules:CP03]\nextended_capitalisation_policy = capitalise\n\
             [sqlfluff:rules:capitalisation.literals]\ncapitalisation_policy: upper\n\
             [sqlfluff:rules:capitalisation.types]\nextended_capitalisation_policy = lower\n\
             [sqlfluff:layout:type:comma]\nline_position = leading\n",
        )
        .format_settings();
        let p = &s.preferences;
        assert_eq!(p.max_line_length, 100);
        assert_eq!((p.indent_unit, p.tab_space_size), (IndentUnit::Tab, 3));
        assert_eq!(p.keyword_case, KeywordCase::Lower);
        assert_eq!(p.function_case, Some(KeywordCase::Capitalise));
        assert_eq!(p.literal_case, Some(KeywordCase::Upper));
        assert_eq!(p.type_case, Some(KeywordCase::Lower));
        assert_eq!(p.comma_position, CommaPosition::Leading);
        assert!(!p.rules.contains(&"LT05".to_string()));
        assert!(s.not_honored.is_empty(), "{:?}", s.not_honored);
    }

    #[test]
    fn nearer_files_win_key_by_key() {
        let s = SqlfluffConfig::from_layers(&[
            "[sqlfluff:indentation]\ntab_space_size = 4\nindent_unit = tab\n",
            "[sqlfluff:indentation]\ntab_space_size = 2\n",
        ])
        .format_settings();
        assert_eq!(s.preferences.tab_space_size, 2);
        assert_eq!(s.preferences.indent_unit, IndentUnit::Tab);
    }

    #[test]
    fn rules_that_cannot_be_honored_are_named() {
        let s = config(
            "[sqlfluff]\ndialect = snowflake\nrules = layout, capitalisation, AL01, structure.unused_cte\n\
             [sqlfluff:rules:capitalisation.keywords]\ncapitalisation_policy = pascal\nignore_words = foo\n\
             [sqlfluff:rules:aliasing.table]\naliasing = explicit\n\
             [sqlfluff:indentation]\nindented_joins = True\nindented_using_on = True\ntab_space_size = 40\n\
             [sqlfluff:layout:type:binary_operator]\nline_position = trailing\n\
             [sqlfluff:layout:type:comma]\nspacing_before = single\n",
        )
        .format_settings();
        assert_eq!(
            names(&s),
            vec![
                ("AL01".into(), None),
                ("aliasing.table".into(), None),
                ("capitalisation.identifiers".into(), None),
                (
                    "capitalisation.keywords".into(),
                    Some("capitalisation_policy".into())
                ),
                (
                    "capitalisation.keywords".into(),
                    Some("ignore_words".into())
                ),
                ("dialect".into(), None),
                ("layout.indent".into(), Some("indented_joins".into())),
                ("layout.indent".into(), Some("tab_space_size".into())),
                (
                    "layout.operators".into(),
                    Some("layout:type:binary_operator.line_position".into())
                ),
                (
                    "layout.spacing".into(),
                    Some("layout:type:comma.spacing_before".into())
                ),
                ("structure.unused_cte".into(), None),
            ]
        );
        // A bad value is reported and the default stays.
        assert_eq!(s.preferences.tab_space_size, 4);
        assert_eq!(s.preferences.keyword_case, KeywordCase::Consistent);
    }

    #[test]
    fn identifier_recasing_is_refused_when_selected_but_not_when_excluded() {
        let selected = config("[sqlfluff]\nrules = capitalisation\n").format_settings();
        assert_eq!(
            names(&selected),
            vec![("capitalisation.identifiers".into(), None)]
        );
        assert!(!selected.preferences.rules.contains(&"CP02".to_string()));
        let excluded = config(
            "[sqlfluff]\nexclude_rules = CP02\n[sqlfluff:rules:capitalisation.identifiers]\nextended_capitalisation_policy = lower\n",
        )
        .format_settings();
        assert!(excluded.not_honored.is_empty());
    }

    #[test]
    fn a_rule_the_project_excludes_is_not_reported() {
        let s = config(
            "[sqlfluff]\nexclude_rules = aliasing.table, LT05\n[sqlfluff:rules:aliasing.table]\naliasing = explicit\n[sqlfluff:rules:layout.long_lines]\nignore_comment_lines = True\n",
        )
        .format_settings();
        assert!(s.not_honored.is_empty(), "{:?}", s.not_honored);
    }

    #[test]
    fn max_line_length_zero_turns_reflow_off() {
        let s = config("[sqlfluff]\nmax_line_length = 0\n").format_settings();
        assert!(!s.preferences.rules.contains(&"LT05".to_string()));
        assert!(s.not_honored.is_empty());
    }

    #[test]
    fn each_capitalisation_rule_has_its_own_policy() {
        let s = config(
            "[sqlfluff:rules:capitalisation.keywords]\ncapitalisation_policy = upper\n\
             [sqlfluff:rules:capitalisation.functions]\nextended_capitalisation_policy = lower\n\
             [sqlfluff:rules:capitalisation.literals]\ncapitalisation_policy = lower\n\
             [sqlfluff:rules:capitalisation.types]\nextended_capitalisation_policy = lower\n",
        )
        .format_settings();
        let out = format_sql(
            "select COALESCE(a, null) as x, cast(b as STRING) as y, TRUE from t",
            &s.preferences,
        )
        .unwrap();
        let flat = out.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains("SELECT coalesce(a, null) AS x, cast(b AS string) AS y, true FROM"),
            "{out}"
        );
    }

    #[test]
    fn fix_settings_follow_rules_and_exclusions() {
        let all = SqlfluffConfig::default().fix_settings();
        assert_eq!(all.codes.len(), 8);
        let some =
            config("[sqlfluff]\nrules = AM05, structure, LT01, core\nexclude_rules = ST09, ST03\n")
                .fix_settings();
        assert_eq!(some.codes, vec!["ST11", "AM05", "ST05"]);
        let named: Vec<&str> = some.not_honored.iter().map(|n| n.rule.as_str()).collect();
        assert_eq!(named, vec!["LT01", "core"]);
        let none = config("[sqlfluff]\nrules = LT01\n").fix_settings();
        assert!(none.codes.is_empty());
    }
}
