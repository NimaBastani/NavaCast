//! External programs that can sit beside `navad`.
//!
//! An empty setting, or the default program name, uses that file next to this
//! executable when it is there, and otherwise the name so the system `PATH`
//! is searched. A path the owner set is used unchanged.

use std::path::{Path, PathBuf};

/// Resolve `configured` using the directory that contains the running executable.
pub fn resolve(configured: &str, name: &str) -> String {
    let dir = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf));
    resolve_in(dir.as_deref(), configured, name)
}

/// Same as [`resolve`], with the executable directory supplied by the caller.
pub fn resolve_in(dir: Option<&Path>, configured: &str, name: &str) -> String {
    let configured = configured.trim();
    if is_explicit(configured, name) {
        return configured.to_string();
    }
    if let Some(dir) = dir {
        if let Some(found) = beside(dir, name) {
            return found.to_string_lossy().into_owned();
        }
    }
    if configured.is_empty() { name.to_string() } else { configured.to_string() }
}

/// A path or a program name other than the default tool. Those are not rewritten.
fn is_explicit(configured: &str, name: &str) -> bool {
    if configured.is_empty() {
        return false;
    }
    if Path::new(configured).components().count() != 1 {
        return true;
    }
    let lower = configured.to_ascii_lowercase();
    let def = name.to_ascii_lowercase();
    lower != def && lower != format!("{def}.exe")
}

fn beside(dir: &Path, name: &str) -> Option<PathBuf> {
    for candidate in candidate_names(name) {
        let path = dir.join(&candidate);
        if is_executable_file(&path) {
            return Some(path);
        }
    }
    None
}

fn candidate_names(name: &str) -> Vec<String> {
    let mut names = vec![name.to_string()];
    #[cfg(windows)]
    if !name.to_ascii_lowercase().ends_with(".exe") {
        names.push(format!("{name}.exe"));
    }
    names
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return meta.permissions().mode() & 0o111 != 0;
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("navacast-tool-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn executable(path: &Path, body: &[u8]) {
        fs::write(path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(path, perms).unwrap();
        }
    }

    #[test]
    fn empty_setting_uses_the_copy_beside_the_executable() {
        let dir = scratch("beside");
        let bin = dir.join("yt-dlp");
        executable(&bin, b"#!/bin/sh\nexit 0\n");
        assert_eq!(resolve_in(Some(&dir), "", "yt-dlp"), bin.to_string_lossy());
        assert_eq!(resolve_in(Some(&dir), "yt-dlp", "yt-dlp"), bin.to_string_lossy());
        assert_eq!(resolve_in(Some(&dir), "yt-dlp.exe", "yt-dlp"), bin.to_string_lossy());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_path_is_not_replaced_by_the_copy_beside_the_executable() {
        let dir = scratch("explicit");
        executable(&dir.join("yt-dlp"), b"#!/bin/sh\nexit 0\n");
        executable(&dir.join("ffmpeg"), b"#!/bin/sh\nexit 0\n");
        assert_eq!(resolve_in(Some(&dir), "/opt/yt-dlp", "yt-dlp"), "/opt/yt-dlp");
        assert_eq!(resolve_in(Some(&dir), "/opt/yt dl/yt-dlp", "yt-dlp"), "/opt/yt dl/yt-dlp");
        assert_eq!(resolve_in(Some(&dir), r"C:\Tools\yt-dlp.exe", "yt-dlp"), r"C:\Tools\yt-dlp.exe");
        assert_eq!(resolve_in(Some(&dir), "my-yt-dlp", "yt-dlp"), "my-yt-dlp");
        assert_eq!(resolve_in(Some(&dir), "/usr/bin/ffmpeg", "ffmpeg"), "/usr/bin/ffmpeg");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_or_non_executable_copy_falls_back_to_the_name() {
        let dir = scratch("fallback");
        assert_eq!(resolve_in(Some(&dir), "", "yt-dlp"), "yt-dlp");
        assert_eq!(resolve_in(Some(&dir), "ffmpeg", "ffmpeg"), "ffmpeg");
        assert_eq!(resolve_in(None, "", "ffmpeg"), "ffmpeg");
        #[cfg(unix)]
        {
            fs::write(dir.join("ffmpeg"), b"not executable").unwrap();
            assert_eq!(resolve_in(Some(&dir), "", "ffmpeg"), "ffmpeg");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
