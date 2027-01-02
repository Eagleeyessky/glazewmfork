use std::{
  path::PathBuf,
  time::{Duration, Instant, SystemTime},
};

/// Debounced, atomic-save-safe configuration file watcher with zero
/// external crate dependencies and zero directory handle locks.
///
/// Tracks `(mtime, len)` and `FNV-1a 64` content hashes so:
/// - Atomic editor saves (VS Code, Neovim, Helix, Notepad++) never break
///   watches or trigger mid-write empty-file reloads.
/// - Rapid multi-write bursts coalesce cleanly after `debounce`.
/// - Syntax errors while editing are reported once per broken content hash
///   instead of spamming warnings every tick.
pub struct ConfigWatcher {
  path: PathBuf,
  last_loaded_hash: Option<u64>,
  last_failed_hash: Option<u64>,
  last_seen_meta: Option<(Option<SystemTime>, u64)>,
  pending_since: Option<Instant>,
  debounce: Duration,
}

impl ConfigWatcher {
  #[must_use]
  pub fn new(path: PathBuf, initial_content: &str) -> Self {
    let meta = std::fs::metadata(&path)
      .ok()
      .map(|m| (m.modified().ok(), m.len()));
    let hash = if initial_content.is_empty() {
      std::fs::read(&path).ok().map(|b| fnv1a_64(&b))
    } else {
      Some(fnv1a_64(initial_content.as_bytes()))
    };

    Self {
      path,
      last_loaded_hash: hash,
      last_failed_hash: None,
      last_seen_meta: meta,
      pending_since: None,
      debounce: Duration::from_millis(200),
    }
  }

  /// Records that `content` was successfully loaded (prevents a manual
  /// `wm-reload-config` from immediately re-triggering an automatic
  /// reload).
  pub fn mark_loaded(&mut self, content: &str) {
    self.last_loaded_hash = Some(fnv1a_64(content.as_bytes()));
    self.last_failed_hash = None;
    self.pending_since = None;
    self.last_seen_meta = std::fs::metadata(&self.path)
      .ok()
      .map(|m| (m.modified().ok(), m.len()));
  }

  /// Records that the file content failed to parse by re-hashing the
  /// current bytes on disk (avoiding a TOCTOU race where a newer edit
  /// arrived between `poll()` and `UserConfig::reload()`).
  pub fn mark_failed_from_disk(&mut self, fallback_hash: u64) {
    let disk_hash = std::fs::read(&self.path)
      .ok()
      .filter(|b| !b.is_empty())
      .map_or(fallback_hash, |b| fnv1a_64(&b));
    self.last_failed_hash = Some(disk_hash);
    self.pending_since = None;
    self.last_seen_meta = std::fs::metadata(&self.path)
      .ok()
      .map(|m| (m.modified().ok(), m.len()));
  }

  /// Polls the config file on disk and returns `Some(content_hash)` once a
  /// genuinely changed, non-empty file has settled for at least
  /// `debounce`.
  pub fn poll(&mut self, now: Instant) -> Option<u64> {
    let meta = std::fs::metadata(&self.path).ok()?;
    let len = meta.len();
    if len == 0 {
      // File is mid-truncation/atomic write; wait for non-empty content.
      return None;
    }

    let sig = (meta.modified().ok(), len);
    if self.last_seen_meta != Some(sig) {
      self.last_seen_meta = Some(sig);
      self.pending_since = Some(now);
      return None;
    }

    let since = self.pending_since?;
    if now.saturating_duration_since(since) < self.debounce {
      return None;
    }

    self.pending_since = None;
    let bytes = std::fs::read(&self.path).ok()?;
    if bytes.is_empty() {
      return None;
    }

    let hash = fnv1a_64(&bytes);
    if Some(hash) == self.last_loaded_hash
      || Some(hash) == self.last_failed_hash
    {
      return None;
    }

    Some(hash)
  }
}

/// Fast, deterministic 64-bit `FNV-1a` content hash.
#[must_use]
pub(crate) fn fnv1a_64(bytes: &[u8]) -> u64 {
  const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
  const PRIME: u64 = 0x0100_0000_01b3;
  let mut hash = OFFSET_BASIS;
  for &b in bytes {
    hash ^= u64::from(b);
    hash = hash.wrapping_mul(PRIME);
  }
  hash
}

#[cfg(test)]
mod tests {
  use super::*;

  fn temp_config_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
      "glazewm_cfg_watch_{}_{}.yaml",
      std::process::id(),
      name
    ))
  }

  #[test]
  fn config_watcher_debounces_ignores_empty_and_dedups_failed_hashes() {
    let path = temp_config_path("debounce");
    let initial = "general:\n  auto_reload_config: true\n";
    std::fs::write(&path, initial).unwrap();

    let mut watcher = ConfigWatcher::new(path.clone(), initial);
    let t0 = Instant::now();

    // Unchanged file never triggers reload.
    assert_eq!(watcher.poll(t0), None);
    assert_eq!(watcher.poll(t0 + Duration::from_secs(1)), None);

    // Truncated mid-save empty file is safely ignored.
    std::fs::write(&path, "").unwrap();
    assert_eq!(watcher.poll(t0 + Duration::from_secs(2)), None);

    // Writing changed bytes arms debounce; must not fire before 200 ms.
    let updated = "general:\n  auto_reload_config: true\n  focus_follows_cursor: true\n";
    std::fs::write(&path, updated).unwrap();
    let t1 = t0 + Duration::from_secs(3);
    assert_eq!(watcher.poll(t1), None);
    assert_eq!(watcher.poll(t1 + Duration::from_millis(100)), None);

    // Fires cleanly once settled >= 200 ms.
    let hash = watcher.poll(t1 + Duration::from_millis(250));
    assert!(hash.is_some());
    let hash = hash.unwrap();

    // Marking failed suppresses repeated retries of identical broken YAML.
    watcher.mark_failed_from_disk(hash);
    assert_eq!(watcher.poll(t1 + Duration::from_secs(1)), None);

    // TOCTOU protection: if a newer broken edit lands on disk before
    // `mark_failed_from_disk` runs, it hashes the latest disk bytes rather
    // than poisoning an older hash.
    let newer_broken = "general:\n  invalid_yaml: [\n";
    std::fs::write(&path, newer_broken).unwrap();
    watcher.mark_failed_from_disk(hash);
    assert_eq!(watcher.poll(t1 + Duration::from_millis(1500)), None);

    // Subsequent valid edit triggers reload cleanly and `mark_loaded`
    // clears pending state.
    let fixed = "general:\n  focus_follows_cursor: false\n";
    std::fs::write(&path, fixed).unwrap();
    let t2 = t1 + Duration::from_secs(2);
    assert_eq!(watcher.poll(t2), None);
    assert!(watcher.poll(t2 + Duration::from_millis(250)).is_some());
    watcher.mark_loaded(fixed);
    assert_eq!(watcher.poll(t2 + Duration::from_secs(1)), None);

    let _ = std::fs::remove_file(&path);
  }
}
