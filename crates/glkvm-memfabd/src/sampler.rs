//! Zero-token 10-second ambient screen sampler driving `MemfabDb` and `TimelapseStore`.

use crate::db::MemfabDb;
use crate::msd_guard::MsdInterlock;
use crate::segment::extract_title_hint;
use crate::timelapse::TimelapseStore;
use chrono::Utc;
use glkvm_core::config::AppConfig;
use glkvm_core::imaging::{dhash_hex, dhash_jpeg, hamming_distance};
use glkvm_core::kvmd::KvmdClient;
use glkvm_core::ocr::{OcrBoxesRequest, OcrClient};
use glkvm_core::ustreamer::UstreamerClient;
use std::sync::Arc;

const DHASH_CHANGE_THRESHOLD: u32 = 4;

pub struct SamplerContext {
    pub db: Arc<MemfabDb>,
    pub timelapse: Arc<TimelapseStore>,
    pub interlock: Arc<MsdInterlock>,
    pub kvmd: Arc<KvmdClient>,
    pub ustreamer: Arc<UstreamerClient>,
    pub ocr: Arc<OcrClient>,
    pub last_dhash: Option<u64>,
    pub cycle_count: u64,
}

impl SamplerContext {
    pub fn new(
        db: Arc<MemfabDb>,
        timelapse: Arc<TimelapseStore>,
        interlock: Arc<MsdInterlock>,
        kvmd: Arc<KvmdClient>,
        ustreamer: Arc<UstreamerClient>,
        ocr: Arc<OcrClient>,
    ) -> Self {
        Self {
            db,
            timelapse,
            interlock,
            kvmd,
            ustreamer,
            ocr,
            last_dhash: None,
            cycle_count: 0,
        }
    }

    /// Execute one deterministic sample tick (returns `true` if screen changed and was processed).
    pub async fn sample_once(&mut self, cfg: &AppConfig) -> anyhow::Result<bool> {
        if !cfg.memfab_enabled && !cfg.timelapse_enabled {
            return Ok(false);
        }

        self.cycle_count = self.cycle_count.saturating_add(1);
        let paused = self.interlock.refresh_from_kvmd(&self.kvmd).await;

        let jpeg = self.ustreamer.get_preview_snapshot(1280, 75).await?;
        let hash = dhash_jpeg(&jpeg)?;
        if let Some(prev) = self.last_dhash {
            if hamming_distance(prev, hash) <= DHASH_CHANGE_THRESHOLD {
                return Ok(false);
            }
        }

        let ts = Utc::now().timestamp();
        let hash_str = dhash_hex(hash);

        let frame_path = if cfg.timelapse_enabled && !paused {
            match self
                .timelapse
                .write_frame(ts, &hash_str, &jpeg, cfg.timelapse_max_gb, &self.interlock)
                .await
            {
                Ok(p) => p,
                Err(err) => {
                    tracing::warn!(error = %err, "timelapse write failed");
                    None
                }
            }
        } else {
            None
        };

        if cfg.memfab_enabled {
            match self.ocr.recognize(&OcrBoxesRequest::default()).await {
                Ok(resp) => {
                    let title_hint = extract_title_hint(&resp.lines);
                    let outcome = self.db.record_capture(
                        ts,
                        &hash_str,
                        resp.width,
                        resp.height,
                        &title_hint,
                        &resp.text,
                        frame_path.as_deref(),
                    )?;
                    tracing::debug!(
                        capture_id = outcome.capture_id,
                        episode_id = outcome.episode_id,
                        new_episode = outcome.new_episode,
                        lines = resp.lines.len(),
                        "indexed memfab capture"
                    );
                }
                Err(err) => {
                    // Fallback: still record timelapse metadata or warn cleanly without blocking sampler.
                    tracing::warn!(error = %err, "OCR call from sampler failed");
                }
            }

            if self.cycle_count.is_multiple_of(25) {
                let _ = self
                    .db
                    .enforce_retention(ts, cfg.memfab_max_db_mb, 30)
                    .map_err(|e| tracing::warn!(error = %e, "memfab retention check failed"));
            }
        }

        self.last_dhash = Some(hash);
        Ok(true)
    }
}
