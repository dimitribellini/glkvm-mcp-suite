//! MSD-interlocked Screen Timelapse ring storage on `/userdata/media/.glkvm-timelapse/` (`exfat`).

use crate::msd_guard::MsdInterlock;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use glkvm_core::imaging::process_screenshot;
use glkvm_core::memfab::TimelapseDayInfo;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelapseFrameInfo {
    pub frame_id: String,
    pub ts: i64,
    pub dhash: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default)]
pub struct TimelapseStats {
    pub frames: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub struct TimelapseStore {
    root: PathBuf,
}

impl TimelapseStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Write a single JPEG frame under `YYYY-MM-DD/<ts>_<dhash>.jpg` using a short-lived handle, or return `Ok(None)` if paused.
    pub async fn write_frame(
        &self,
        ts: i64,
        dhash: &str,
        jpeg: &[u8],
        max_gb: u64,
        interlock: &MsdInterlock,
    ) -> Result<Option<String>> {
        let _guard = interlock.io_lock.lock().await;
        if interlock.is_paused() {
            return Ok(None);
        }

        let dt: DateTime<Utc> = DateTime::from_timestamp(ts, 0).unwrap_or_else(Utc::now);
        let date_dir = dt.format("%Y-%m-%d").to_string();
        let rel = format!("{date_dir}/{ts}_{dhash}.jpg");
        let full_dir = self.root.join(&date_dir);
        let full_path = self.root.join(&rel);

        let jpeg_owned = jpeg.to_vec();
        let root_clone = self.root.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            std::fs::create_dir_all(&full_dir)
                .with_context(|| format!("create timelapse dir {}", full_dir.display()))?;
            {
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .open(&full_path)
                    .with_context(|| format!("open timelapse frame {}", full_path.display()))?;
                f.write_all(&jpeg_owned)?;
                f.flush()?;
            }
            prune_ring(&root_clone, max_gb.saturating_mul(1024 * 1024 * 1024))?;
            Ok(())
        })
        .await
        .context("timelapse write task panicked")??;

        Ok(Some(rel))
    }

    pub async fn list_frames(
        &self,
        limit: usize,
        since_ts: Option<i64>,
        until_ts: Option<i64>,
        interlock: &MsdInterlock,
    ) -> Result<Vec<TimelapseFrameInfo>> {
        self.list_frames_for_date(None, limit, since_ts, until_ts, interlock)
            .await
    }

    pub async fn list_frames_for_date(
        &self,
        date: Option<&str>,
        limit: usize,
        since_ts: Option<i64>,
        until_ts: Option<i64>,
        interlock: &MsdInterlock,
    ) -> Result<Vec<TimelapseFrameInfo>> {
        let date_owned = date
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(ref d) = date_owned {
            validate_date_dir(d)?;
        }
        let _guard = interlock.io_lock.lock().await;
        if interlock.is_paused() {
            bail!("timelapse access paused while USB MSD is connected");
        }
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || {
            let mut entries = if let Some(ref d) = date_owned {
                collect_frames_for_day(&root, d)?
            } else {
                collect_frames(&root)?
            };
            entries.retain(|f| {
                since_ts.is_none_or(|s| f.ts >= s) && until_ts.is_none_or(|u| f.ts <= u)
            });
            entries.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| b.frame_id.cmp(&a.frame_id)));
            entries.truncate(limit);
            Ok(entries)
        })
        .await
        .context("timelapse list task panicked")?
    }

    pub async fn list_days(&self, interlock: &MsdInterlock) -> Result<Vec<TimelapseDayInfo>> {
        let _guard = interlock.io_lock.lock().await;
        if interlock.is_paused() {
            bail!("timelapse access paused while USB MSD is connected");
        }
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || collect_days(&root))
            .await
            .context("timelapse days task panicked")?
    }

    pub async fn read_raw_frame(
        &self,
        frame_id: &str,
        interlock: &MsdInterlock,
    ) -> Result<Vec<u8>> {
        validate_rel_frame_id(frame_id)?;
        let _guard = interlock.io_lock.lock().await;
        if interlock.is_paused() {
            bail!("timelapse access paused while USB MSD is connected");
        }
        let path = self.root.join(frame_id);
        tokio::task::spawn_blocking(move || {
            std::fs::read(&path).with_context(|| format!("read timelapse frame {}", path.display()))
        })
        .await
        .context("timelapse read task panicked")?
    }

    pub async fn purge(&self, interlock: &MsdInterlock) -> Result<u64> {
        let _guard = interlock.io_lock.lock().await;
        if interlock.is_paused() {
            bail!("timelapse purge blocked while USB MSD is connected");
        }
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || -> Result<u64> {
            let frames = collect_frames(&root)?;
            let mut removed = 0u64;
            for f in frames {
                let full = root.join(&f.frame_id);
                if std::fs::remove_file(&full).is_ok() {
                    removed += 1;
                    if let Some(parent) = full.parent() {
                        if std::fs::read_dir(parent)
                            .map(|mut it| it.next().is_none())
                            .unwrap_or(false)
                        {
                            let _ = std::fs::remove_dir(parent);
                        }
                    }
                }
            }
            Ok(removed)
        })
        .await
        .context("timelapse purge task panicked")?
    }

    pub async fn read_frame(
        &self,
        frame_id: &str,
        max_width: u32,
        quality: u8,
        interlock: &MsdInterlock,
    ) -> Result<(Vec<u8>, u32, u32)> {
        validate_rel_frame_id(frame_id)?;
        let _guard = interlock.io_lock.lock().await;
        if interlock.is_paused() {
            bail!("timelapse access paused while USB MSD is connected");
        }
        let path = self.root.join(frame_id);
        let raw = tokio::task::spawn_blocking(move || {
            std::fs::read(&path).with_context(|| format!("read timelapse frame {}", path.display()))
        })
        .await
        .context("timelapse read task panicked")??;

        let proc = process_screenshot(&raw, None, max_width, quality)?;
        Ok((proc.jpeg, proc.width, proc.height))
    }

    pub fn stats_cached_safe(&self, interlock: &MsdInterlock) -> TimelapseStats {
        if interlock.is_paused() || !self.root.exists() {
            return TimelapseStats::default();
        }
        let Ok(frames) = collect_frames(&self.root) else {
            return TimelapseStats::default();
        };
        let bytes = frames.iter().map(|f| f.bytes).sum();
        TimelapseStats {
            frames: frames.len() as u64,
            bytes,
        }
    }
}

fn validate_rel_frame_id(rel: &str) -> Result<()> {
    let p = Path::new(rel);
    if rel.is_empty() || p.is_absolute() {
        bail!("invalid frameId `{rel}`");
    }
    for comp in p.components() {
        match comp {
            Component::Normal(_) => {}
            _ => bail!("invalid path component in frameId `{rel}`"),
        }
    }
    if !rel.ends_with(".jpg") {
        bail!("frameId must refer to a .jpg file");
    }
    Ok(())
}

fn validate_date_dir(date: &str) -> Result<()> {
    let bytes = date.as_bytes();
    let valid = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit());
    if !valid {
        bail!("invalid timelapse date `{date}` (expected YYYY-MM-DD)");
    }
    Ok(())
}

fn collect_days(root: &Path) -> Result<Vec<TimelapseDayInfo>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut days = Vec::new();
    for day_entry in std::fs::read_dir(root)? {
        let day_entry = day_entry?;
        if !day_entry.metadata()?.is_dir() {
            continue;
        }
        let date = day_entry.file_name().to_string_lossy().into_owned();
        if validate_date_dir(&date).is_err() {
            continue;
        }
        let frames = collect_frames_for_day(root, &date)?;
        if !frames.is_empty() {
            let bytes = frames.iter().map(|f| f.bytes).sum();
            days.push(TimelapseDayInfo {
                date,
                count: frames.len() as u64,
                bytes,
            });
        }
    }
    days.sort_by(|a, b| b.date.cmp(&a.date));
    Ok(days)
}

fn collect_frames_for_day(root: &Path, day_name: &str) -> Result<Vec<TimelapseFrameInfo>> {
    let day_dir = root.join(day_name);
    if !day_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for file_entry in std::fs::read_dir(day_dir)? {
        let file_entry = file_entry?;
        let meta = file_entry.metadata()?;
        if !meta.is_file() {
            continue;
        }
        let fname = file_entry.file_name().to_string_lossy().into_owned();
        if !fname.ends_with(".jpg") {
            continue;
        }
        let stem = fname.trim_end_matches(".jpg");
        let mut parts = stem.splitn(2, '_');
        let ts = parts
            .next()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let dhash = parts.next().unwrap_or("").to_string();
        out.push(TimelapseFrameInfo {
            frame_id: format!("{day_name}/{fname}"),
            ts,
            dhash,
            bytes: meta.len(),
        });
    }
    Ok(out)
}

fn collect_frames(root: &Path) -> Result<Vec<TimelapseFrameInfo>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for day_entry in std::fs::read_dir(root)? {
        let day_entry = day_entry?;
        if !day_entry.metadata()?.is_dir() {
            continue;
        }
        let day_name = day_entry.file_name().to_string_lossy().into_owned();
        out.extend(collect_frames_for_day(root, &day_name)?);
    }
    Ok(out)
}

fn prune_ring(root: &Path, max_bytes: u64) -> Result<()> {
    if max_bytes == 0 {
        return Ok(());
    }
    let mut frames = collect_frames(root)?;
    let mut total: u64 = frames.iter().map(|f| f.bytes).sum();
    if total <= max_bytes {
        return Ok(());
    }
    frames.sort_by(|a, b| a.ts.cmp(&b.ts).then_with(|| a.frame_id.cmp(&b.frame_id)));
    for f in frames {
        if total <= max_bytes {
            break;
        }
        let full = root.join(&f.frame_id);
        if std::fs::remove_file(&full).is_ok() {
            total = total.saturating_sub(f.bytes);
            if let Some(parent) = full.parent() {
                if std::fs::read_dir(parent)
                    .map(|mut it| it.next().is_none())
                    .unwrap_or(false)
                {
                    let _ = std::fs::remove_dir(parent);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn timelapse_writes_respects_msd_interlock_and_blocks_traversal() {
        let dir = std::env::temp_dir().join(format!("glkvm-tl-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TimelapseStore::new(&dir);

        let paused = MsdInterlock::new_for_test(true);
        assert!(store
            .write_frame(1700000000, "aabbccddeeff0011", b"fakejpg", 1, &paused)
            .await
            .unwrap()
            .is_none());

        let active = MsdInterlock::new_for_test(false);
        let rel = store
            .write_frame(1700000010, "aabbccddeeff0022", b"fakejpg2", 1, &active)
            .await
            .unwrap()
            .expect("should write when unlocked");
        assert!(rel.ends_with("1700000010_aabbccddeeff0022.jpg"));

        let listed = store.list_frames(10, None, None, &active).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].frame_id, rel);

        assert!(store.list_frames(10, None, None, &paused).await.is_err());
        assert!(store
            .read_frame("../etc/passwd", 640, 60, &active)
            .await
            .is_err());

        let days = store.list_days(&active).await.unwrap();
        assert_eq!(days.len(), 1);
        assert_eq!(days[0].count, 1);

        let raw = store.read_raw_frame(&rel, &active).await.unwrap();
        assert_eq!(raw, b"fakejpg2");

        assert!(store.purge(&paused).await.is_err());
        let purged = store.purge(&active).await.unwrap();
        assert_eq!(purged, 1);
        assert!(store.list_days(&active).await.unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
