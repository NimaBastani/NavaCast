//! One archive of the SQLite database and the library.
//!
//! The archive name is a UTC timestamp. Passwords and token secrets are already
//! hashes in the database, and neither a secret nor a password is written into
//! the file name or the log. Restore replaces `navad.db` and `media/` only.
//! A bad or truncated archive is rejected before those files are touched.
//! Every path is checked so the archive cannot write outside the data directory.

use crate::error::Error;
use crate::media;
use crate::store::Store;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BLOCK: usize = 512;
const MAX_ENTRY: u64 = 512 * 1024 * 1024;
const MAX_ARCHIVE: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Info {
    pub name: String,
    pub bytes: u64,
    pub created_at: i64,
}

pub fn create(store: &Store, data_dir: &Path) -> Result<Info, Error> {
    let backups = data_dir.join("backups");
    fs::create_dir_all(&backups)?;
    let name = archive_name(&backups);
    if !valid_name(&name) {
        return Err(Error::Invalid("backup name was rejected".into()));
    }
    let staging = backups.join(format!(".partial-{name}"));
    let _ = fs::remove_file(&staging);
    let snap = backups.join(format!(".snap-{name}"));
    let _ = fs::remove_file(&snap);
    store.snapshot_db(&snap)?;
    let db_bytes = fs::read(&snap)?;
    let _ = fs::remove_file(&snap);
    let mut entries = vec![("navad.db".to_string(), db_bytes)];
    let media_root = data_dir.join("media");
    if media_root.is_dir() {
        let mut names: Vec<_> = fs::read_dir(&media_root)?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_file())
            .map(|e| e.file_name())
            .collect();
        names.sort();
        for name in names {
            let id = name.to_string_lossy();
            if !media::valid_id(&id) {
                continue;
            }
            let path = media_root.join(id.as_ref());
            if path.is_symlink() {
                continue;
            }
            entries.push((format!("library/{id}"), fs::read(&path)?));
        }
    }
    let bytes = write_tar(&entries)?;
    {
        let mut file = fs::File::create(&staging)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    let dest = backups.join(&name);
    fs::rename(&staging, &dest)?;
    let meta = fs::metadata(&dest)?;
    eprintln!("navad: backup wrote {name}");
    Ok(Info { name, bytes: meta.len(), created_at: crate::store::now_ms() })
}

pub fn list(data_dir: &Path) -> Result<Vec<Info>, Error> {
    let backups = data_dir.join("backups");
    if !backups.is_dir() {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    for ent in fs::read_dir(&backups)? {
        let ent = ent?;
        let name = ent.file_name().to_string_lossy().to_string();
        if !valid_name(&name) {
            continue;
        }
        let path = checked_file(&backups, &name)?;
        let meta = fs::metadata(&path)?;
        let created_at = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis() as i64).unwrap_or(0);
        rows.push(Info { name, bytes: meta.len(), created_at });
    }
    rows.sort_by(|a, b| b.name.cmp(&a.name));
    Ok(rows)
}

pub fn read_archive(data_dir: &Path, name: &str) -> Result<Vec<u8>, Error> {
    let path = checked_file(&data_dir.join("backups"), name)?;
    Ok(fs::read(path)?)
}

/// Replace the live database and library. Recordings, backups, and anything
/// outside the data directory are left alone. On any problem the live files
/// stay as they were.
pub fn restore(store: &Store, data_dir: &Path, name: &str) -> Result<(), Error> {
    let bytes = read_archive(data_dir, name)?;
    let entries = parse_tar(&bytes)?;
    apply_entries(store, data_dir, &entries)?;
    eprintln!("navad: backup restored {name}");
    Ok(())
}

fn apply_entries(store: &Store, data_dir: &Path, entries: &[(String, Vec<u8>)]) -> Result<(), Error> {
    let data_dir = data_dir.canonicalize().unwrap_or_else(|_| data_dir.to_path_buf());
    let mut db: Option<&[u8]> = None;
    let mut library: Vec<(&str, &[u8])> = Vec::new();
    for (name, bytes) in entries {
        if name == "navad.db" {
            if db.is_some() {
                return Err(Error::Invalid("backup has more than one database".into()));
            }
            db = Some(bytes);
        } else if let Some(id) = library_id(name) {
            library.push((id, bytes));
        } else {
            return Err(Error::Invalid("backup has a path outside the data directory".into()));
        }
    }
    let db = db.ok_or_else(|| Error::Invalid("backup has no database".into()))?;
    if db.len() < 16 || &db[..16] != b"SQLite format 3\0" {
        return Err(Error::Invalid("backup database is not sqlite".into()));
    }
    let staging = data_dir.join("backups").join(format!(".staging-{}", crate::store::now_ms()));
    fs::create_dir_all(&staging)?;
    let staged_db = staging.join("navad.db");
    let staged_media = staging.join("media");
    fs::create_dir_all(&staged_media)?;
    if !inside(&data_dir, &staged_db)? || !inside(&data_dir, &staged_media)? {
        let _ = fs::remove_dir_all(&staging);
        return Err(Error::Invalid("backup path leaves the data directory".into()));
    }
    let prepared = (|| -> Result<(), Error> {
        fs::write(&staged_db, db)?;
        for (id, bytes) in &library {
            let path = staged_media.join(id);
            if !inside(&data_dir, &path)? {
                return Err(Error::Invalid("backup path leaves the data directory".into()));
            }
            fs::write(&path, bytes)?;
        }
        let conn = rusqlite::Connection::open(&staged_db)?;
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='users'",
            [],
            |r| r.get(0),
        )?;
        if n != 1 {
            return Err(Error::Invalid("backup database is not a navacast database".into()));
        }
        Ok(())
    })();
    if let Err(err) = prepared {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }
    let media_root = data_dir.join("media");
    let swapped = store.reopen_around(|| swap_live(store.db_path(), &staged_db, &media_root, &staged_media));
    let _ = fs::remove_dir_all(&staging);
    swapped
}

fn swap_live(live_db: &Path, new_db: &Path, live_media: &Path, new_media: &Path) -> Result<(), Error> {
    let db_prev = PathBuf::from(format!("{}.prev", live_db.display()));
    let media_prev = PathBuf::from(format!("{}.prev", live_media.display()));
    let _ = fs::remove_file(&db_prev);
    let _ = fs::remove_dir_all(&media_prev);
    let had_media = live_media.exists();
    if live_db.exists() {
        fs::rename(live_db, &db_prev)?;
    }
    if let Err(err) = fs::rename(new_db, live_db) {
        if db_prev.exists() {
            let _ = fs::rename(&db_prev, live_db);
        }
        return Err(err.into());
    }
    if had_media {
        if let Err(err) = fs::rename(live_media, &media_prev) {
            let _ = fs::rename(live_db, new_db);
            let _ = fs::rename(&db_prev, live_db);
            return Err(err.into());
        }
    }
    if let Err(err) = fs::rename(new_media, live_media) {
        if had_media {
            let _ = fs::rename(&media_prev, live_media);
        }
        let _ = fs::rename(live_db, new_db);
        let _ = fs::rename(&db_prev, live_db);
        return Err(err.into());
    }
    let _ = fs::remove_file(&db_prev);
    let _ = fs::remove_dir_all(&media_prev);
    let _ = fs::remove_file(PathBuf::from(format!("{}-wal", live_db.display())));
    let _ = fs::remove_file(PathBuf::from(format!("{}-shm", live_db.display())));
    Ok(())
}

pub fn spawn_nightly(store: Arc<Store>, data_dir: PathBuf, tz_offset_min: i32, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    thread::Builder::new().name("backup-nightly".into()).spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let wait = seconds_until_local_midnight(tz_offset_min);
            let mut left = wait;
            while left > Duration::from_secs(0) {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                let step = left.min(Duration::from_secs(30));
                thread::sleep(step);
                left = left.saturating_sub(step);
            }
            if stop.load(Ordering::SeqCst) {
                return;
            }
            if let Err(err) = create(&store, &data_dir) {
                eprintln!("navad: nightly backup failed: {err}");
            }
        }
    }).expect("backup nightly")
}

pub fn seconds_until_local_midnight(tz_offset_min: i32) -> Duration {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let offset = tz_offset_min as i64 * 60;
    let local = now.saturating_add(offset);
    let next = (local.div_euclid(86_400) + 1) * 86_400;
    let next_utc = next.saturating_sub(offset);
    Duration::from_secs(next_utc.saturating_sub(now).max(1) as u64)
}

pub fn valid_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("nava-") else { return false };
    let Some(rest) = rest.strip_suffix(".tar") else { return false };
    let (date, time) = match rest.split_once('-') {
        Some((d, t)) => (d, t),
        None => return false,
    };
    if date.len() != 8 || !date.bytes().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let time = time.split('-').next().unwrap_or(time);
    let extra_ok = match rest.split_once('-') {
        Some((_, tail)) => {
            let parts: Vec<_> = tail.split('-').collect();
            parts[0].len() == 6 && parts[0].bytes().all(|c| c.is_ascii_digit())
                && (parts.len() == 1 || (parts.len() == 2 && !parts[1].is_empty() && parts[1].bytes().all(|c| c.is_ascii_digit())))
        }
        None => false,
    };
    let _ = time;
    extra_ok
}

fn archive_name(dir: &Path) -> String {
    let stamp = utc_stamp();
    let mut name = format!("nava-{stamp}.tar");
    let mut n = 2u32;
    while dir.join(&name).exists() {
        name = format!("nava-{stamp}-{n}.tar");
        n += 1;
    }
    name
}

fn utc_stamp() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let days = secs / 86_400;
    let tod = secs % 86_400;
    let (y, m, d) = civil(days);
    let hh = tod / 3600;
    let mm = (tod % 3600) / 60;
    let ss = tod % 60;
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}")
}

fn civil(days: u64) -> (i32, u32, u32) {
    let z = days as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m as u32, d as u32)
}

fn library_id(name: &str) -> Option<&str> {
    let id = name.strip_prefix("library/")?;
    if media::valid_id(id) { Some(id) } else { None }
}

fn checked_file(dir: &Path, name: &str) -> Result<PathBuf, Error> {
    if !valid_name(name) || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(Error::NotFound);
    }
    let path = dir.join(name);
    let meta = fs::symlink_metadata(&path).map_err(|_| Error::NotFound)?;
    if !meta.file_type().is_file() {
        return Err(Error::NotFound);
    }
    let root = dir.canonicalize().map_err(|_| Error::NotFound)?;
    let canon = path.canonicalize().map_err(|_| Error::NotFound)?;
    if canon.parent() != Some(root.as_path()) {
        return Err(Error::Invalid("backup path leaves the data directory".into()));
    }
    Ok(canon)
}

fn inside(root: &Path, path: &Path) -> Result<bool, Error> {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut probe = path.to_path_buf();
    if !probe.exists() {
        if let Some(parent) = probe.parent() {
            let parent = parent.canonicalize().unwrap_or_else(|_| parent.to_path_buf());
            probe = parent.join(path.file_name().unwrap_or_default());
        }
    }
    for c in probe.components() {
        if matches!(c, Component::ParentDir) {
            return Ok(false);
        }
    }
    Ok(probe.starts_with(&root))
}

struct Item {
    name: String,
    data: Vec<u8>,
}

fn parse_tar(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>, Error> {
    if bytes.len() < BLOCK * 2 {
        return Err(Error::Invalid("backup archive is truncated".into()));
    }
    if bytes.len() as u64 > MAX_ARCHIVE {
        return Err(Error::Invalid("backup archive is too large".into()));
    }
    let mut i = 0usize;
    let mut out = Vec::new();
    let mut zeros = 0u8;
    while i + BLOCK <= bytes.len() {
        let header = &bytes[i..i + BLOCK];
        i += BLOCK;
        if header.iter().all(|b| *b == 0) {
            zeros += 1;
            if zeros >= 2 {
                if bytes[i..].iter().any(|b| *b != 0) {
                    return Err(Error::Invalid("backup archive is truncated".into()));
                }
                return finish(out);
            }
            continue;
        }
        if zeros != 0 {
            return Err(Error::Invalid("backup archive is truncated".into()));
        }
        if !checksum_ok(header) {
            return Err(Error::Invalid("backup archive is damaged".into()));
        }
        let typeflag = header[156];
        if typeflag == b'1' || typeflag == b'2' || typeflag == b'L' || typeflag == b'K' || typeflag == b'g' || typeflag == b'x' {
            return Err(Error::Invalid("backup archive is not allowed to contain links".into()));
        }
        let name = entry_name(header)?;
        let size = octal(&header[124..136])?;
        if size > MAX_ENTRY {
            return Err(Error::Invalid("backup archive is too large".into()));
        }
        let padded = ((size as usize + BLOCK - 1) / BLOCK) * BLOCK;
        if size as usize > bytes.len() - i || padded > bytes.len() - i {
            return Err(Error::Invalid("backup archive is truncated".into()));
        }
        if typeflag != 0 && typeflag != b'0' && typeflag != b'5' {
            return Err(Error::Invalid("backup archive has an unsupported entry".into()));
        }
        if typeflag != b'5' {
            let data = bytes[i..i + size as usize].to_vec();
            out.push(Item { name, data });
        }
        i += padded;
    }
    Err(Error::Invalid("backup archive is truncated".into()))
}

fn finish(items: Vec<Item>) -> Result<Vec<(String, Vec<u8>)>, Error> {
    let mut db = false;
    let mut out = Vec::new();
    for item in items {
        if item.name == "navad.db" {
            db = true;
        } else if library_id(&item.name).is_none() {
            return Err(Error::Invalid("backup has a path outside the data directory".into()));
        }
        if item.name.contains('\0') || item.name.contains('\\') || item.name.starts_with('/') || item.name.contains("..") {
            return Err(Error::Invalid("backup has a path outside the data directory".into()));
        }
        out.push((item.name, item.data));
    }
    if !db {
        return Err(Error::Invalid("backup has no database".into()));
    }
    Ok(out)
}

fn entry_name(header: &[u8]) -> Result<String, Error> {
    let name = cstr(&header[..100]);
    let prefix = cstr(&header[345..500]);
    let full = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
    if full.is_empty() || full.contains('\0') || full.as_bytes().iter().any(|c| *c < 0x20) {
        return Err(Error::Invalid("backup has a bad path".into()));
    }
    Ok(full)
}

fn cstr(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

fn checksum_ok(header: &[u8]) -> bool {
    let stored = match octal(&header[148..156]) {
        Ok(n) => n,
        Err(_) => return false,
    };
    let mut sum = 0u64;
    for (i, b) in header.iter().enumerate() {
        if (148..156).contains(&i) {
            sum += b' ' as u64;
        } else {
            sum += *b as u64;
        }
    }
    sum == stored
}

fn octal(bytes: &[u8]) -> Result<u64, Error> {
    let text = cstr(bytes);
    let text = text.trim();
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).map_err(|_| Error::Invalid("backup archive is damaged".into()))
}

fn write_tar(entries: &[(String, Vec<u8>)]) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    for (name, data) in entries {
        if name.len() > 100 {
            return Err(Error::Invalid("backup path is too long".into()));
        }
        let mut header = [0u8; BLOCK];
        header[..name.len()].copy_from_slice(name.as_bytes());
        write_octal(&mut header[100..108], 0o644);
        write_octal(&mut header[108..116], 0);
        write_octal(&mut header[116..124], 0);
        write_octal(&mut header[124..136], data.len() as u64);
        write_octal(&mut header[136..148], 0);
        header[156] = b'0';
        header[257..262].copy_from_slice(b"ustar");
        header[263..265].copy_from_slice(b"00");
        let sum = {
            let mut n = 0u64;
            for (i, b) in header.iter().enumerate() {
                if (148..156).contains(&i) {
                    n += b' ' as u64;
                } else {
                    n += *b as u64;
                }
            }
            n
        };
        let text = format!("{sum:06o}\0 ");
        header[148..156].copy_from_slice(text.as_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(data);
        let pad = (BLOCK - (data.len() % BLOCK)) % BLOCK;
        out.extend(std::iter::repeat(0).take(pad));
    }
    out.extend(std::iter::repeat(0).take(BLOCK * 2));
    Ok(out)
}

fn write_octal(slot: &mut [u8], value: u64) {
    let text = format!("{:0width$o}", value, width = slot.len() - 1);
    let bytes = text.as_bytes();
    let n = bytes.len().min(slot.len() - 1);
    slot[..n].copy_from_slice(&bytes[bytes.len() - n..]);
    slot[n] = 0;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth;

    fn temp_store() -> (Arc<Store>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("nava-backup-{}-{}", std::process::id(), crate::store::now_ms()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("media")).unwrap();
        let store = Arc::new(Store::open(&dir.join("navad.db")).unwrap());
        (store, dir)
    }

    #[test]
    fn bad_backup_does_not_destroy_the_live_db() {
        let (store, dir) = temp_store();
        let secret = "plain-secret-not-a-hash";
        store.create_user("ada", "hash-only-value", "user").unwrap();
        store.create_station("ada-id", "Night", "night", "kept", "jazz").unwrap();
        let media_id = "0123456789abcdef0123456789abcdef";
        fs::write(dir.join("media").join(media_id), b"LIVE-LIBRARY").unwrap();
        let outside = dir.join("outside-secret.txt");
        assert!(!outside.exists());

        let info = create(&store, &dir).unwrap();
        assert!(valid_name(&info.name), "{}", info.name);
        assert!(!info.name.contains(secret));
        let good = fs::read(dir.join("backups").join(&info.name)).unwrap();
        assert!(!good.windows(secret.len()).any(|w| w == secret.as_bytes()));

        let marker = store.station_by_slug("night").unwrap().unwrap();
        let live_before = fs::read(dir.join("media").join(media_id)).unwrap();

        fs::write(dir.join("backups").join("nava-20200101-000000.tar"), b"not a tar").unwrap();
        let err = restore(&store, &dir, "nava-20200101-000000.tar").unwrap_err();
        assert!(err.to_string().contains("truncated") || err.to_string().contains("damaged"), "{err}");
        assert_eq!(store.station_by_slug("night").unwrap().unwrap().id, marker.id);
        assert_eq!(fs::read(dir.join("media").join(media_id)).unwrap(), live_before);
        assert!(!outside.exists());

        let mut evil = write_tar(&[
            ("navad.db".into(), b"SQLite format 3\0xxxx".to_vec()),
            ("../outside-secret.txt".into(), secret.as_bytes().to_vec()),
        ]).unwrap();
        evil.truncate(evil.len() / 2);
        fs::write(dir.join("backups").join("nava-20200101-000001.tar"), &evil).unwrap();
        let err = restore(&store, &dir, "nava-20200101-000001.tar").unwrap_err();
        assert!(err.to_string().contains("truncated") || err.to_string().contains("outside") || err.to_string().contains("damaged"), "{err}");
        assert_eq!(store.station_by_slug("night").unwrap().unwrap().name, "Night");
        assert_eq!(fs::read(dir.join("media").join(media_id)).unwrap(), b"LIVE-LIBRARY");
        assert!(!outside.exists());
        assert!(!dir.join("backups").join("outside-secret.txt").exists());

        let slip = write_tar(&[
            ("navad.db".into(), good_db_bytes()),
            ("../outside-secret.txt".into(), b"pwned".to_vec()),
        ]).unwrap();
        fs::write(dir.join("backups").join("nava-20200101-000002.tar"), &slip).unwrap();
        let err = restore(&store, &dir, "nava-20200101-000002.tar").unwrap_err();
        assert!(err.to_string().contains("outside") || err.to_string().contains("path"), "{err}");
        assert!(store.station_by_slug("night").unwrap().is_some());
        assert_eq!(fs::read(dir.join("media").join(media_id)).unwrap(), b"LIVE-LIBRARY");
        assert!(!outside.exists());
        let _ = auth::hash_token("unused");
        let _ = fs::remove_dir_all(&dir);
    }

    fn good_db_bytes() -> Vec<u8> {
        let dir = std::env::temp_dir().join(format!("nava-backup-db-{}", crate::store::now_ms()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("navad.db")).unwrap();
        store.create_station("", "Kept", "kept", "", "").unwrap();
        store.snapshot_db(&dir.join("snap.db")).unwrap();
        let bytes = fs::read(dir.join("snap.db")).unwrap();
        let _ = fs::remove_dir_all(&dir);
        bytes
    }

    #[test]
    fn restore_replaces_the_database_and_library_only() {
        let (store, dir) = temp_store();
        store.create_station("", "Night", "night", "", "").unwrap();
        let id = "abcdef0123456789abcdef0123456789";
        fs::write(dir.join("media").join(id), b"TRACK").unwrap();
        fs::create_dir_all(dir.join("recordings")).unwrap();
        fs::write(dir.join("recordings").join("keep.mp3"), b"REC").unwrap();
        let info = create(&store, &dir).unwrap();
        fs::write(dir.join("media").join(id), b"CHANGED").unwrap();
        store.create_station("", "Later", "later", "", "").unwrap();
        restore(&store, &dir, &info.name).unwrap();
        assert!(store.station_by_slug("night").unwrap().is_some());
        assert!(store.station_by_slug("later").unwrap().is_none());
        assert_eq!(fs::read(dir.join("media").join(id)).unwrap(), b"TRACK");
        assert_eq!(fs::read(dir.join("recordings").join("keep.mp3")).unwrap(), b"REC");
        let _ = fs::remove_dir_all(&dir);
    }
}
