//! File access that works for paths longer than Windows' 260-character limit.
//!
//! On Windows every wrapper here hands the operating system an extended-length path (`\\?\C:\...`
//! or `\\?\UNC\server\share\...`); on other platforms the path is passed through unchanged. Use
//! [`display_path`] for any path shown to a person, so messages never contain the `\\?\` form.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// `path` absolute (resolved through the file system when it exists), with Windows'
/// extended-length prefix so paths over 260 characters work. Elsewhere only made absolute.
pub fn extended_path(path: &Path) -> PathBuf {
    let absolute = fs::canonicalize(path).unwrap_or_else(|_| {
        std::env::current_dir()
            .map(|d| d.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    });
    add_verbatim_prefix(absolute)
}

/// `path` as the operating system should open it: on Windows absolute, lexically normalized and
/// extended-length prefixed, also when the last parts do not exist yet (a file about to be
/// created). Symbolic links are not resolved. Elsewhere the path is returned unchanged.
pub fn long_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::path::Component;
        let text = path.to_string_lossy();
        if text.starts_with(r"\\?\") {
            return path.to_path_buf();
        }
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            match std::env::current_dir() {
                Ok(dir) => dir.join(path),
                Err(_) => return path.to_path_buf(),
            }
        };
        let mut out = PathBuf::new();
        for component in absolute.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    out.pop();
                }
                other => out.push(other.as_os_str()),
            }
        }
        if out.is_absolute() {
            return add_verbatim_prefix(out);
        }
        path.to_path_buf()
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

fn add_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy().into_owned();
        if !text.starts_with(r"\\?\") {
            if let Some(unc) = text.strip_prefix(r"\\") {
                return PathBuf::from(format!(r"\\?\UNC\{unc}"));
            }
            return PathBuf::from(format!(r"\\?\{text}"));
        }
    }
    path
}

/// The text of `path` for messages: the `\\?\` and `\\?\UNC\` prefixes of Windows' extended-length
/// form are removed (`\\?\C:\a\b` becomes `C:\a\b`, `\\?\UNC\server\share\x` becomes
/// `\\server\share\x`).
pub fn display_path(path: &Path) -> String {
    strip_verbatim_text(&path.to_string_lossy())
}

/// [`display_path`] over text.
pub fn strip_verbatim_text(text: &str) -> String {
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return rest.to_string();
    }
    text.to_string()
}

/// Replace every extended-length path prefix inside `message` (an error text that quotes paths).
pub fn clean_message(message: &str) -> String {
    message.replace(r"\\?\UNC\", r"\\").replace(r"\\?\", "")
}

/// A path of `os` text with the extended-length prefix removed.
pub fn user_path(path: &Path) -> PathBuf {
    PathBuf::from(display_path(path))
}

/// `std::fs::read_to_string` for long paths.
pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    fs::read_to_string(long_path(path.as_ref()))
}

/// `std::fs::read` for long paths.
pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    fs::read(long_path(path.as_ref()))
}

/// `std::fs::write` for long paths.
pub fn write(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> io::Result<()> {
    fs::write(long_path(path.as_ref()), contents)
}

/// `std::fs::create_dir_all` for long paths.
pub fn create_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    fs::create_dir_all(long_path(path.as_ref()))
}

/// `std::fs::remove_file` for long paths.
pub fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
    fs::remove_file(long_path(path.as_ref()))
}

/// `std::fs::remove_dir_all` for long paths.
pub fn remove_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    fs::remove_dir_all(long_path(path.as_ref()))
}

/// `std::fs::rename` for long paths.
pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
    fs::rename(long_path(from.as_ref()), long_path(to.as_ref()))
}

/// `std::fs::copy` for long paths.
pub fn copy(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<u64> {
    fs::copy(long_path(from.as_ref()), long_path(to.as_ref()))
}

/// `std::fs::hard_link` for long paths.
pub fn hard_link(original: impl AsRef<Path>, link: impl AsRef<Path>) -> io::Result<()> {
    fs::hard_link(long_path(original.as_ref()), long_path(link.as_ref()))
}

/// `std::fs::set_permissions` for long paths.
pub fn set_permissions(path: impl AsRef<Path>, permissions: fs::Permissions) -> io::Result<()> {
    fs::set_permissions(long_path(path.as_ref()), permissions)
}

/// `std::fs::metadata` for long paths.
pub fn metadata(path: impl AsRef<Path>) -> io::Result<fs::Metadata> {
    fs::metadata(long_path(path.as_ref()))
}

/// `std::fs::symlink_metadata` for long paths.
pub fn symlink_metadata(path: impl AsRef<Path>) -> io::Result<fs::Metadata> {
    fs::symlink_metadata(long_path(path.as_ref()))
}

/// `std::fs::File::create` for long paths.
pub fn create_file(path: impl AsRef<Path>) -> io::Result<fs::File> {
    fs::File::create(long_path(path.as_ref()))
}

/// `std::fs::File::open` for long paths.
pub fn open_file(path: impl AsRef<Path>) -> io::Result<fs::File> {
    fs::File::open(long_path(path.as_ref()))
}

/// Open `path` with `options` (a new file, an append, ...) for long paths.
pub fn open_with(options: &fs::OpenOptions, path: impl AsRef<Path>) -> io::Result<fs::File> {
    options.open(long_path(path.as_ref()))
}

/// Whether `path` exists (long path aware).
pub fn exists(path: impl AsRef<Path>) -> bool {
    long_path(path.as_ref()).exists()
}

/// Whether `path` is a file (long path aware).
pub fn is_file(path: impl AsRef<Path>) -> bool {
    long_path(path.as_ref()).is_file()
}

/// Whether `path` is a directory (long path aware).
pub fn is_dir(path: impl AsRef<Path>) -> bool {
    long_path(path.as_ref()).is_dir()
}

/// One entry of [`read_dir`]: like [`std::fs::DirEntry`], but [`DirEntry::path`] is the listed
/// directory joined with the name, as given, never the `\\?\\` form.
pub struct DirEntry {
    inner: fs::DirEntry,
    path: PathBuf,
}

impl DirEntry {
    /// The entry's path below the directory as it was given to [`read_dir`].
    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    /// The entry's file name.
    pub fn file_name(&self) -> OsString {
        self.inner.file_name()
    }

    /// The entry's file type (a link is not followed).
    pub fn file_type(&self) -> io::Result<fs::FileType> {
        self.inner.file_type()
    }

    /// The entry's metadata (a link is not followed).
    pub fn metadata(&self) -> io::Result<fs::Metadata> {
        self.inner.metadata()
    }
}

/// The entries of [`read_dir`].
pub struct ReadDir {
    inner: fs::ReadDir,
    given: PathBuf,
}

impl Iterator for ReadDir {
    type Item = io::Result<DirEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        let entry = match self.inner.next()? {
            Ok(entry) => entry,
            Err(error) => return Some(Err(error)),
        };
        let path = self.given.join(entry.file_name());
        Some(Ok(DirEntry { inner: entry, path }))
    }
}

/// `std::fs::read_dir` for long paths.
pub fn read_dir(path: impl AsRef<Path>) -> io::Result<ReadDir> {
    let given = path.as_ref();
    Ok(ReadDir {
        inner: fs::read_dir(long_path(given))?,
        given: given.to_path_buf(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_the_extended_length_prefix_for_messages() {
        assert_eq!(strip_verbatim_text(r"\\?\C:\a\b"), r"C:\a\b".to_string());
        assert_eq!(
            strip_verbatim_text(r"\\?\UNC\server\share\x"),
            r"\\server\share\x".to_string()
        );
        assert_eq!(strip_verbatim_text(r"C:\a\b"), r"C:\a\b".to_string());
        assert_eq!(strip_verbatim_text("/tmp/a"), "/tmp/a".to_string());
        assert_eq!(
            display_path(Path::new(r"\\?\UNC\server\share\x")),
            r"\\server\share\x".to_string()
        );
        assert_eq!(
            clean_message(r"cannot read \\?\C:\a\b and \\?\UNC\s\h\x"),
            r"cannot read C:\a\b and \\s\h\x".to_string()
        );
    }

    #[test]
    fn writes_reads_and_removes_below_the_260_character_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut deep = dir.path().to_path_buf();
        for _ in 0..6 {
            deep.push("a_directory_name_of_forty_characters_xxx");
        }
        let file = deep.join("model.sql");
        assert!(file.to_string_lossy().len() > 260);
        create_dir_all(&deep).unwrap();
        write(&file, "select 1").unwrap();
        assert_eq!(read_to_string(&file).unwrap(), "select 1");
        assert!(is_file(&file));
        let renamed = deep.join("renamed.sql");
        rename(&file, &renamed).unwrap();
        let listed: Vec<PathBuf> = read_dir(&deep)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(listed, vec![renamed.clone()]);
        remove_file(&renamed).unwrap();
        assert!(!exists(&renamed));
        remove_dir_all(dir.path().join("a_directory_name_of_forty_characters_xxx")).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn long_path_prefixes_and_normalizes_missing_paths() {
        let p = long_path(Path::new(r"C:\a\.\b\..\c\new.sql"));
        assert_eq!(p, PathBuf::from(r"\\?\C:\a\c\new.sql"));
        assert_eq!(long_path(&p), p);
    }
}
