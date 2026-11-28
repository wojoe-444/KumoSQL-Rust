//! Environment variables behind a trait, so tests never change the process environment.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::RwLock;

/// Where environment variables are read from.
pub trait EnvSource: Send + Sync {
    fn var(&self, key: &str) -> Option<String>;
}

/// The real process environment.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessEnv;

impl EnvSource for ProcessEnv {
    fn var(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

/// A fixed set of variables for tests; it can be changed while shared.
#[derive(Debug, Default)]
pub struct MapEnv {
    vars: RwLock<HashMap<String, String>>,
}

impl MapEnv {
    pub fn new() -> Self {
        Self::default()
    }

    /// Builder form of [`MapEnv::set`].
    pub fn with(self, key: &str, value: impl Into<String>) -> Self {
        self.set(key, value);
        self
    }

    pub fn set(&self, key: &str, value: impl Into<String>) {
        self.vars
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.to_string(), value.into());
    }

    pub fn remove(&self, key: &str) {
        self.vars
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(key);
    }
}

impl EnvSource for MapEnv {
    fn var(&self, key: &str) -> Option<String> {
        self.vars
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
    }
}

/// The variable's value, treating an empty value as unset (as `if os.environ.get(...)` does).
pub(crate) fn non_empty(env: &dyn EnvSource, key: &str) -> Option<String> {
    env.var(key).filter(|value| !value.is_empty())
}

/// The user's home folder (`USERPROFILE` first on Windows, then `HOME`).
pub(crate) fn home_dir(env: &dyn EnvSource) -> Option<PathBuf> {
    let order: &[&str] = if cfg!(windows) {
        &["USERPROFILE", "HOME"]
    } else {
        &["HOME", "USERPROFILE"]
    };
    order
        .iter()
        .find_map(|key| non_empty(env, key))
        .map(PathBuf::from)
}

/// Expand a leading `~` the way Python's `Path.expanduser` does.
pub(crate) fn expand_user(env: &dyn EnvSource, raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(home) = home_dir(env) {
            return home;
        }
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        if let Some(home) = home_dir(env) {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_env_reads_sets_and_removes() {
        let env = MapEnv::new().with("A", "1").with("EMPTY", "");
        assert_eq!(env.var("A").as_deref(), Some("1"));
        assert_eq!(non_empty(&env, "EMPTY"), None);
        env.set("A", "2");
        assert_eq!(env.var("A").as_deref(), Some("2"));
        env.remove("A");
        assert_eq!(env.var("A"), None);
    }

    #[test]
    fn expand_user_uses_the_home_folder() {
        let env = MapEnv::new().with("HOME", "/h").with("USERPROFILE", "/h");
        assert_eq!(
            expand_user(&env, "~/x/y.json"),
            PathBuf::from("/h").join("x/y.json")
        );
        assert_eq!(
            expand_user(&env, "/abs/y.json"),
            PathBuf::from("/abs/y.json")
        );
        assert_eq!(expand_user(&MapEnv::new(), "~/x"), PathBuf::from("~/x"));
    }
}
