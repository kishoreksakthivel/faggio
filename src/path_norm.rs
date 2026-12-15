use std::path::{Path, PathBuf};

use xxhash_rust::xxh3::xxh3_64;

use crate::error::FaggioError;

/// Strips the Windows verbatim `\\?\` prefix when safe so canonical paths
/// remain ergonomic and consistent across path comparisons.
pub(crate) fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                let bytes = rest.as_bytes();
                if bytes.len() >= 2 && bytes[1] == b':' {
                    return PathBuf::from(rest);
                }
            }
        }
    }
    path
}

/// Canonicalizes `start_path` and walks upward looking for a `.git` entry.
///
/// If no `.git` entry is found in any ancestor directory, returns the
/// canonicalized `start_path` (or its parent directory if `start_path` is a file).
pub fn canonical_root(start_path: &Path) -> Result<PathBuf, FaggioError> {
    if start_path.as_os_str().is_empty() {
        return Err(FaggioError::InvalidPath("start path is empty".to_string()));
    }

    let canon = strip_windows_verbatim(std::fs::canonicalize(start_path)?);
    let start_dir = if canon.is_file() {
        canon
            .parent()
            .ok_or_else(|| {
                FaggioError::InvalidPath(format!(
                    "file has no parent directory: {}",
                    canon.display()
                ))
            })?
            .to_path_buf()
    } else {
        canon
    };

    let mut current: Option<&Path> = Some(start_dir.as_path());
    while let Some(dir) = current {
        if dir.join(".git").exists() {
            return Ok(dir.to_path_buf());
        }
        current = dir.parent();
    }

    Ok(start_dir)
}

/// Converts `target` into a forward-slash UTF-8 path string relative to `root`.
pub fn to_rel_unix(root: &Path, target: &Path) -> Result<String, FaggioError> {
    let rel = match target.strip_prefix(root) {
        Ok(rel) => rel.to_path_buf(),
        Err(_) => {
            let norm_root = if root.exists() {
                strip_windows_verbatim(std::fs::canonicalize(root)?)
            } else {
                strip_windows_verbatim(root.to_path_buf())
            };
            let norm_target = if target.exists() {
                strip_windows_verbatim(std::fs::canonicalize(target)?)
            } else {
                strip_windows_verbatim(target.to_path_buf())
            };
            norm_target
                .strip_prefix(&norm_root)
                .map_err(|_| {
                    FaggioError::InvalidPath(format!(
                        "path '{}' is outside root '{}'",
                        target.display(),
                        root.display()
                    ))
                })?
                .to_path_buf()
        }
    };

    let rel_str = rel.to_str().ok_or_else(|| {
        FaggioError::InvalidUtf8(format!(
            "relative path is not valid UTF-8: {}",
            rel.display()
        ))
    })?;

    Ok(rel_str.replace('\\', "/"))
}

/// Normalizes a canonical root path into a forward-slash UTF-8 string
/// without trailing slashes (except root `/` or drive root `C:/`).
fn normalize_root_for_hash(canonical_root: &Path) -> String {
    let cleaned = strip_windows_verbatim(canonical_root.to_path_buf());
    let mut unix = cleaned.to_string_lossy().replace('\\', "/");

    while unix.len() > 1 && unix.ends_with('/') {
        let bytes = unix.as_bytes();
        // Keep drive roots such as "C:/" intact.
        if bytes.len() == 3 && bytes[1] == b':' && bytes[2] == b'/' {
            break;
        }
        unix.pop();
    }

    unix
}

/// Computes a 16-character lowercase hex `xxh3_64` hash of the normalized canonical root path.
pub fn repo_hash(canonical_root: &Path) -> String {
    let normalized = normalize_root_for_hash(canonical_root);
    let digest = xxh3_64(normalized.as_bytes());
    format!("{digest:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn canonical_root_finds_git_from_nested_file() {
        let tmp = TempDir::new().expect("temp dir");
        let git_dir = tmp.path().join(".git");
        std::fs::create_dir_all(&git_dir).expect("create .git");
        let nested_dir = tmp.path().join("src").join("main").join("java");
        std::fs::create_dir_all(&nested_dir).expect("create nested dir");
        let java_file = nested_dir.join("App.java");
        std::fs::write(&java_file, "class App {}").expect("write file");

        let expected = strip_windows_verbatim(std::fs::canonicalize(tmp.path()).expect("canon"));
        let found = canonical_root(&java_file).expect("canonical_root");
        assert_eq!(found, expected);

        let rel = to_rel_unix(&found, &java_file).expect("to_rel_unix");
        assert_eq!(rel, "src/main/java/App.java");
        assert!(!rel.contains('\\'));
    }

    #[test]
    fn canonical_root_without_git_uses_dir_or_parent() {
        let tmp = TempDir::new().expect("temp dir");
        let dir = tmp.path().join("project");
        std::fs::create_dir_all(&dir).expect("create dir");
        let file = dir.join("pom.xml");
        std::fs::write(&file, "<project/>").expect("write file");

        let expected = strip_windows_verbatim(std::fs::canonicalize(&dir).expect("canon"));
        assert_eq!(canonical_root(&dir).expect("dir root"), expected);
        assert_eq!(canonical_root(&file).expect("file parent root"), expected);
    }

    #[test]
    fn repo_hash_is_deterministic_16_hex_chars() {
        let p1 = Path::new("C:\\work\\my-repo\\");
        let p2 = Path::new("C:/work/my-repo");
        let h1 = repo_hash(p1);
        let h2 = repo_hash(p2);
        assert_eq!(h1.len(), 16);
        assert_eq!(h1, h2);
        assert!(h1.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
