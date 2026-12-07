//! GLKVM native `/run/kvmd/ocr-service.sock` 4-byte LE binary protocol server.

use crate::engine::OcrBackend;
use anyhow::{bail, Context, Result};
use glkvm_core::ratelimit::RateLimiter;
use glkvm_core::ustreamer::UstreamerClient;
use serde::Deserialize;
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

const ERR_SENTINEL: u32 = 0xFFFF_FFFF;
const MAX_REQ_BYTES: u32 = 64 * 1024;

#[derive(Debug, Deserialize)]
struct KvmdOcrCrop {
    #[serde(default = "neg_one")]
    left: i32,
    #[serde(default = "neg_one")]
    top: i32,
    #[serde(default = "neg_one")]
    right: i32,
    #[serde(default = "neg_one")]
    bottom: i32,
}

const fn neg_one() -> i32 {
    -1
}

/// Serve GLKVM's native `/run/kvmd/ocr-service.sock` binary protocol until shutdown.
pub async fn serve_kvmd_ocr_socket(
    sock_path: &Path,
    backend: Arc<dyn OcrBackend>,
    ustreamer: Arc<UstreamerClient>,
    limiter: Arc<RateLimiter>,
) -> Result<()> {
    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if sock_path.exists() {
        let _ = std::fs::remove_file(sock_path);
    }
    let listener =
        UnixListener::bind(sock_path).with_context(|| format!("bind {}", sock_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o666))?;
    }

    tracing::info!(socket = %sock_path.display(), "kvmd ocr-service socket listening");

    loop {
        let (stream, _) = listener.accept().await?;
        let backend = backend.clone();
        let ustreamer = ustreamer.clone();
        let limiter = limiter.clone();
        tokio::spawn(async move {
            if let Err(err) = handle_client(stream, backend, ustreamer, limiter).await {
                tracing::debug!(error = %err, "ocr-service client error");
            }
        });
    }
}

pub async fn handle_client(
    mut stream: UnixStream,
    backend: Arc<dyn OcrBackend>,
    ustreamer: Arc<UstreamerClient>,
    limiter: Arc<RateLimiter>,
) -> Result<()> {
    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .await
        .context("read request length")?;
    let req_len = u32::from_le_bytes(len_buf);
    if req_len == 0 || req_len > MAX_REQ_BYTES {
        write_error(&mut stream, "invalid OCR request length").await?;
        return Ok(());
    }

    let mut payload = vec![0u8; req_len as usize];
    stream
        .read_exact(&mut payload)
        .await
        .context("read request JSON")?;

    let res = process_request(&payload, backend.as_ref(), &ustreamer, &limiter).await;
    match res {
        Ok(text) => {
            let bytes = text.as_bytes();
            let len_le = (bytes.len() as u32).to_le_bytes();
            stream.write_all(&len_le).await?;
            stream.write_all(bytes).await?;
        }
        Err(err) => {
            write_error(&mut stream, &err.to_string()).await?;
        }
    }
    stream.flush().await?;
    Ok(())
}

async fn process_request(
    payload: &[u8],
    backend: &dyn OcrBackend,
    ustreamer: &UstreamerClient,
    limiter: &RateLimiter,
) -> Result<String> {
    if let Err(wait) = limiter.try_acquire() {
        bail!(
            "OCR rate limit exceeded (max 2 req/s); retry after {} ms",
            wait.as_millis()
        );
    }
    let crop: KvmdOcrCrop = serde_json::from_slice(payload).context("parse kvmd OCR JSON")?;
    let jpeg = ustreamer.get_snapshot().await?;
    let mut img = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
        .context("decode ustreamer JPEG")?;

    let w = img.width() as i32;
    let h = img.height() as i32;
    let x1 = if crop.left >= 0 { crop.left.min(w) } else { 0 };
    let y1 = if crop.top >= 0 { crop.top.min(h) } else { 0 };
    let x2 = if crop.right >= 0 {
        crop.right.min(w)
    } else {
        w
    };
    let y2 = if crop.bottom >= 0 {
        crop.bottom.min(h)
    } else {
        h
    };
    if x2 > x1 && y2 > y1 && (x1 > 0 || y1 > 0 || x2 < w || y2 < h) {
        img = img.crop_imm(x1 as u32, y1 as u32, (x2 - x1) as u32, (y2 - y1) as u32);
    }

    let boxes = backend.recognize(&img)?;
    let joined = boxes
        .into_iter()
        .map(|b| b.text)
        .collect::<Vec<_>>()
        .join("\n");
    Ok(joined)
}

async fn write_error(stream: &mut UnixStream, msg: &str) -> Result<()> {
    let bytes = msg.as_bytes();
    stream.write_all(&ERR_SENTINEL.to_le_bytes()).await?;
    stream
        .write_all(&(bytes.len() as u32).to_le_bytes())
        .await?;
    stream.write_all(bytes).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::OcrBackend;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use axum::Router;
    use glkvm_core::ocr::OcrBox;
    use image::codecs::jpeg::JpegEncoder;
    use image::{Rgb, RgbImage};
    use std::io::Cursor;

    struct MockBackend {
        fail: bool,
    }

    impl OcrBackend for MockBackend {
        fn recognize(&self, _img: &image::DynamicImage) -> Result<Vec<OcrBox>> {
            if self.fail {
                bail!("mock NPU fault");
            }
            Ok(vec![OcrBox {
                text: "Hello KVM".into(),
                confidence: 0.99,
                x: 0.1,
                y: 0.1,
                w: 0.2,
                h: 0.05,
                cx: 0.2,
                cy: 0.125,
            }])
        }
        fn sdk_version(&self) -> Option<String> {
            Some("2.4.2a2".into())
        }
        fn is_ready(&self) -> bool {
            !self.fail
        }
    }

    fn tiny_jpeg() -> Vec<u8> {
        let img = RgbImage::from_pixel(64, 64, Rgb([10, 20, 30]));
        let mut buf = Vec::new();
        JpegEncoder::new_with_quality(Cursor::new(&mut buf), 80)
            .encode(img.as_raw(), 64, 64, image::ExtendedColorType::Rgb8)
            .unwrap();
        buf
    }

    #[tokio::test]
    async fn kvmd_binary_protocol_success_and_error_sentinel() {
        let tmp = std::env::temp_dir().join(format!("glkvm-ocr-proto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let ustream_sock = tmp.join("ustreamer.sock");
        let jpg = tiny_jpeg();
        let listener = UnixListener::bind(&ustream_sock).unwrap();
        let app = Router::new().route(
            "/snapshot",
            get(move || {
                let b = jpg.clone();
                async move { (StatusCode::OK, b).into_response() }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mut client, server) = UnixStream::pair().unwrap();
        let ustreamer = Arc::new(UstreamerClient::new(&ustream_sock));
        let limiter = Arc::new(RateLimiter::per_second(10));
        tokio::spawn(async move {
            handle_client(
                server,
                Arc::new(MockBackend { fail: false }),
                ustreamer,
                limiter,
            )
            .await
            .unwrap();
        });

        let req = br#"{"left":-1,"top":-1,"right":-1,"bottom":-1}"#;
        client
            .write_all(&(req.len() as u32).to_le_bytes())
            .await
            .unwrap();
        client.write_all(req).await.unwrap();
        let mut len_buf = [0u8; 4];
        client.read_exact(&mut len_buf).await.unwrap();
        let tlen = u32::from_le_bytes(len_buf);
        assert_ne!(tlen, ERR_SENTINEL);
        let mut out = vec![0u8; tlen as usize];
        client.read_exact(&mut out).await.unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "Hello KVM");

        // Error path -> 0xFFFFFFFF + err_len + msg
        let (mut client2, server2) = UnixStream::pair().unwrap();
        let ustreamer2 = Arc::new(UstreamerClient::new(&ustream_sock));
        let limiter2 = Arc::new(RateLimiter::per_second(10));
        tokio::spawn(async move {
            handle_client(
                server2,
                Arc::new(MockBackend { fail: true }),
                ustreamer2,
                limiter2,
            )
            .await
            .unwrap();
        });
        client2
            .write_all(&(req.len() as u32).to_le_bytes())
            .await
            .unwrap();
        client2.write_all(req).await.unwrap();
        client2.read_exact(&mut len_buf).await.unwrap();
        assert_eq!(u32::from_le_bytes(len_buf), ERR_SENTINEL);
        client2.read_exact(&mut len_buf).await.unwrap();
        let elen = u32::from_le_bytes(len_buf);
        let mut err_bytes = vec![0u8; elen as usize];
        client2.read_exact(&mut err_bytes).await.unwrap();
        assert!(String::from_utf8(err_bytes)
            .unwrap()
            .contains("mock NPU fault"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
