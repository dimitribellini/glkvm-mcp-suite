//! SQLite FTS5 store (`ext4` only — strictly forbidden on `exfat` / `/userdata/media`).

use crate::segment::{build_summary, sanitize_fts_query, should_start_new_episode};
use anyhow::{bail, Context, Result};
use glkvm_core::ocr::truncate_chars;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAX_EPISODE_SUMMARY_CHARS: usize = 2000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EpisodeRecord {
    pub id: i64,
    pub start_ts: i64,
    pub end_ts: i64,
    pub title_hint: String,
    pub summary_text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_count: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureRecord {
    pub id: i64,
    pub episode_id: i64,
    pub ts: i64,
    pub dhash: String,
    pub width: u32,
    pub height: u32,
    pub title_hint: String,
    pub ocr_text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchHit {
    pub capture_id: i64,
    pub episode_id: i64,
    pub ts: i64,
    pub title_hint: String,
    pub snippet: String,
    pub rank: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_path: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbStats {
    pub episodes: u64,
    pub captures: u64,
    pub db_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordOutcome {
    pub capture_id: i64,
    pub episode_id: i64,
    pub new_episode: bool,
}

/// Thread-safe bundled SQLite FTS5 handle.
pub struct MemfabDb {
    path: PathBuf,
    conn: Mutex<Connection>,
}

impl MemfabDb {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        ensure_ext4_safe_path(&path)?;

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create memfab db directory {}", parent.display()))?;
        }

        let conn = Connection::open(&path)
            .with_context(|| format!("open sqlite db at {}", path.display()))?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA cache_size = -2000;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;

             CREATE TABLE IF NOT EXISTS episodes (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 start_ts INTEGER NOT NULL,
                 end_ts INTEGER NOT NULL,
                 title_hint TEXT NOT NULL,
                 summary_text TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS captures (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 episode_id INTEGER NOT NULL REFERENCES episodes(id) ON DELETE CASCADE,
                 ts INTEGER NOT NULL,
                 dhash TEXT NOT NULL,
                 width INTEGER NOT NULL,
                 height INTEGER NOT NULL,
                 title_hint TEXT NOT NULL,
                 ocr_text TEXT NOT NULL,
                 frame_path TEXT
             );

             CREATE INDEX IF NOT EXISTS idx_captures_ts ON captures(ts DESC);
             CREATE INDEX IF NOT EXISTS idx_captures_episode ON captures(episode_id, ts DESC);
             CREATE INDEX IF NOT EXISTS idx_episodes_end ON episodes(end_ts DESC);

             CREATE VIRTUAL TABLE IF NOT EXISTS captures_fts USING fts5(
                 title_hint,
                 ocr_text,
                 content='captures',
                 content_rowid='id',
                 tokenize='unicode61'
             );

             CREATE TRIGGER IF NOT EXISTS captures_ai AFTER INSERT ON captures BEGIN
                 INSERT INTO captures_fts(rowid, title_hint, ocr_text)
                 VALUES (new.id, new.title_hint, new.ocr_text);
             END;

             CREATE TRIGGER IF NOT EXISTS captures_ad AFTER DELETE ON captures BEGIN
                 INSERT INTO captures_fts(captures_fts, rowid, title_hint, ocr_text)
                 VALUES ('delete', old.id, old.title_hint, old.ocr_text);
             END;

             CREATE TRIGGER IF NOT EXISTS captures_au AFTER UPDATE ON captures BEGIN
                 INSERT INTO captures_fts(captures_fts, rowid, title_hint, ocr_text)
                 VALUES ('delete', old.id, old.title_hint, old.ocr_text);
                 INSERT INTO captures_fts(rowid, title_hint, ocr_text)
                 VALUES (new.id, new.title_hint, new.ocr_text);
             END;",
        )
        .context("initialize memfab SQLite schema & FTS5 triggers")?;

        Ok(Self {
            path,
            conn: Mutex::new(conn),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_capture(
        &self,
        ts: i64,
        dhash: &str,
        width: u32,
        height: u32,
        title_hint: &str,
        ocr_text: &str,
        frame_path: Option<&str>,
    ) -> Result<RecordOutcome> {
        let mut conn = self.conn.lock().expect("memfab db mutex poisoned");
        let tx = conn.transaction()?;

        let latest_ep: Option<(i64, i64, String, String)> = tx
            .query_row(
                "SELECT id, end_ts, title_hint, summary_text FROM episodes ORDER BY end_ts DESC, id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;

        let latest_cap_text: Option<String> = if let Some((ep_id, _, _, _)) = &latest_ep {
            tx.query_row(
                "SELECT ocr_text FROM captures WHERE episode_id = ?1 ORDER BY ts DESC, id DESC LIMIT 1",
                [ep_id],
                |row| row.get(0),
            )
            .optional()?
        } else {
            None
        };

        let (episode_id, new_episode) = match latest_ep {
            Some((ep_id, prev_ts, prev_title, prev_summary))
                if !should_start_new_episode(
                    prev_ts,
                    ts,
                    &prev_title,
                    title_hint,
                    latest_cap_text.as_deref().unwrap_or(""),
                    ocr_text,
                ) =>
            {
                let updated_summary =
                    build_summary(&prev_summary, ocr_text, MAX_EPISODE_SUMMARY_CHARS);
                let new_title = if title_hint.is_empty() {
                    prev_title
                } else {
                    title_hint.to_string()
                };
                tx.execute(
                    "UPDATE episodes SET end_ts = ?1, title_hint = ?2, summary_text = ?3 WHERE id = ?4",
                    params![ts, new_title, updated_summary, ep_id],
                )?;
                (ep_id, false)
            }
            _ => {
                let summary = build_summary("", ocr_text, MAX_EPISODE_SUMMARY_CHARS);
                tx.execute(
                    "INSERT INTO episodes (start_ts, end_ts, title_hint, summary_text) VALUES (?1, ?2, ?3, ?4)",
                    params![ts, ts, title_hint, summary],
                )?;
                (tx.last_insert_rowid(), true)
            }
        };

        tx.execute(
            "INSERT INTO captures (episode_id, ts, dhash, width, height, title_hint, ocr_text, frame_path)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                episode_id,
                ts,
                dhash,
                width,
                height,
                title_hint,
                ocr_text,
                frame_path
            ],
        )?;
        let capture_id = tx.last_insert_rowid();
        tx.commit()?;

        Ok(RecordOutcome {
            capture_id,
            episode_id,
            new_episode,
        })
    }

    pub fn latest_capture(&self) -> Result<Option<CaptureRecord>> {
        let conn = self.conn.lock().expect("memfab db mutex poisoned");
        conn.query_row(
            "SELECT id, episode_id, ts, dhash, width, height, title_hint, ocr_text, frame_path
             FROM captures ORDER BY ts DESC, id DESC LIMIT 1",
            [],
            row_to_capture,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn recent_captures(&self, limit: usize) -> Result<Vec<CaptureRecord>> {
        self.recent_captures_range(limit, None, None)
    }

    pub fn recent_captures_range(
        &self,
        limit: usize,
        since_ts: Option<i64>,
        until_ts: Option<i64>,
    ) -> Result<Vec<CaptureRecord>> {
        let conn = self.conn.lock().expect("memfab db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, episode_id, ts, dhash, width, height, title_hint, ocr_text, frame_path
             FROM captures
             WHERE (?1 IS NULL OR ts >= ?1)
               AND (?2 IS NULL OR ts <= ?2)
             ORDER BY ts DESC, id DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![since_ts, until_ts, limit as i64], row_to_capture)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn search_fts(
        &self,
        raw_query: &str,
        limit: usize,
        since_ts: Option<i64>,
        until_ts: Option<i64>,
    ) -> Result<Vec<SearchHit>> {
        let fts_query = sanitize_fts_query(raw_query);
        if fts_query.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.conn.lock().expect("memfab db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT c.id, c.episode_id, c.ts, c.title_hint,
                    snippet(captures_fts, 1, '[', ']', '...', 16) AS snip,
                    bm25(captures_fts, 2.0, 1.0) AS score,
                    c.frame_path
             FROM captures_fts
             JOIN captures c ON c.id = captures_fts.rowid
             WHERE captures_fts MATCH ?1
               AND (?2 IS NULL OR c.ts >= ?2)
               AND (?3 IS NULL OR c.ts <= ?3)
             ORDER BY score ASC, c.ts DESC
             LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![fts_query, since_ts, until_ts, limit as i64],
            |row| {
                Ok(SearchHit {
                    capture_id: row.get(0)?,
                    episode_id: row.get(1)?,
                    ts: row.get(2)?,
                    title_hint: row.get(3)?,
                    snippet: row.get(4)?,
                    rank: row.get(5)?,
                    frame_path: row.get(6)?,
                })
            },
        )?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn list_episodes(
        &self,
        limit: usize,
        offset: usize,
        since_ts: Option<i64>,
        until_ts: Option<i64>,
    ) -> Result<Vec<EpisodeRecord>> {
        let conn = self.conn.lock().expect("memfab db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT e.id, e.start_ts, e.end_ts, e.title_hint, e.summary_text,
                    COUNT(c.id) AS capture_count
             FROM episodes e
             LEFT JOIN captures c ON c.episode_id = e.id
             WHERE (?1 IS NULL OR e.end_ts >= ?1)
               AND (?2 IS NULL OR e.start_ts <= ?2)
             GROUP BY e.id
             ORDER BY e.end_ts DESC, e.id DESC
             LIMIT ?3 OFFSET ?4",
        )?;
        let rows = stmt.query_map(
            params![since_ts, until_ts, limit as i64, offset as i64],
            |row| {
                let sum: String = row.get(4)?;
                let (short, _) = truncate_chars(&sum, 400);
                Ok(EpisodeRecord {
                    id: row.get(0)?,
                    start_ts: row.get(1)?,
                    end_ts: row.get(2)?,
                    title_hint: row.get(3)?,
                    summary_text: short,
                    capture_count: Some(row.get(5)?),
                })
            },
        )?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn read_episode(
        &self,
        episode_id: i64,
        limit: usize,
    ) -> Result<Option<(EpisodeRecord, Vec<CaptureRecord>)>> {
        let conn = self.conn.lock().expect("memfab db mutex poisoned");
        let ep: Option<EpisodeRecord> = conn
            .query_row(
                "SELECT id, start_ts, end_ts, title_hint, summary_text FROM episodes WHERE id = ?1",
                [episode_id],
                |row| {
                    Ok(EpisodeRecord {
                        id: row.get(0)?,
                        start_ts: row.get(1)?,
                        end_ts: row.get(2)?,
                        title_hint: row.get(3)?,
                        summary_text: row.get(4)?,
                        capture_count: None,
                    })
                },
            )
            .optional()?;
        let Some(ep) = ep else {
            return Ok(None);
        };

        let mut stmt = conn.prepare(
            "SELECT id, episode_id, ts, dhash, width, height, title_hint, ocr_text, frame_path
             FROM captures WHERE episode_id = ?1 ORDER BY ts DESC, id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![episode_id, limit as i64], row_to_capture)?;
        let caps = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(Some((ep, caps)))
    }

    pub fn read_capture(&self, capture_id: i64) -> Result<Option<CaptureRecord>> {
        let conn = self.conn.lock().expect("memfab db mutex poisoned");
        conn.query_row(
            "SELECT id, episode_id, ts, dhash, width, height, title_hint, ocr_text, frame_path
             FROM captures WHERE id = ?1",
            [capture_id],
            row_to_capture,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn stats(&self) -> Result<DbStats> {
        let conn = self.conn.lock().expect("memfab db mutex poisoned");
        let episodes: i64 = conn.query_row("SELECT COUNT(*) FROM episodes", [], |r| r.get(0))?;
        let captures: i64 = conn.query_row("SELECT COUNT(*) FROM captures", [], |r| r.get(0))?;
        Ok(DbStats {
            episodes: episodes.max(0) as u64,
            captures: captures.max(0) as u64,
            db_bytes: sqlite_files_bytes(&self.path),
        })
    }

    /// Delete captures older than `max_age_days`, trim oldest rows if over `max_db_mb`, and checkpoint WAL.
    pub fn enforce_retention(
        &self,
        now_ts: i64,
        max_db_mb: u64,
        max_age_days: u64,
    ) -> Result<usize> {
        let conn = self.conn.lock().expect("memfab db mutex poisoned");
        let mut deleted = 0usize;

        if max_age_days > 0 {
            let cutoff = now_ts.saturating_sub((max_age_days as i64) * 86_400);
            deleted += conn.execute("DELETE FROM captures WHERE ts < ?1", [cutoff])?;
        }

        let max_bytes = max_db_mb.saturating_mul(1024 * 1024);
        if max_bytes > 0 {
            for _ in 0..8 {
                if sqlite_files_bytes(&self.path) <= max_bytes {
                    break;
                }
                let removed = conn.execute(
                    "DELETE FROM captures WHERE id IN (
                         SELECT id FROM captures ORDER BY ts ASC, id ASC
                         LIMIT MAX(1, (SELECT COUNT(*) / 10 FROM captures))
                     )",
                    [],
                )?;
                if removed == 0 {
                    break;
                }
                deleted += removed;
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            }
        }

        conn.execute(
            "DELETE FROM episodes WHERE id NOT IN (SELECT DISTINCT episode_id FROM captures)",
            [],
        )?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(deleted)
    }

    pub fn purge_all(&self) -> Result<u64> {
        let conn = self.conn.lock().expect("memfab db mutex poisoned");
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM captures", [], |r| r.get(0))?;
        conn.execute_batch(
            "DELETE FROM captures;
             DELETE FROM episodes;
             PRAGMA wal_checkpoint(TRUNCATE);
             VACUUM;",
        )?;
        Ok(count.max(0) as u64)
    }
}

fn row_to_capture(row: &rusqlite::Row<'_>) -> rusqlite::Result<CaptureRecord> {
    Ok(CaptureRecord {
        id: row.get(0)?,
        episode_id: row.get(1)?,
        ts: row.get(2)?,
        dhash: row.get(3)?,
        width: row.get(4)?,
        height: row.get(5)?,
        title_hint: row.get(6)?,
        ocr_text: row.get(7)?,
        frame_path: row.get(8)?,
    })
}

fn sqlite_files_bytes(db_path: &Path) -> u64 {
    let base = db_path.as_os_str().to_string_lossy();
    let mut total = 0u64;
    for suffix in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{base}{suffix}"));
        if let Ok(m) = std::fs::metadata(p) {
            total += m.len();
        }
    }
    total
}

fn ensure_ext4_safe_path(path: &Path) -> Result<()> {
    let s = path.to_string_lossy();
    if s == "/userdata/media" || s.starts_with("/userdata/media/") {
        bail!(
            "refusing to place SQLite database `{s}` on exfat `/userdata/media`; must reside on ext4 `/userdata/glkvm-mcp/`"
        );
    }
    #[cfg(target_os = "linux")]
    if let Ok(mounts) = std::fs::read_to_string("/proc/mounts") {
        let mut best_mount = "";
        let mut best_fs = "";
        for line in mounts.lines() {
            let mut parts = line.split_whitespace();
            let _dev = parts.next();
            let Some(mnt) = parts.next() else { continue };
            let Some(fstype) = parts.next() else { continue };
            if (s == mnt || s.starts_with(&format!("{}/", mnt.trim_end_matches('/'))))
                && mnt.len() > best_mount.len()
            {
                best_mount = mnt;
                best_fs = fstype;
            }
        }
        if best_fs.eq_ignore_ascii_case("exfat") || best_fs.eq_ignore_ascii_case("vfat") {
            bail!("refusing to place SQLite database `{s}` on {best_fs} mount `{best_mount}`");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_exfat_userdata_media_path() {
        let err = MemfabDb::open("/userdata/media/memfab.db")
            .err()
            .expect("should reject /userdata/media");
        assert!(err.to_string().contains("exfat"));
    }

    #[test]
    fn fts5_search_episodes_and_retention() {
        let dir = std::env::temp_dir().join(format!("glkvm-memfab-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = MemfabDb::open(dir.join("memfab.db")).expect("open memfab db");

        let r1 = db
            .record_capture(
                1000,
                "0000000000001111",
                1280,
                720,
                "Proxmox Login",
                "pve-dxb login: root\nhttps://192.168.8.50:8006",
                Some("2026-11-25/1000_0000000000001111.jpg"),
            )
            .unwrap();
        assert!(r1.new_episode);

        let r2 = db
            .record_capture(
                1015,
                "0000000000002222",
                1280,
                720,
                "Proxmox Login",
                "pve-dxb login: root\nhttps://192.168.8.50:8006\nPassword:",
                None,
            )
            .unwrap();
        assert!(!r2.new_episode);
        assert_eq!(r2.episode_id, r1.episode_id);

        let r3 = db
            .record_capture(
                2000,
                "0000000000003333",
                1280,
                720,
                "BIOS Utility",
                "UEFI Boot Order NVMe0 SSD Save Exit",
                None,
            )
            .unwrap();
        assert!(r3.new_episode);

        let hits = db.search_fts("192.168.8.50:8006", 10, None, None).unwrap();
        assert_eq!(hits.len(), 2);

        let hits2 = db.search_fts("Password:", 10, None, None).unwrap();
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].capture_id, r2.capture_id);

        let ranged = db
            .recent_captures_range(10, Some(1010), Some(1500))
            .unwrap();
        assert_eq!(ranged.len(), 1);
        assert_eq!(ranged[0].id, r2.capture_id);

        let deleted = db.enforce_retention(1000 + 35 * 86_400, 250, 30).unwrap();
        assert!(deleted >= 3);
        let st = db.stats().unwrap();
        assert_eq!(st.captures, 0);
        assert_eq!(st.episodes, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
