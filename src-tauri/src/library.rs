//! User library: a writable directory tree that backs the in-app File Explorer.
//!
//! All filesystem operations exposed to the frontend are confined to the
//! configured library root. Each mutating helper rejects paths that resolve
//! outside that root (after symlink resolution) to prevent traversal.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const LIBRARY_SETTINGS_FILE: &str = "library.json";
pub const LIBRARY_SCHEMA_VERSION: u32 = 2;

fn default_schema_version() -> u32 {
    LIBRARY_SCHEMA_VERSION
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibrarySettings {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub root: PathBuf,
    #[serde(default)]
    pub folders: Vec<PathBuf>,
}

impl LibrarySettings {
    /// Strip empty entries, exclude duplicates, and drop any entry that
    /// resolves to `self.root`. Preserves entries whose volumes are currently
    /// unmounted so offline folders remain in the workspace list.
    pub fn sanitize_folders(&mut self) {
        let root_norm = normalize_path(&self.root);
        let mut seen_raw = HashSet::new();
        let mut seen_norm = HashSet::new();
        let mut cleaned = Vec::with_capacity(self.folders.len());

        for folder in std::mem::take(&mut self.folders) {
            if folder.as_os_str().is_empty() || folder == self.root {
                continue;
            }
            if let Some(norm) = normalize_path(&folder) {
                if root_norm.as_ref() == Some(&norm) {
                    continue;
                }
                if !seen_norm.insert(norm) {
                    continue;
                }
                seen_raw.insert(folder.clone());
                cleaned.push(folder);
            } else if seen_raw.insert(folder.clone()) {
                cleaned.push(folder);
            }
        }
        self.folders = cleaned;
    }

    pub fn load_or_default(app_data_dir: &Path) -> Self {
        if let Some(mut parsed) =
            crate::fs_util::read_json::<Self>(&app_data_dir.join(LIBRARY_SETTINGS_FILE))
            && !parsed.root.as_os_str().is_empty()
        {
            parsed.schema_version = LIBRARY_SCHEMA_VERSION;
            parsed.sanitize_folders();
            return parsed;
        }
        Self {
            schema_version: LIBRARY_SCHEMA_VERSION,
            root: default_root(app_data_dir),
            folders: Vec::new(),
        }
    }

    pub fn save(&self, app_data_dir: &Path) -> std::io::Result<()> {
        let mut stamped = self.clone();
        stamped.schema_version = LIBRARY_SCHEMA_VERSION;
        stamped.sanitize_folders();
        crate::fs_util::write_json_atomic(&app_data_dir.join(LIBRARY_SETTINGS_FILE), &stamped)
    }
}

pub fn default_root(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("library")
}

pub fn ensure_root_exists(root: &Path) -> std::io::Result<()> {
    fs::create_dir_all(root)
}

/// Create the library root (if needed) and optionally seed bundled demos into
/// `Demos/`. Never creates `Packs/` eagerly; `Packs/` is created on demand when
/// installing a pack or opening the Packs folder.
pub fn prepare_root_with_options(root: &Path, seed_demos: bool) -> Result<(), String> {
    ensure_root_exists(root).map_err(|e| format!("create {}: {e}", root.display()))?;
    if seed_demos {
        crate::demos::seed_into_library(root).map_err(|e| format!("seed demos: {e}"))?;
    }
    Ok(())
}

/// Create the library root (if needed) and seed bundled demos into `Demos/`.
#[cfg(test)]
pub fn prepare_root(root: &Path) -> Result<(), String> {
    prepare_root_with_options(root, true)
}

#[derive(Debug, Clone, Serialize)]
pub struct DirEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub modified_ms: Option<i64>,
}

pub fn list_dir(path: &Path) -> std::io::Result<Vec<DirEntry>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let is_dir = meta.is_dir();
        if !is_dir {
            // Only surface strudel-ish text files, and show files.
            let ext = entry
                .path()
                .extension()
                .and_then(|s| s.to_str())
                .map(str::to_ascii_lowercase);
            let show = name.to_ascii_lowercase().ends_with(".show.toml");
            if !show && !matches!(ext.as_deref(), Some("strudel") | Some("js") | Some("txt")) {
                continue;
            }
        }
        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64);
        out.push(DirEntry {
            name,
            path: entry.path().to_string_lossy().into_owned(),
            is_dir,
            size: if is_dir { None } else { Some(meta.len()) },
            modified_ms,
        });
    }
    out.sort_by(|a, b| match (a.is_dir, b.is_dir) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
    });
    Ok(out)
}

pub fn create_dir(path: &Path) -> std::io::Result<()> {
    if path.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} already exists", path.display()),
        ));
    }
    fs::create_dir_all(path)
}

pub fn delete_path(path: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

pub fn rename_path(from: &Path, to: &Path) -> std::io::Result<()> {
    // On a case-insensitive disk, `Foo` → `foo` finds `to` as `from` itself.
    let same_file = to.exists()
        && fs::canonicalize(from)
            .ok()
            .is_some_and(|f| fs::canonicalize(to).ok() == Some(f));
    if to.exists() && !same_file {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} already exists", to.display()),
        ));
    }
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(from, to)
}

/// Resolve `path` to a canonicalized form for containment checks:
/// walk upward to the deepest existing prefix (via `symlink_metadata`, so a
/// broken symlink stops here rather than falling through to its parent),
/// canonicalize that prefix, and fold the remaining non-existent components
/// lexically without ever stepping above `floor` (when provided).
fn resolve_for_containment(path: &Path, floor: Option<&Path>) -> Option<PathBuf> {
    use std::path::Component;

    let comps: Vec<Component<'_>> = path.components().collect();
    if comps.is_empty() {
        return None;
    }

    for len in (1..=comps.len()).rev() {
        let prefix: PathBuf = comps[..len].iter().collect();
        if fs::symlink_metadata(&prefix).is_ok() {
            // If `prefix` exists as a dangling symlink or is unreadable, fail closed.
            let mut resolved = prefix.canonicalize().ok()?;
            for comp in &comps[len..] {
                match comp {
                    Component::Normal(seg) => resolved.push(seg),
                    Component::CurDir => {}
                    Component::ParentDir => {
                        if !resolved.pop() {
                            return None;
                        }
                        if let Some(root) = floor
                            && !resolved.starts_with(root)
                        {
                            return None;
                        }
                    }
                    Component::RootDir | Component::Prefix(_) => return None,
                }
            }
            return Some(resolved);
        }
    }

    // No existing ancestor (e.g. virtual path): only allow absolute paths,
    // folding `..` lexically.
    if !path.is_absolute() {
        return None;
    }
    let mut resolved = PathBuf::new();
    for comp in comps {
        match comp {
            Component::Prefix(p) => resolved.push(p.as_os_str()),
            Component::RootDir => resolved.push(comp.as_os_str()),
            Component::Normal(seg) => resolved.push(seg),
            Component::CurDir => {}
            Component::ParentDir => {
                if !resolved.pop() {
                    return None;
                }
                if let Some(root) = floor
                    && !resolved.starts_with(root)
                {
                    return None;
                }
            }
        }
    }
    Some(resolved)
}

/// Normalize `path` for authorization and containment checks without failing
/// when a target file does not exist yet: convert relative paths against the
/// current working directory, canonicalize the deepest existing ancestor
/// (failing closed on broken symlinks), and fold remaining segments lexically.
pub fn normalize_path(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::path::absolute(path).ok()?
    };
    resolve_for_containment(&abs, None)
}

/// True iff `candidate` (after canonicalisation, when possible) lies under
/// `root`. Used as a path-traversal guard for frontend-supplied paths.
pub fn within(root: &Path, candidate: &Path) -> bool {
    let Some(root_canon) = resolve_for_containment(root, None) else {
        return false;
    };
    let Some(candidate_canon) = resolve_for_containment(candidate, Some(&root_canon)) else {
        return false;
    };
    candidate_canon.starts_with(&root_canon)
}

/// Return the first existing directory root `r` in `roots` that contains
/// `candidate` (after symlink canonicalization).
pub fn within_any<'a, I>(roots: I, candidate: &Path) -> Option<&'a PathBuf>
where
    I: IntoIterator<Item = &'a PathBuf>,
{
    roots
        .into_iter()
        .find(|r| r.is_dir() && within(r, candidate))
}

/// Open the OS file manager focused on `path`. Falls back to opening the
/// enclosing folder for files. Errors as a `String` for direct use from
/// Tauri commands.
pub fn reveal_in_os(path: &Path) -> Result<(), String> {
    let target = if path.is_file() {
        path.parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&target)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("explorer")
            .arg(&target)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(&target)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn within_blocks_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path();
        assert!(within(tmp, &tmp.join("foo.strudel")));
        assert!(within(tmp, &tmp.join("sub").join("bar.strudel")));
        assert!(!within(tmp, &PathBuf::from("/etc/passwd")));
        assert!(!within(tmp, &tmp.join("..").join("escape.strudel")));
        assert!(!within(
            tmp,
            &tmp.join("nonexistent")
                .join("..")
                .join("..")
                .join("escape.strudel")
        ));
        assert!(!within(tmp, &PathBuf::from("relative/escape.strudel")));
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            let dangling = tmp.join("dangling.strudel");
            std::os::unix::fs::symlink(outside.path().join("nope.strudel"), &dangling).unwrap();
            assert!(!within(tmp, &dangling));

            let escape_dir = tmp.join("escape_dir");
            std::os::unix::fs::symlink(outside.path(), &escape_dir).unwrap();
            assert!(!within(tmp, &escape_dir.join("child.strudel")));
        }
    }

    #[test]
    fn list_excludes_hidden_and_unknown_extensions() {
        let dir = std::env::temp_dir().join("cycletron_lib_test_list");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".hidden.strudel"), "").unwrap();
        fs::write(dir.join("song.strudel"), "").unwrap();
        fs::write(dir.join("pattern.js"), "").unwrap();
        fs::write(dir.join("set.show.toml"), "").unwrap();
        fs::write(dir.join("ignore.png"), "").unwrap();
        fs::write(dir.join("config.toml"), "").unwrap();
        fs::create_dir_all(dir.join("subfolder")).unwrap();

        let entries = list_dir(&dir).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"song.strudel"));
        assert!(names.contains(&"pattern.js"));
        assert!(names.contains(&"set.show.toml"));
        assert!(!names.contains(&"config.toml"));
        assert!(names.contains(&"subfolder"));
        assert!(!names.contains(&".hidden.strudel"));
        assert!(!names.contains(&"ignore.png"));
        // Folders first.
        assert_eq!(entries[0].name, "subfolder");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_changes_only_case() {
        let dir = std::env::temp_dir().join(format!("cycletron-case-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Foo.strudel"), "").unwrap();
        rename_path(&dir.join("Foo.strudel"), &dir.join("foo.strudel")).unwrap();
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["foo.strudel"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v1_settings_upgrade_and_folders_deduplicate() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let root_dir = tmp.path().join("root");
        let ext_a = tmp.path().join("ext_a");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&root_dir).unwrap();
        fs::create_dir_all(&ext_a).unwrap();

        // v1 JSON without `folders` loads cleanly as schema v2 with empty `folders`.
        fs::write(
            data_dir.join(LIBRARY_SETTINGS_FILE),
            serde_json::json!({
                "schema_version": 1,
                "root": root_dir,
            })
            .to_string(),
        )
        .unwrap();
        let loaded = LibrarySettings::load_or_default(&data_dir);
        assert_eq!(loaded.schema_version, 2);
        assert_eq!(loaded.root, root_dir);
        assert!(loaded.folders.is_empty());

        // Saving strips empty entries, duplicates, and any folder matching `root`.
        let unmounted = tmp.path().join("unmounted_drive").join("songs");
        let settings = LibrarySettings {
            schema_version: 2,
            root: root_dir.clone(),
            folders: vec![
                PathBuf::new(),
                root_dir.clone(),
                ext_a.clone(),
                ext_a.join("."),
                unmounted.clone(),
                unmounted.clone(),
            ],
        };
        settings.save(&data_dir).unwrap();

        let reloaded = LibrarySettings::load_or_default(&data_dir);
        assert_eq!(reloaded.schema_version, 2);
        assert_eq!(reloaded.folders, vec![ext_a, unmounted]);
    }

    #[test]
    fn within_any_matches_active_roots_and_blocks_escaping_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("lib");
        let ext = tmp.path().join("ext");
        let missing = tmp.path().join("missing_ext");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&lib).unwrap();
        fs::create_dir_all(&ext).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let roots = vec![lib.clone(), missing.clone(), ext.clone()];
        assert_eq!(within_any(&roots, &lib.join("a.strudel")), Some(&lib));
        assert_eq!(within_any(&roots, &ext.join("sub/b.strudel")), Some(&ext));
        assert_eq!(within_any(&roots, &missing.join("c.strudel")), None);
        assert_eq!(within_any(&roots, &outside.join("d.strudel")), None);

        #[cfg(unix)]
        {
            let link_out = ext.join("escape_link");
            std::os::unix::fs::symlink(&outside, &link_out).unwrap();
            assert_eq!(within_any(&roots, &link_out.join("secret.strudel")), None);
        }
    }

    #[test]
    fn prepare_root_with_options_respects_zero_litter() {
        let tmp = tempfile::tempdir().unwrap();
        let clean_root = tmp.path().join("clean_lib");
        prepare_root_with_options(&clean_root, false).unwrap();
        assert!(clean_root.is_dir());
        assert!(!clean_root.join("Demos").exists());
        assert!(!clean_root.join(".cycletron-demos").exists());
        assert!(!clean_root.join("Packs").exists());

        let seeded_root = tmp.path().join("seeded_lib");
        prepare_root(&seeded_root).unwrap();
        assert!(seeded_root.join("Demos").is_dir());
        assert!(seeded_root.join(".cycletron-demos").is_file());
        assert!(!seeded_root.join("Packs").exists());
    }
}
