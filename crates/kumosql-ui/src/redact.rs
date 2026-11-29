//! Replace names with stable placeholders so a log can be pasted without revealing them.
//!
//! Mirrors `kumosql.redact`. Repository URLs, branches, GCP projects, datasets, tables, model
//! names, file paths, e-mail addresses, the user name and the home folder become placeholders such
//! as `repo#1`, `project#2`, `model#417`, `file#88` and `user~`. The same value gets the same
//! placeholder for the whole session, so a sequence of lines can still be followed.
//!
//! The placeholder-to-real map is written to `redaction-map.json` in the local data folder (the
//! last [`KEEP_SESSIONS`] sessions are kept). It is private: never part of a diagnostics report.
//! `kumosql ui --lookup model#417` reads it ([`lookup`]).
//!
//! Name redaction is on by default. `kumosql ui --no-redact` (or `KUMOSQL_NO_REDACT=1`) turns it
//! off for **local logs** ([`Redactor::reference`], [`Redactor::scrub`]); credentials are always
//! removed ([`sanitize_credentials`]), and anything meant to be shared (the diagnostics report,
//! `kumosql ui --diagnose-repo`) is scrubbed regardless ([`Redactor::scrub_always`]).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::{Captures, Regex};
use serde_json::{json, Value};

/// The private map's file name, in the local data folder.
pub const MAP_NAME: &str = "redaction-map.json";
/// Sessions of placeholders kept in the map.
pub const KEEP_SESSIONS: usize = 5;
const MIN_LENGTH: usize = 3;
const WRITE_EVERY: Duration = Duration::from_secs(2);

/// Names that are also words KumoSQL writes in its own messages; registering them would garble the log.
const COMMON: &[&str] = &[
    "model",
    "file",
    "repo",
    "project",
    "dataset",
    "table",
    "failed",
    "error",
    "step",
    "load",
    "git",
    "main",
    "master",
    "head",
    "start",
    "done",
    "the",
    "and",
    "for",
    "with",
    "path",
    "name",
    "none",
    "true",
    "false",
    "stage",
    "repository",
    "branch",
    "query",
    "graph",
    "files",
    "models",
    "info",
    "warn",
    "data",
    "cache",
];
const KEEP_BRANCHES: &[&str] = &["main", "master", "develop", "dev", "trunk", "head"];

macro_rules! regex {
    ($pattern:expr) => {{
        static CELL: OnceLock<Regex> = OnceLock::new();
        CELL.get_or_init(|| Regex::new($pattern).expect("a valid pattern"))
    }};
}

/// Whether `KUMOSQL_NO_REDACT` asks for real names in local logs.
pub fn no_redact_from_env() -> bool {
    std::env::var("KUMOSQL_NO_REDACT")
        .map(|v| matches!(v.trim().to_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

// ------------------------------------------------------------------------ credentials

/// Drop URL authority userinfo without parsing or re-emitting a possibly malformed URL. An SSH
/// login name (`ssh://git@host`) is not a secret; a password after `:` or HTTP(S) userinfo is.
pub fn strip_url_userinfo(url: &str) -> String {
    regex!(r"(?i)(\b[a-z][a-z0-9+.-]*://)([^/\s?#]*@)")
        .replace_all(url, |m: &Captures| {
            let scheme = m[1].to_lowercase();
            if (scheme == "ssh://" || scheme == "git://") && !m[2].contains(':') {
                m[0].to_string()
            } else {
                m[1].to_string()
            }
        })
        .into_owned()
}

/// Remove credential material: URL userinfo, tokens, `password=...` style assignments and private
/// keys. Always applied, whatever the redaction setting.
pub fn sanitize_credentials(text: &str) -> String {
    let text = strip_url_userinfo(text);
    let text = regex!(
        r"(?s)-----BEGIN (?:[A-Z0-9 ]* )?PRIVATE KEY-----.*?(?:-----END (?:[A-Z0-9 ]* )?PRIVATE KEY-----|$)"
    )
    .replace_all(&text, "secret~");
    let text = regex!(concat!(
        r"(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{16,}",
        r"|ya29\.[A-Za-z0-9._-]{20,}|AIza[A-Za-z0-9_-]{30,}|eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{5,}",
        r"|(?i:bearer)\s+[A-Za-z0-9._~+/=-]{12,}"
    ))
    .replace_all(&text, "secret~");
    regex!(concat!(
        r#"(?i)\b(password|passwd|token|secret|api[_-]?key|access[_-]?(?:key|token)|refresh[_-]?token|client[_-]?secret|private[_-]?key|authorization)"#,
        r#"(["']?\s*[=:]\s*)((?:basic|bearer|token)\s+)?("(?:\\.|[^"\\])*(?:"|$)|'(?:\\.|''|[^'\\])*(?:'|$)|[^\s,;&'"]+)"#
    ))
    .replace_all(&text, |m: &Captures| {
        // a value already withheld as `<...>` is left alone
        if m[4].starts_with('<') {
            m[0].to_string()
        } else {
            format!("{}{}secret~", &m[1], &m[2])
        }
    })
    .into_owned()
}

// ------------------------------------------------------------------------ the redactor

#[derive(Default)]
struct Inner {
    counts: HashMap<String, usize>,
    /// `(kind, value)` -> placeholder, in registration order.
    by_value: Vec<((String, String), String)>,
    lookup: HashMap<(String, String), usize>,
    /// Exact replacement: value -> placeholder.
    known: HashMap<String, String>,
    /// `known` sorted longest first, built when needed.
    ordered: Option<Vec<(String, String)>>,
    /// The value each placeholder stands for (the private map).
    primary: Vec<(String, String, String)>,
    dirty: bool,
    last_write: Option<Instant>,
    folder: Option<PathBuf>,
    safe_prefixes: Vec<(String, String)>,
    /// The pattern of each safe prefix, built when first needed.
    prefix_patterns: HashMap<String, Regex>,
}

/// Placeholders for names, a scrubber for text and the private map behind both.
pub struct Redactor {
    enabled: AtomicBool,
    session: String,
    started: String,
    home: String,
    username: String,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redactor")
            .field("enabled", &self.enabled())
            .field("session", &self.session)
            .finish()
    }
}

impl Default for Redactor {
    fn default() -> Self {
        Redactor::new(true)
    }
}

impl Redactor {
    /// A redactor; `enabled` false shows real names in local logs (credentials are still removed).
    pub fn new(enabled: bool) -> Self {
        let home = dirs_home().unwrap_or_default();
        let user = ["USERNAME", "USER", "LOGNAME"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
            .or_else(|| {
                home.trim_end_matches(['\\', '/'])
                    .rsplit(['\\', '/'])
                    .next()
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let username = if user.chars().count() >= MIN_LENGTH && !is_common(&user) {
            user
        } else {
            String::new()
        };
        let mut safe_prefixes = Vec::new();
        if let Some(dir) = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.display().to_string()))
        {
            safe_prefixes.push((dir, "kumosql".to_string()));
        }
        safe_prefixes.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
        Redactor {
            enabled: AtomicBool::new(enabled),
            session: format!("{:04x}", rand::random::<u16>()),
            started: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            home,
            username,
            inner: Mutex::new(Inner {
                safe_prefixes,
                ..Inner::default()
            }),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The local data folder (and what lives in it) is KumoSQL's own, so its sub-paths stay
    /// readable, and the private map is written there.
    pub fn set_data_folder(&self, folder: &Path) {
        let mut inner = self.lock();
        inner.safe_prefixes.retain(|(_, token)| token != "data");
        inner
            .safe_prefixes
            .push((folder.display().to_string(), "data".to_string()));
        inner
            .safe_prefixes
            .sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
        let moved = inner.folder.as_deref() != Some(folder);
        inner.folder = Some(folder.to_path_buf());
        if moved && !inner.primary.is_empty() {
            inner.dirty = true;
        }
    }

    /// A folder KumoSQL owns (its git cache): paths under it stay readable as `<token>/...`.
    pub fn add_safe_prefix(&self, folder: &Path, token: &str) {
        let mut inner = self.lock();
        inner.safe_prefixes.retain(|(_, t)| t != token);
        inner
            .safe_prefixes
            .push((folder.display().to_string(), token.to_string()));
        inner
            .safe_prefixes
            .sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
    }

    // ---------- placeholders ----------

    /// The placeholder for `value` (registering it); the real text (credentials removed) when
    /// redaction is off. For names in local logs.
    pub fn reference(&self, kind: &str, value: &str) -> String {
        let text = sanitize_credentials(value);
        if text.is_empty() || !self.enabled() {
            return text;
        }
        self.placeholder(kind, &text)
    }

    /// The placeholder for `value`, registering it whatever the setting: for output that is always
    /// redacted (the `--diagnose-repo` report).
    pub fn placeholder(&self, kind: &str, value: &str) -> String {
        let text = sanitize_credentials(value).trim().to_string();
        if text.is_empty() {
            return text;
        }
        let mut inner = self.lock();
        let key = (kind.to_string(), text.clone());
        if let Some(&index) = inner.lookup.get(&key) {
            return inner.by_value[index].1.clone();
        }
        if kind == "branch" && KEEP_BRANCHES.contains(&text.to_lowercase().as_str()) {
            return text;
        }
        if let Some(known) = inner.known.get(&text) {
            return known.clone();
        }
        let number = inner.counts.get(kind).copied().unwrap_or(0) + 1;
        inner.counts.insert(kind.to_string(), number);
        let placeholder = make_placeholder(kind, number, &text);
        let index = inner.by_value.len();
        inner.by_value.push((key.clone(), placeholder.clone()));
        inner.lookup.insert(key, index);
        inner
            .primary
            .push((kind.to_string(), placeholder.clone(), text.clone()));
        if text.chars().count() >= MIN_LENGTH && !is_common(&text) {
            inner.known.insert(text.clone(), placeholder.clone());
            inner.ordered = None;
        }
        inner.dirty = true;
        if kind == "repo" {
            // the short name git reports ("owner/repo.git" -> "repo") is the same repository
            for derived in repo_names(&text) {
                if derived.chars().count() >= MIN_LENGTH
                    && !is_common(&derived)
                    && !inner.known.contains_key(&derived)
                {
                    inner.known.insert(derived.clone(), placeholder.clone());
                    inner.ordered = None;
                    let key = (kind.to_string(), derived);
                    let index = inner.by_value.len();
                    inner.by_value.push((key.clone(), placeholder.clone()));
                    inner.lookup.insert(key, index);
                }
            }
        }
        let due = match inner.last_write {
            Some(t) => t.elapsed() >= WRITE_EVERY,
            None => true,
        };
        drop(inner);
        if due {
            self.write_map();
        }
        placeholder
    }

    /// Remember private names so any later mention is replaced (no effect when redaction is off).
    pub fn register<S: AsRef<str>>(&self, kind: &str, values: &[S]) {
        if !self.enabled() {
            return;
        }
        for value in values {
            if !value.as_ref().trim().is_empty() {
                self.placeholder(kind, value.as_ref());
            }
        }
    }

    // ---------- scrubbing ----------

    /// Text for a local log: names replaced when redaction is on; credentials always removed.
    pub fn scrub(&self, text: &str) -> String {
        if self.enabled() {
            self.scrub_always(text)
        } else {
            sanitize_credentials(text)
        }
    }

    /// Text meant to be shared: names replaced whatever the setting. A failure to scrub withholds
    /// the text instead of leaking it.
    pub fn scrub_always(&self, text: &str) -> String {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.scrub_inner(text)))
            .unwrap_or_else(|_| "<log text withheld: redaction failed>".to_string())
    }

    fn scrub_inner(&self, text: &str) -> String {
        let text = regex!(r"\x1b\[[0-9;]*m").replace_all(text, "");
        // sqlglot-style errors append a copy of the SQL after "Line N, Col: M."; keep the position
        let text = regex!(r"(?s)(Line \d+, Col: \d+\.?)(?:\s.*)?$")
            .replace_all(&text, "$1 <SQL excerpt withheld>");
        let text = sanitize_credentials(&text);
        if is_data_payload(&text) {
            return "<data payload withheld>".to_string();
        }
        let text = regex!(r#"(?i)\b(?:https?|ssh|git|ftp|file)://[^\s'"`<>)\]]+"#)
            .replace_all(&text, |m: &Captures| self.url(&m[0]))
            .into_owned();
        let text = replace_guarded(
            regex!(r#"[A-Za-z0-9._-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}:[A-Za-z0-9._~/-][^\s'"`<>)]*"#),
            &text,
            |c| !c.is_some_and(|c| c.is_alphanumeric() || "_@./-".contains(c)),
            |m| self.url(m),
        );
        let text =
            regex!(r"(?i)\b(host(?:name)?\s+)([A-Za-z0-9][A-Za-z0-9-]*(?:\.[A-Za-z0-9-]+)+)")
                .replace_all(&text, |m: &Captures| {
                    format!("{}{}", &m[1], self.placeholder("host", &m[2]))
                })
                .into_owned();
        let text = regex!(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+")
            .replace_all(&text, |m: &Captures| self.placeholder("email", &m[0]))
            .into_owned();
        // KumoSQL's own folders first: they usually sit under the home folder
        let text = self.safe_forms(&text);
        let text = self.home_forms(&text);
        let path = r#"(?:[A-Za-z]:[\\/]|\\\\+|/)[^'"\r\n]*"#;
        let single = regex!(&format!("'({path})'"));
        let double = regex!(&format!("\"({path})\""));
        let text = single
            .replace_all(&text, |m: &Captures| format!("'{}'", self.path(&m[1])))
            .into_owned();
        let text = double
            .replace_all(&text, |m: &Captures| format!("\"{}\"", self.path(&m[1])))
            .into_owned();
        let text = replace_guarded(
            regex!(
                r#"(?:[A-Za-z]:[\\/]+|\\\\+[^\s\\/]+[\\/]+|~[\\/]+)(?:[^\s\\/'"`<>|:*?]+[\\/]+)*[^\s\\/'"`<>|:*?]*"#
            ),
            &text,
            |c| !c.is_some_and(|c| c.is_alphanumeric() || c == '_'),
            |m| self.path(m),
        );
        let text = replace_guarded(
            regex!(r#"(?:~|)/(?:[^\s/'"`<>:;,()\[\]{}|*?]+/)*[^\s/'"`<>:;,()\[\]{}|*?]*"#),
            &text,
            |c| !c.is_some_and(|c| c.is_alphanumeric() || "_:/.~$#>".contains(c)),
            |m| self.path(m),
        );
        let text = regex!(r"`([^`\n]{1,300})`")
            .replace_all(&text, |m: &Captures| {
                format!("`{}`", self.identifier(&m[1]))
            })
            .into_owned();
        let text = regex!(r"\b[a-z][a-z0-9]*(?:-[a-z0-9]+)+\.[A-Za-z_]\w*\.[A-Za-z_]\w*\b")
            .replace_all(&text, |m: &Captures| self.identifier(&m[0]))
            .into_owned();
        let text = self.replace_known(&text);
        if self.username.is_empty() {
            return text;
        }
        let user = Regex::new(&format!("(?i){}", regex::escape(&self.username)))
            .expect("an escaped literal");
        let word = |c: Option<char>| !c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        replace_guarded_both(&user, &text, word, word, |_| "user~".to_string())
    }

    /// Every registered name, longest first, where it stands alone.
    fn replace_known(&self, text: &str) -> String {
        let ordered = {
            let mut inner = self.lock();
            if inner.known.is_empty() {
                return text.to_string();
            }
            if inner.ordered.is_none() {
                let mut names: Vec<(String, String)> = inner
                    .known
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                names.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
                inner.ordered = Some(names);
            }
            inner.ordered.clone().unwrap_or_default()
        };
        let mut out = String::with_capacity(text.len());
        let mut previous: Option<char> = None;
        let mut index = 0;
        while index < text.len() {
            let rest = &text[index..];
            let c = rest.chars().next().unwrap_or(' ');
            let before_ok =
                !previous.is_some_and(|p| p.is_ascii_alphanumeric() || p == '_' || p == '#');
            if before_ok {
                let hit = ordered.iter().find(|(name, _)| {
                    rest.starts_with(name.as_str())
                        && !rest[name.len()..]
                            .chars()
                            .next()
                            .is_some_and(|n| n.is_ascii_alphanumeric() || n == '_')
                });
                if let Some((name, placeholder)) = hit {
                    out.push_str(placeholder);
                    index += name.len();
                    previous = name.chars().last();
                    continue;
                }
            }
            out.push(c);
            previous = Some(c);
            index += c.len_utf8();
        }
        out
    }

    fn url(&self, url: &str) -> String {
        let (core, tail) = split_tail(url);
        if regex!(r"(?i)^https?://(?:127\.0\.0\.1|localhost|\[::1\])(?::\d+)?(?:/|$)")
            .is_match(core)
        {
            return url.to_string(); // this server's own address
        }
        if core.len() >= 7 && core[..7].eq_ignore_ascii_case("file://") {
            return format!("{}{tail}", self.path(&core[7..]));
        }
        format!("{}{tail}", self.placeholder("repo", core))
    }

    /// A folder KumoSQL owns (its data folder, git cache, program folder) shown as `<token>`, in
    /// whichever way its path is written; what follows it in the path stays readable.
    fn safe_forms(&self, text: &str) -> String {
        let prefixes = self.lock().safe_prefixes.clone();
        let mut text = text.to_string();
        for (prefix, token) in prefixes {
            let Some(pattern) = self.prefix_pattern(&prefix) else {
                continue;
            };
            text = replace_guarded_both(
                &pattern,
                &text,
                |c| !c.is_some_and(|c| c.is_alphanumeric() || c == '_'),
                |c| !c.is_some_and(|c| c.is_alphanumeric() || c == '_'),
                |_| format!("<{token}>"),
            );
        }
        text
    }

    fn prefix_pattern(&self, prefix: &str) -> Option<Regex> {
        let mut inner = self.lock();
        if let Some(found) = inner.prefix_patterns.get(prefix) {
            return Some(found.clone());
        }
        let segments: Vec<String> = prefix
            .split(['\\', '/'])
            .filter(|s| !s.is_empty())
            .map(regex::escape)
            .collect();
        if segments.is_empty() {
            return None;
        }
        let lead = if prefix.starts_with(['\\', '/']) {
            r"[\\/]+"
        } else {
            ""
        };
        let case = if prefix.contains('\\') || prefix.contains(':') {
            "(?i)"
        } else {
            ""
        };
        let pattern = Regex::new(&format!("{case}{lead}{}", segments.join(r"[\\/]+"))).ok()?;
        inner
            .prefix_patterns
            .insert(prefix.to_string(), pattern.clone());
        Some(pattern)
    }

    fn home_forms(&self, text: &str) -> String {
        let home = &self.home;
        if home.chars().count() < 4 || home == "/" || home == "\\" {
            return text.to_string();
        }
        let mut forms = vec![
            home.clone(),
            home.replace('\\', "/"),
            home.replace('/', "\\"),
        ];
        forms.dedup();
        let mut text = text.to_string();
        for form in forms {
            let insensitive = form.contains('\\') || form.contains(':');
            let pattern = if insensitive {
                format!("(?i){}", regex::escape(&form))
            } else {
                regex::escape(&form)
            };
            let Ok(re) = Regex::new(&pattern) else {
                continue;
            };
            let ends_in_word = form
                .chars()
                .last()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
            text = replace_guarded_both(
                &re,
                &text,
                |_| true,
                |next| match next {
                    None => true,
                    Some('\\') | Some('/') => true,
                    Some(c) => ends_in_word && !(c.is_alphanumeric() || c == '_'),
                },
                |_| "~".to_string(),
            );
        }
        text
    }

    fn path(&self, path: &str) -> String {
        let (core, tail) = split_tail(path);
        let normal = core.replace('\\', "/");
        if normal.is_empty()
            || normal == "/"
            || regex!(r"^/(?:api|assets|static)(?:/.*)?$").is_match(&normal)
        {
            return path.to_string(); // a URL route, not a file
        }
        let depth = normal.split('/').filter(|p| !p.is_empty()).count();
        if depth < 2 && !regex!(r"^[A-Za-z]:|^\\\\|^~").is_match(core) {
            return path.to_string(); // "/ok" or "and/or" style text
        }
        let prefixes = self.lock().safe_prefixes.clone();
        for (prefix, token) in prefixes {
            let base = prefix.replace('\\', "/");
            let base = base.trim_end_matches('/');
            if !base.is_empty() && (normal == base || normal.starts_with(&format!("{base}/"))) {
                return format!("<{token}>{}{tail}", &normal[base.len()..]);
            }
        }
        format!("{}{tail}", self.placeholder("file", core))
    }

    fn identifier(&self, ident: &str) -> String {
        let parts: Vec<&str> = ident.split('.').collect();
        if parts.len() > 3
            || !parts.iter().all(|p| {
                !p.is_empty()
                    && p.chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_-:".contains(c))
            })
        {
            return ident.to_string();
        }
        let kinds: &[&str] = match parts.len() {
            1 => &["model"],
            2 => &["dataset", "table"],
            _ => &["project", "dataset", "table"],
        };
        parts
            .iter()
            .zip(kinds)
            .map(|(part, kind)| self.placeholder(kind, part))
            .collect::<Vec<_>>()
            .join(".")
    }

    // ---------- the private map ----------

    /// The placeholder-to-real-name map of this session (private; never share it).
    pub fn mapping(&self) -> BTreeMap<String, String> {
        self.lock()
            .primary
            .iter()
            .map(|(_, placeholder, value)| (placeholder.clone(), value.clone()))
            .collect()
    }

    /// Save the private map (never fails the caller). Written as names appear, and when the
    /// redactor is dropped. Nothing is written without a data folder ([`Redactor::set_data_folder`]).
    pub fn write_map(&self) {
        let (folder, entries) = {
            let mut inner = self.lock();
            let Some(folder) = inner.folder.clone() else {
                return;
            };
            if !inner.dirty {
                return;
            }
            inner.last_write = Some(Instant::now());
            inner.dirty = false;
            let entries: serde_json::Map<String, Value> = inner
                .primary
                .iter()
                .map(|(kind, placeholder, value)| {
                    (
                        format!("{kind}:{placeholder}"),
                        Value::String(value.clone()),
                    )
                })
                .collect();
            (folder, entries)
        };
        let _ = self.save(&folder, entries);
    }

    fn save(&self, folder: &Path, entries: serde_json::Map<String, Value>) -> std::io::Result<()> {
        let path = folder.join(MAP_NAME);
        let existing: Value = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null);
        let mut sessions: serde_json::Map<String, Value> = existing["sessions"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        // sessions from releases before the credential guard may hold URL credentials
        for body in sessions.values_mut() {
            if let Some(map) = body["map"].as_object_mut() {
                for value in map.values_mut() {
                    if let Some(text) = value.as_str() {
                        *value = Value::String(sanitize_credentials(text));
                    }
                }
            }
        }
        sessions.insert(
            self.session.clone(),
            json!({"started": self.started, "map": entries}),
        );
        let mut order: Vec<(String, String)> = sessions
            .iter()
            .map(|(k, v)| (v["started"].as_str().unwrap_or("").to_string(), k.clone()))
            .collect();
        order.sort();
        let stale = order.len().saturating_sub(KEEP_SESSIONS);
        for (_, key) in order.into_iter().take(stale) {
            sessions.remove(&key);
        }
        std::fs::create_dir_all(folder)?;
        let temporary = path.with_extension("tmp");
        let body = serde_json::to_string_pretty(&json!({
            "note": "Private. Real names behind the placeholders in the log. Never share this file.",
            "sessions": sessions,
        }))
        .unwrap_or_default();
        std::fs::write(&temporary, body)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&temporary, &path)
    }
}

impl Drop for Redactor {
    fn drop(&mut self) {
        self.write_map();
    }
}

/// `[(session, placeholder, real value)]` for a placeholder (`model#417`), searching the saved
/// sessions of the map in `folder`, oldest session first. Credentials never come back.
pub fn lookup(placeholder: &str, folder: &Path) -> Vec<(String, String, String)> {
    let Some(data) = std::fs::read_to_string(folder.join(MAP_NAME))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    else {
        return Vec::new();
    };
    let wanted = placeholder.trim().to_lowercase();
    let stem = |token: &str| {
        token
            .rsplit('/')
            .next()
            .unwrap_or("")
            .split('.')
            .next()
            .unwrap_or("")
            .to_string()
    };
    let wanted_stem = stem(&wanted);
    let mut sessions: Vec<(&String, &Value)> = data["sessions"]
        .as_object()
        .map(|m| m.iter().collect())
        .unwrap_or_default();
    sessions.sort_by(|a, b| {
        a.1["started"]
            .as_str()
            .unwrap_or("")
            .cmp(b.1["started"].as_str().unwrap_or(""))
    });
    let mut found = Vec::new();
    for (session, body) in sessions {
        let Some(map) = body["map"].as_object() else {
            continue;
        };
        for (key, value) in map {
            let token = key.split_once(':').map_or(key.as_str(), |(_, t)| t);
            let lowered = token.to_lowercase();
            if lowered == wanted || stem(&lowered) == wanted_stem {
                found.push((
                    session.clone(),
                    token.to_string(),
                    sanitize_credentials(value.as_str().unwrap_or("")),
                ));
            }
        }
    }
    found
}

// ------------------------------------------------------------------------ helpers

fn dirs_home() -> Option<String> {
    ["USERPROFILE", "HOME"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
}

fn is_common(text: &str) -> bool {
    COMMON.contains(&text.to_lowercase().as_str())
}

fn make_placeholder(kind: &str, number: usize, value: &str) -> String {
    if kind == "file" {
        let parts: Vec<&str> = value
            .trim_matches(['\\', '/'])
            .split(['\\', '/'])
            .filter(|p| !p.is_empty())
            .collect();
        let suffix = parts
            .last()
            .and_then(|last| Path::new(last).extension())
            .map(|e| format!(".{}", e.to_string_lossy()))
            .filter(|s| regex!(r"^\.[A-Za-z0-9]{1,8}$").is_match(s))
            .unwrap_or_default();
        let mut out: Vec<String> = vec!["dir".to_string(); parts.len().saturating_sub(1)];
        out.push(format!("file#{number}{suffix}"));
        return out.join("/");
    }
    format!("{kind}#{number}")
}

fn repo_names(url: &str) -> Vec<String> {
    let cleaned = regex!(r"(?:\.git)?[/\\]*$").replace(url, "").into_owned();
    let parts: Vec<&str> = cleaned
        .split(['/', '\\', ':', '@'])
        .filter(|p| !p.is_empty())
        .collect();
    let mut names = Vec::new();
    if let Some(last) = parts.last() {
        names.push(last.to_string());
    }
    if parts.len() >= 2 {
        names.push(parts[parts.len() - 2..].join("/"));
    }
    names
}

fn split_tail(text: &str) -> (&str, &str) {
    let core = text.trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '"']);
    (core, &text[core.len()..])
}

/// SQL and value dumps cannot be made safe by guessing which names are private.
fn is_data_payload(text: &str) -> bool {
    let general = regex!(concat!(
        r#"(?i)\b(?:insert\s+into\b|update\s+\S+\s+set\b|delete\s+from\b|merge\s+into\b|with\s+\S+\s+as\s*\()"#,
        r#"|\b(?:sql|query|rows?|results|vars|variables|parameters|bindings)["']?\s*[=:]\s*["'\[({]"#,
        r#"|(?:^|\s)[\[{(]\s*["']"#,
        r#"|\b(?:project|dataset|table|model)\s*[=:]\s*["']"#
    ));
    if general.is_match(text) {
        return true;
    }
    // "select <something> from", except a plain mention of "select project(s)" in a message
    regex!(r"(?i)\bselect(\s+)([^\n]*)\bfrom\b")
        .captures_iter(text)
        .any(|m| m[1].chars().count() >= 2 || !regex!(r"(?i)^projects?\b").is_match(&m[2]))
}

fn replace_guarded(
    re: &Regex,
    text: &str,
    before_ok: impl Fn(Option<char>) -> bool,
    replace: impl Fn(&str) -> String,
) -> String {
    replace_guarded_both(re, text, before_ok, |_| true, replace)
}

/// Replace matches of `re` whose neighbouring characters pass the guards (the lookbehind and
/// lookahead of the Python patterns); a match that fails is skipped and the search resumes one
/// character later, as a regular expression engine would.
fn replace_guarded_both(
    re: &Regex,
    text: &str,
    before_ok: impl Fn(Option<char>) -> bool,
    after_ok: impl Fn(Option<char>) -> bool,
    replace: impl Fn(&str) -> String,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while at <= text.len() {
        let Some(m) = re.find_at(text, at) else {
            break;
        };
        let before = text[..m.start()].chars().next_back();
        let after = text[m.end()..].chars().next();
        if m.is_empty() || !before_ok(before) || !after_ok(after) {
            let step = text[m.start()..].chars().next().map_or(1, char::len_utf8);
            at = m.start() + step;
            continue;
        }
        out.push_str(&text[copied..m.start()]);
        out.push_str(&replace(m.as_str()));
        copied = m.end();
        at = m.end().max(m.start() + 1);
    }
    out.push_str(&text[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redactor() -> Redactor {
        Redactor::new(true)
    }

    #[test]
    fn the_same_name_gets_the_same_placeholder_and_kinds_count_separately() {
        let r = redactor();
        let first = r.reference("repo", "git@github.com:acme/finance.git");
        assert_eq!(first, "repo#1");
        assert_eq!(
            r.reference("repo", "git@github.com:acme/finance.git"),
            first
        );
        assert_eq!(
            r.reference("repo", "https://github.com/acme/other.git"),
            "repo#2"
        );
        assert_eq!(r.reference("project", "acme-prod-123"), "project#1");
    }

    #[test]
    fn repository_urls_names_and_credentials_are_replaced() {
        let r = redactor();
        let text = r.scrub(
            "fatal: repository 'https://user:tok@git.acme.internal/acme/finance-dataform.git/' not found",
        );
        assert!(
            !text.contains("acme") && !text.contains("tok") && text.contains("repo#"),
            "{text}"
        );
        let text = r.scrub("failed cloning git@git.acme.internal:acme/finance-dataform.git");
        assert!(!text.contains("acme") && text.contains("repo#"), "{text}");
    }

    #[test]
    fn registered_names_are_replaced_everywhere_and_ids_split_by_part() {
        let r = redactor();
        r.register("model", &["orders_daily"]);
        r.register("project", &["acme-prod-123"]);
        let text = r.scrub(
            "model orders_daily read `acme-prod-123.sales.orders_daily` and acme-prod-123.sales.customers",
        );
        assert!(
            !text.contains("orders_daily") && !text.contains("acme") && !text.contains("sales"),
            "{text}"
        );
        assert!(
            text.contains("model#1") && text.contains("project#1"),
            "{text}"
        );
    }

    #[test]
    fn paths_keep_depth_and_extension_and_the_user_is_hidden() {
        let mut r = redactor();
        r.username = "walter".to_string();
        r.home = "/home/walter".to_string();
        let text = r.scrub(
            "[Errno 13] Permission denied: '/home/walter/work/finance/definitions/orders.sqlx'",
        );
        assert!(
            !text.contains("walter") && !text.contains("finance"),
            "{text}"
        );
        assert!(text.contains("dir/dir/dir/dir/file#1.sqlx"), "{text}");
        let windows = r.scrub(r"Access is denied: 'C:\Users\Walter Ogozaly\Repos\finance\a.sqlx'");
        assert!(
            !windows.contains("Ogozaly")
                && !windows.contains("finance")
                && windows.ends_with("file#2.sqlx'"),
            "{windows}"
        );
        assert_eq!(r.scrub("hello walter"), "hello user~");
    }

    #[test]
    fn emails_secrets_hosts_and_routes() {
        let r = redactor();
        let text = r.scrub(&format!(
            "mail walter@acme.com token=abc123 ghp_{} connect to host git.acme.internal port 22",
            "a".repeat(30)
        ));
        assert!(
            !text.contains("acme") && !text.contains("abc123") && !text.contains("ghp_"),
            "{text}"
        );
        assert_eq!(
            r.scrub("GET /api/graph HTTP/1.1 200"),
            "GET /api/graph HTTP/1.1 200"
        );
    }

    #[test]
    fn redaction_can_be_turned_off_for_local_logs_but_not_for_shared_text() {
        let r = Redactor::new(false);
        assert_eq!(
            r.reference("repo", "git@github.com:acme/finance.git"),
            "git@github.com:acme/finance.git"
        );
        assert_eq!(
            r.scrub("git@github.com:acme/finance.git"),
            "git@github.com:acme/finance.git"
        );
        assert!(!r
            .scrub_always("git@github.com:acme/finance.git")
            .contains("acme"));
    }

    #[test]
    fn no_redact_still_never_retains_or_shows_credentials() {
        let r = Redactor::new(false);
        let url = "https://FAKE_TOKEN@host/repo.git";
        assert_eq!(r.reference("repo", url), "https://host/repo.git");
        assert!(!r.scrub(url).contains("FAKE_TOKEN"));
        assert!(!r
            .scrub("password='FAKE_PASSWORD'")
            .contains("FAKE_PASSWORD"));
        assert!(r.mapping().is_empty());
    }

    #[test]
    fn secret_formats_are_removed() {
        for payload in [
            "password='FAKE_PASSWORD'",
            "password=\"FAKE_PASSWORD\"",
            "password='FAKE_ONE''FAKE_TWO'",
            r#"{"access_token": "FAKE_ACCESS", "refresh_token": "FAKE_REFRESH"}"#,
            r#"{"client_secret": "FAKE_CLIENT", "private_key": "FAKE_PRIVATE"}"#,
            r#"{"api_key": "FAKE_API"}"#,
            "-----BEGIN PRIVATE KEY-----\nFAKE_PEM\n-----END PRIVATE KEY-----",
            "-----BEGIN RSA PRIVATE KEY-----\nFAKE_TRUNCATED",
            "Authorization: Basic dXNlcjpwYXNzd29yZA==",
            "authorization: Bearer abc.def.ghi-jklmnop",
        ] {
            for text in [sanitize_credentials(payload), redactor().scrub(payload)] {
                assert!(
                    !text.contains("FAKE_")
                        && !text.contains("dXNlcjpw")
                        && !text.contains("abc.def"),
                    "{payload} -> {text}"
                );
            }
        }
        assert_eq!(
            sanitize_credentials("token: <withheld>"),
            "token: <withheld>"
        );
        assert_eq!(
            sanitize_credentials("ssh://git@host/x.git https://u:p@host/x.git"),
            "ssh://git@host/x.git https://host/x.git"
        );
    }

    #[test]
    fn data_dumps_are_withheld() {
        let r = redactor();
        for payload in [
            "SELECT salary_private FROM internal_payroll WHERE note = 'FAKE_LITERAL'; row=('FAKE_ROW_VALUE', 987654)",
            "row=('FAKE_ROW_VALUE', 987654)",
            "variables={'region': 'FAKE_VARIABLE'}",
        ] {
            assert_eq!(r.scrub(payload), "<data payload withheld>", "{payload}");
        }
        for text in [
            "rows: 5",
            "results: 12 found",
            "Please select a model",
            "cannot open file",
        ] {
            assert!(!is_data_payload(text), "{text}");
        }
        for text in ["rows: [1, 2]", "query: 'select 1'", "SELECT a FROM t"] {
            assert!(is_data_payload(text), "{text}");
        }
    }

    #[test]
    fn sql_parse_error_excerpts_keep_only_line_and_column() {
        let r = redactor();
        let text = r.scrub(
            "Invalid expression / Unexpected token. Line 3, Col: 14.\n  select a from \x1b[4mcorp_sales.orders\x1b[0m where",
        );
        assert_eq!(
            text,
            "Invalid expression / Unexpected token. Line 3, Col: 14. <SQL excerpt withheld>"
        );
    }

    #[test]
    fn the_private_map_is_saved_looked_up_and_free_of_credentials() {
        let folder = tempfile::tempdir().unwrap();
        let old = json!({"sessions": {"old": {"started": "2026-01-01", "map": {"repo:repo#1": "https://FAKE_OLD@host/repo.git"}}}});
        std::fs::write(folder.path().join(MAP_NAME), old.to_string()).unwrap();
        assert!(!format!("{:?}", lookup("repo#1", folder.path())).contains("FAKE_OLD"));
        let r = redactor();
        r.set_data_folder(folder.path());
        let placeholder = r.reference("model", "orders_daily");
        r.reference("repo", "https://user:FAKE_TOKEN@host/repo.git");
        r.write_map();
        let saved = std::fs::read_to_string(folder.path().join(MAP_NAME)).unwrap();
        assert!(
            saved.contains("orders_daily") && !saved.contains("FAKE_"),
            "{saved}"
        );
        let found = lookup(&placeholder, folder.path());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].2, "orders_daily");
        assert!(lookup("model#999", folder.path()).is_empty());
        // a file placeholder is found without its folders or extension
        let file = r.reference("file", "/srv/team/a.sqlx");
        r.write_map();
        assert_eq!(
            lookup("file#1", folder.path())[0].2,
            "/srv/team/a.sqlx",
            "{file}"
        );
    }

    #[test]
    fn only_the_last_sessions_are_kept() {
        let folder = tempfile::tempdir().unwrap();
        for index in 0..(KEEP_SESSIONS + 2) {
            let r = redactor();
            r.set_data_folder(folder.path());
            r.reference("model", &format!("name_{index}_x"));
            r.write_map();
        }
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(folder.path().join(MAP_NAME)).unwrap())
                .unwrap();
        assert!(saved["sessions"].as_object().unwrap().len() <= KEEP_SESSIONS);
    }
}
