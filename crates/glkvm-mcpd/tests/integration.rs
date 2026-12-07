use axum::body::Body;
use glkvm_core::auth::generate_api_key;
use glkvm_core::config::AppConfig;
use glkvm_core::kvmd::KvmdClient;
use glkvm_core::memfab::MemfabClient;
use glkvm_core::ocr::OcrClient;
use glkvm_core::ustreamer::UstreamerClient;
use glkvm_mcpd::app::{build_router, LiveConfig};
use glkvm_mcpd::media::MediaSessionManager;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use image::codecs::jpeg::JpegEncoder;
use image::{Rgb, RgbImage};
use serde_json::{json, Value};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tower::ServiceExt;

#[derive(Default)]
struct MockKvmdState {
    calls: Vec<(String, String, Instant)>,
    keyboard_online: bool,
    mouse_online: bool,
    mouse_absolute: bool,
}

fn synthetic_jpeg() -> Vec<u8> {
    let mut img = RgbImage::new(320, 240);
    for y in 0..240 {
        for x in 0..320 {
            img.put_pixel(x, y, Rgb([(x % 255) as u8, (y % 255) as u8, 64]));
        }
    }
    let mut buf = Vec::new();
    JpegEncoder::new_with_quality(Cursor::new(&mut buf), 75)
        .encode(img.as_raw(), 320, 240, image::ExtendedColorType::Rgb8)
        .unwrap();
    buf
}

async fn spawn_mock_kvmd(sock: PathBuf, state: Arc<Mutex<MockKvmdState>>) {
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let state = state.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = raw.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("GET").to_string();
                let target = parts.next().unwrap_or("/").to_string();
                let body = raw
                    .split_once("\r\n\r\n")
                    .map(|(_, b)| b.to_string())
                    .unwrap_or_default();

                let resp_json = {
                    let mut st = state.lock().unwrap();
                    st.calls
                        .push((format!("{method} {target}"), body, Instant::now()));
                    if target == "/info" {
                        json!({"ok": true, "result": {"auth": {"enabled": true}}})
                    } else if target == "/hid" {
                        let active = if st.mouse_absolute { "usb" } else { "usb_rel" };
                        json!({
                            "ok": true,
                            "result": {
                                "busy": false,
                                "connected": true,
                                "enabled": true,
                                "online": true,
                                "keyboard": {"online": st.keyboard_online, "outputs": {"active": "", "available": []}},
                                "mouse": {"online": st.mouse_online, "absolute": st.mouse_absolute, "outputs": {"active": active, "available": ["usb", "usb_rel"]}}
                            }
                        })
                    } else if target.starts_with("/hid/set_params") {
                        if target.contains("mouse_output=usb_rel") {
                            st.mouse_absolute = false;
                        } else if target.contains("mouse_output=usb") {
                            st.mouse_absolute = true;
                        }
                        json!({"ok": true, "result": {}})
                    } else {
                        json!({"ok": true, "result": {}})
                    }
                };

                let body_str = resp_json.to_string();
                let http_resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body_str.len(),
                    body_str
                );
                let _ = stream.write_all(http_resp.as_bytes()).await;
            });
        }
    });
}

async fn spawn_mock_ustreamer(sock: PathBuf, jpeg: Vec<u8>) {
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let jpeg = jpeg.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                let target = raw
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if target == "/state" {
                    let body = r#"{"ok":true,"result":{"h264":{"fps":60,"online":true}}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        jpeg.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(&jpeg).await;
                }
            });
        }
    });
}

#[derive(Clone)]
struct MockOcrScreen {
    frame_hash: String,
    lines: Vec<Value>,
}

async fn spawn_mock_ocr(sock: PathBuf, screen: Arc<Mutex<MockOcrScreen>>) {
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let screen = screen.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                let target = raw
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body = if target == "/health" {
                    json!({
                        "ok": true,
                        "engine": "rknn",
                        "modelsLoaded": true,
                        "sdkVersion": "2.4.2a2"
                    })
                    .to_string()
                } else {
                    let sc = screen.lock().unwrap();
                    let text = sc
                        .lines
                        .iter()
                        .filter_map(|v| v.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n");
                    json!({
                        "frameHash": sc.frame_hash,
                        "width": 1920,
                        "height": 1080,
                        "elapsedMs": 85,
                        "text": text,
                        "lines": sc.lines,
                    })
                    .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
}

async fn mcp_post(
    router: &axum::Router,
    token: Option<&str>,
    session_id: Option<&str>,
    body: Value,
) -> (StatusCode, Option<String>, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/api/mcp")
        .header("Host", "192.168.8.105")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream");
    if let Some(t) = token {
        builder = builder.header("Authorization", format!("Bearer {t}"));
    }
    if let Some(sid) = session_id {
        builder = builder.header("Mcp-Session-Id", sid);
        builder = builder.header("MCP-Protocol-Version", "2025-03-26");
    }
    let req = builder.body(Body::from(body.to_string())).unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let sid_out = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json_val = if bytes.is_empty() {
        Value::Null
    } else {
        let s = String::from_utf8_lossy(&bytes);
        serde_json::from_str(&s).unwrap_or_else(|_| {
            // Handle SSE framed response if rmcp emits text/event-stream.
            for line in s.lines() {
                if let Some(data) = line.strip_prefix("data:") {
                    if let Ok(v) = serde_json::from_str::<Value>(data.trim()) {
                        return v;
                    }
                }
            }
            json!({"raw": s.to_string()})
        })
    };
    (status, sid_out, json_val)
}

#[tokio::test]
async fn end_to_end_auth_tools_hid_safety_and_hash_short_circuit() {
    let tmp = std::env::temp_dir().join(format!("glkvm-integ-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let kvmd_sock = tmp.join("kvmd.sock");
    let ustreamer_sock = tmp.join("ustreamer.sock");
    let ocr_sock = tmp.join("ocr-boxes.sock");
    let memfab_sock = tmp.join("memfab.sock");
    let pion_sock = tmp.join("pion-ws.sock");
    let janus_sock = tmp.join("janus-ws.sock");
    std::fs::write(&pion_sock, b"").unwrap();
    let audit_log = tmp.join("audit.log");
    let activity_log = tmp.join("activity.jsonl");
    let glweb_index = tmp.join("glweb_index.html");
    std::fs::write(
        &glweb_index,
        "<!doctype html><html><body><div id=\"app\"></div></body></html>",
    )
    .unwrap();

    let kvmd_state = Arc::new(Mutex::new(MockKvmdState {
        calls: Vec::new(),
        keyboard_online: true,
        mouse_online: true,
        mouse_absolute: true,
    }));
    let ocr_screen = Arc::new(Mutex::new(MockOcrScreen {
        frame_hash: "0011223344556677".to_string(),
        lines: vec![
            json!({"text": "Welcome", "confidence": 0.98, "x": 0.1, "y": 0.1, "w": 0.2, "h": 0.05, "cx": 0.2, "cy": 0.125}),
            json!({"text": "Login", "confidence": 0.99, "x": 0.4, "y": 0.5, "w": 0.1, "h": 0.06, "cx": 0.45, "cy": 0.53}),
        ],
    }));
    spawn_mock_kvmd(kvmd_sock.clone(), kvmd_state.clone()).await;
    spawn_mock_ustreamer(ustreamer_sock.clone(), synthetic_jpeg()).await;
    spawn_mock_ocr(ocr_sock.clone(), ocr_screen.clone()).await;
    let memfab_interlocks = Arc::new(Mutex::new(Vec::<(bool, Instant)>::new()));
    spawn_mock_memfab(memfab_sock.clone(), memfab_interlocks.clone()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (api_key, digest) = generate_api_key().unwrap();
    let cfg_path = tmp.join("config.json");
    let mut cfg = AppConfig {
        mcp_enabled: false,
        api_key_sha256: digest,
        ..AppConfig::default()
    };
    glkvm_core::config::save_config_atomic(&cfg_path, &cfg).unwrap();

    let alerts_log = tmp.join("alerts.jsonl");
    let live_cfg = Arc::new(LiveConfig::from_path(cfg_path.clone()));
    let router = build_router(
        live_cfg,
        Arc::new(KvmdClient::new(&kvmd_sock)),
        Arc::new(UstreamerClient::new(&ustreamer_sock)),
        Arc::new(OcrClient::new(&ocr_sock)),
        Arc::new(MemfabClient::new(&memfab_sock)),
        Arc::new(MediaSessionManager::new(&pion_sock, &janus_sock)),
        audit_log,
        activity_log,
        alerts_log,
        glweb_index,
    );

    // 1. mcp_enabled=false -> 403
    let (st, _, _) = mcp_post(
        &router,
        Some(&api_key),
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Enable MCP and keep destructive_ops_enabled=false
    cfg.mcp_enabled = true;
    std::thread::sleep(Duration::from_millis(20));
    glkvm_core::config::save_config_atomic(&cfg_path, &cfg).unwrap();

    // 2. Missing / wrong Bearer -> 401
    let (st, _, _) = mcp_post(
        &router,
        None,
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, _, _) = mcp_post(
        &router,
        Some("glk_mcp_wrong"),
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // 3. Initialize -> 200 + Mcp-Session-Id
    let (st, sid, _init_val) = mcp_post(
        &router,
        Some(&api_key),
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "integ", "version": "0.1"}
            }
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let sid = sid.expect("expected mcp-session-id");

    let (st, _, _) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
    assert!(st.is_success());

    // 4. tools/list hides kvm_power/kvm_msd when destructive_ops_enabled=false
    let (st, _, tools_val) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let tools_str = tools_val.to_string();
    assert!(
        tools_str.len() < 4000,
        "tools/list schema too large: {} bytes",
        tools_str.len()
    );
    assert!(tools_str.contains("kvm_inspect"));
    assert!(tools_str.contains("kvm_input"));
    assert!(!tools_str.contains("kvm_power"));
    assert!(!tools_str.contains("kvm_msd"));

    // 5. Reject KEY_A (evdev blocked) & x=1.5 (out of bounds, no clamp)
    let (_, _, evdev_resp) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "kvm_input",
                "arguments": {
                    "steps": [{"action": "keys", "keys": ["KEY_A"]}]
                }
            }
        }),
    )
    .await;
    assert!(
        evdev_resp.get("error").is_some(),
        "expected JSON-RPC invalid_params for KEY_A: {evdev_resp}"
    );

    let (_, _, oob_resp) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "kvm_input",
                "arguments": {
                    "steps": [{"action": "move", "x": 1.5, "y": 0.5}]
                }
            }
        }),
    )
    .await;
    assert_eq!(
        oob_resp.pointer("/result/isError").and_then(Value::as_bool),
        Some(true),
        "expected out-of-bounds rejection: {oob_resp}"
    );

    // 6. Chord + type ordering & >= 25ms dwell (no stuck modifier)
    let (_, _, chord_resp) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "kvm_input",
                "arguments": {
                    "verify": "none",
                    "steps": [
                        {"action": "keys", "keys": ["ControlLeft", "KeyC"]},
                        {"action": "type", "text": "hello"}
                    ]
                }
            }
        }),
    )
    .await;
    assert_eq!(
        chord_resp
            .pointer("/result/isError")
            .and_then(Value::as_bool),
        Some(false),
        "unexpected error in chord+type: {chord_resp}"
    );

    {
        let st = kvmd_state.lock().unwrap();
        let seq: Vec<&str> = st.calls.iter().map(|(c, _, _)| c.as_str()).collect();
        let idx_ctrl_dn = seq
            .iter()
            .position(|c| c.contains("key=ControlLeft&state=true"))
            .unwrap();
        let idx_c_dn = seq
            .iter()
            .position(|c| c.contains("key=KeyC&state=true"))
            .unwrap();
        let idx_c_up = seq
            .iter()
            .position(|c| c.contains("key=KeyC&state=false"))
            .unwrap();
        let idx_ctrl_up = seq
            .iter()
            .position(|c| c.contains("key=ControlLeft&state=false"))
            .unwrap();
        let idx_print = seq.iter().position(|c| c.contains("/hid/print")).unwrap();
        assert!(
            idx_ctrl_dn < idx_c_dn
                && idx_c_dn < idx_c_up
                && idx_c_up < idx_ctrl_up
                && idx_ctrl_up < idx_print
        );
        assert!(
            st.calls[idx_c_up].2.duration_since(st.calls[idx_c_dn].2) >= Duration::from_millis(24)
        );
        assert_eq!(st.calls[idx_print].1, "hello");
    }

    // 6b. Phase 2: default kvm_inspect (mode="text") + mode="diff" + 5-step click_text login macro + wait(searchText)
    let (st, _, ocr_txt) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 50,
            "method": "tools/call",
            "params": {"name": "kvm_inspect", "arguments": {}}
        }),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let ocr_s = ocr_txt.to_string();
    assert!(ocr_s.contains("Welcome") && ocr_s.contains("Login"));

    // Update mock OCR screen and verify mode="diff" only reports newly added line
    {
        let mut sc = ocr_screen.lock().unwrap();
        sc.frame_hash = "8899aabbccddeeff".to_string();
        sc.lines.push(json!({"text": "Ready", "confidence": 0.97, "x": 0.2, "y": 0.7, "w": 0.1, "h": 0.05, "cx": 0.25, "cy": 0.725}));
    }
    tokio::time::sleep(Duration::from_millis(550)).await;
    let (_, _, ocr_diff) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 51,
            "method": "tools/call",
            "params": {"name": "kvm_inspect", "arguments": {"mode": "diff"}}
        }),
    )
    .await;
    let diff_text = ocr_diff
        .pointer("/result/content/0/text")
        .unwrap()
        .as_str()
        .unwrap();
    assert!(diff_text.contains("Ready"));
    assert!(!diff_text.contains("Welcome"));

    // 1-turn batched macro: click_text("Login") + type("admin") + keys(["Enter"]) + wait_ms + verify="diff"
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (_, _, macro_resp) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 52,
            "method": "tools/call",
            "params": {
                "name": "kvm_input",
                "arguments": {
                    "steps": [
                        {"action": "click_text", "text": "login"},
                        {"action": "type", "text": "admin"},
                        {"action": "keys", "keys": ["Enter"]},
                        {"action": "wait_ms", "ms": 20}
                    ],
                    "verify": "diff"
                }
            }
        }),
    )
    .await;
    let macro_text = macro_resp
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        macro_text.contains("\"completedSteps\":4"),
        "macro={macro_resp}"
    );
    assert!(kvmd_state
        .lock()
        .unwrap()
        .calls
        .iter()
        .any(|(c, _, _)| c.contains("/hid/events/send_mouse_move?to_x=-3277&to_y=1966")));

    // wait(searchText="Ready")
    tokio::time::sleep(Duration::from_millis(550)).await;
    let (_, _, wait_resp) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 53,
            "method": "tools/call",
            "params": {
                "name": "kvm_inspect",
                "arguments": {"mode": "wait", "searchText": "Ready", "timeoutSec": 2}
            }
        }),
    )
    .await;
    let wait_text = wait_resp
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(wait_text.contains("\"found\":true"), "wait={wait_resp}");

    // 7. Disconnected USB keyboard fails fast
    kvmd_state.lock().unwrap().keyboard_online = false;
    let (_, _, disconn_resp) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "kvm_input",
                "arguments": {"action": "type", "text": "test"}
            }
        }),
    )
    .await;
    assert_eq!(
        disconn_resp
            .pointer("/result/isError")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert!(disconn_resp.to_string().contains("disconnected"));

    // 8. Screenshot + ifChangedSince short-circuit
    let (_, _, shot1) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {"name": "kvm_inspect", "arguments": {"mode": "screenshot"}}
        }),
    )
    .await;
    let meta_text = shot1
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .unwrap();
    let meta: Value = serde_json::from_str(meta_text).unwrap();
    let frame_hash = meta["frameHash"].as_str().unwrap();
    assert_eq!(
        shot1
            .pointer("/result/content/1/type")
            .and_then(Value::as_str),
        Some("image")
    );

    let (_, _, shot2) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid),
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "kvm_inspect",
                "arguments": {"mode": "screenshot", "ifChangedSince": frame_hash}
            }
        }),
    )
    .await;
    assert!(shot2.pointer("/result/content/1").is_none());
    assert!(shot2.to_string().contains("unchanged"));

    // 9. DELETE /api/mcp -> 204 + POST /hid/reset
    let del_req = Request::builder()
        .method("DELETE")
        .uri("/api/mcp")
        .header("Host", "192.168.8.105")
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Mcp-Session-Id", &sid)
        .header("MCP-Protocol-Version", "2025-03-26")
        .body(Body::empty())
        .unwrap();
    let del_resp = router.clone().oneshot(del_req).await.unwrap();
    assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);
    assert!(kvmd_state
        .lock()
        .unwrap()
        .calls
        .iter()
        .any(|(c, _, _)| c == "POST /hid/reset"));

    // 10. Phase 3 kvm_memory visibility, schema/search, and MSD interlock ordering
    cfg.memfab_enabled = true;
    cfg.destructive_ops_enabled = true;
    std::thread::sleep(Duration::from_millis(20));
    glkvm_core::config::save_config_atomic(&cfg_path, &cfg).unwrap();

    let (_, sid2_opt, _) = mcp_post(
        &router,
        Some(&api_key),
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 90,
            "method": "initialize",
            "params": {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "p3", "version": "0.1"}}
        }),
    )
    .await;
    let sid2 = sid2_opt.unwrap();
    let (_, _, tools_p3) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid2),
        json!({"jsonrpc": "2.0", "id": 91, "method": "tools/list", "params": {}}),
    )
    .await;
    let tools_p3_str = tools_p3.to_string();
    assert!(tools_p3_str.contains("kvm_memory"));

    // Verify default 3-tool schema payload size (< 4500 bytes even with destructive tools off; measure kvm_memory tool individually too)
    cfg.destructive_ops_enabled = false;
    std::thread::sleep(Duration::from_millis(20));
    glkvm_core::config::save_config_atomic(&cfg_path, &cfg).unwrap();
    let (_, _, tools_3_resp) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid2),
        json!({"jsonrpc": "2.0", "id": 92, "method": "tools/list", "params": {}}),
    )
    .await;
    assert!(tools_3_resp.to_string().len() < 4500);

    cfg.destructive_ops_enabled = true;
    std::thread::sleep(Duration::from_millis(20));
    glkvm_core::config::save_config_atomic(&cfg_path, &cfg).unwrap();

    let (_, _, mem_search) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid2),
        json!({
            "jsonrpc": "2.0",
            "id": 93,
            "method": "tools/call",
            "params": {"name": "kvm_memory", "arguments": {"op": "search", "query": "proxmox"}}
        }),
    )
    .await;
    assert!(mem_search.to_string().contains("proxmox"));

    let (_, _, msd_conn) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid2),
        json!({
            "jsonrpc": "2.0",
            "id": 94,
            "method": "tools/call",
            "params": {"name": "kvm_msd", "arguments": {"op": "connect", "confirm": true, "reason": "phase3 test"}}
        }),
    )
    .await;
    assert_eq!(
        msd_conn.pointer("/result/isError").and_then(Value::as_bool),
        Some(false)
    );
    let interlock_ts = memfab_interlocks
        .lock()
        .unwrap()
        .iter()
        .find(|(paused, _)| *paused)
        .map(|(_, ts)| *ts)
        .expect("interlock=true must be sent before MSD connect");
    let kvmd_msd_ts = kvmd_state
        .lock()
        .unwrap()
        .calls
        .iter()
        .find(|(c, _, _)| c.contains("/msd/set_connected?connected=true"))
        .map(|(_, _, ts)| *ts)
        .expect("kvmd msd_set_connected should be called");
    assert!(interlock_ts <= kvmd_msd_ts);

    // 11. Phase 4 kvm_media + /api/mcp/media/ws scoped token check
    assert!(!tools_p3_str.contains("kvm_media"));
    let bad_ws_req = Request::builder()
        .method("GET")
        .uri("/api/mcp/media/ws?token=glk_media_invalid")
        .header("Host", "192.168.8.105")
        .body(Body::empty())
        .unwrap();
    let bad_ws_resp = router.clone().oneshot(bad_ws_req).await.unwrap();
    assert_eq!(bad_ws_resp.status(), StatusCode::FORBIDDEN);

    cfg.media_sessions_enabled = true;
    std::thread::sleep(Duration::from_millis(20));
    glkvm_core::config::save_config_atomic(&cfg_path, &cfg).unwrap();

    let (_, _, tools_p4) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid2),
        json!({"jsonrpc": "2.0", "id": 95, "method": "tools/list", "params": {}}),
    )
    .await;
    assert!(tools_p4.to_string().contains("kvm_media"));

    let bad_tok_req = Request::builder()
        .method("GET")
        .uri("/api/mcp/media/ws?token=glk_media_invalid")
        .header("Host", "192.168.8.105")
        .body(Body::empty())
        .unwrap();
    let bad_tok_resp = router.clone().oneshot(bad_tok_req).await.unwrap();
    assert_eq!(bad_tok_resp.status(), StatusCode::UNAUTHORIZED);

    let (_, _, media_created) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid2),
        json!({
            "jsonrpc": "2.0",
            "id": 96,
            "method": "tools/call",
            "params": {"name": "kvm_media", "arguments": {"op": "create", "ttlSec": 120}}
        }),
    )
    .await;
    let media_text = media_created
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .unwrap();
    let media_json: Value = serde_json::from_str(media_text).unwrap();
    let m_sid = media_json["sessionId"].as_str().unwrap();

    let (_, _, media_closed) = mcp_post(
        &router,
        Some(&api_key),
        Some(&sid2),
        json!({
            "jsonrpc": "2.0",
            "id": 97,
            "method": "tools/call",
            "params": {"name": "kvm_media", "arguments": {"op": "close", "sessionId": m_sid}}
        }),
    )
    .await;
    assert!(media_closed
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .unwrap()
        .contains("\"closed\":1"));

    // 12. v0.2.0 Integrated WebUI, fail-safe dock.js injection, CSRF/lock, and masked AI audit
    let root_resp = router
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(root_resp.status(), StatusCode::OK);
    let root_body = axum::body::to_bytes(root_resp.into_body(), 65536)
        .await
        .unwrap();
    let root_html = String::from_utf8_lossy(&root_body);
    assert!(root_html.contains("/extras/mcp/dock.js"));

    for static_path in [
        "/extras/mcp/",
        "/extras/mcp/app.css",
        "/extras/mcp/app.js",
        "/extras/mcp/dock.js",
    ] {
        let st_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(static_path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            st_resp.status(),
            StatusCode::OK,
            "expected 200 for {static_path}"
        );
    }

    // Missing CSRF header -> 403
    let no_csrf = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/extras/mcp/api/config")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"webUiDockEnabled":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_csrf.status(), StatusCode::FORBIDDEN);

    // Attempt to mutate destructiveOpsEnabled from WebUI -> 400
    let lock_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/extras/mcp/api/config")
                .header("Content-Type", "application/json")
                .header("X-GLKVM-MCP-UI", "1")
                .body(Body::from(r#"{"destructiveOpsEnabled":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(lock_resp.status(), StatusCode::BAD_REQUEST);

    // Safe toggle webUiDockEnabled=false disables dock injection in /
    let dock_off = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/extras/mcp/api/config")
                .header("Content-Type", "application/json")
                .header("X-GLKVM-MCP-UI", "1")
                .body(Body::from(r#"{"webUiDockEnabled":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dock_off.status(), StatusCode::OK);

    let root_no_dock = router
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let root_no_dock_body = axum::body::to_bytes(root_no_dock.into_body(), 65536)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&root_no_dock_body).contains("/extras/mcp/dock.js"));

    // Activity audit endpoint returns recorded MCP calls with typed text masked and grouped by session
    let audit_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/extras/mcp/api/audit?limit=50")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(audit_resp.status(), StatusCode::OK);
    let audit_bytes = axum::body::to_bytes(audit_resp.into_body(), 131072)
        .await
        .unwrap();
    let audit_json: Value = serde_json::from_slice(&audit_bytes).unwrap();
    let audit_str = audit_json.to_string();
    assert!(audit_str.contains("kvm_input"));
    assert!(audit_str.contains("chars masked"));
    assert!(!audit_str.contains("hello"));
    let sessions = audit_json["sessions"]
        .as_array()
        .expect("audit response should include sessions array");
    assert!(
        sessions.len() >= 2,
        "expected >= 2 grouped MCP sessions (sid and sid2), got {}",
        sessions.len()
    );
    assert_eq!(
        audit_json["sessionCount"].as_u64(),
        Some(sessions.len() as u64)
    );

    let today_utc = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let audit_date_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/extras/mcp/api/audit?date={today_utc}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(audit_date_resp.status(), StatusCode::OK);
    let audit_date_bytes = axum::body::to_bytes(audit_date_resp.into_body(), 131072)
        .await
        .unwrap();
    let audit_date_json: Value = serde_json::from_slice(&audit_date_bytes).unwrap();
    assert!(
        !audit_date_json["sessions"].as_array().unwrap().is_empty(),
        "expected sessions for today UTC {today_utc}"
    );

    let recent_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/extras/mcp/api/memory/recent?limit=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(recent_resp.status(), StatusCode::OK);
    let recent_bytes = axum::body::to_bytes(recent_resp.into_body(), 131072)
        .await
        .unwrap();
    let recent_json: Value = serde_json::from_slice(&recent_bytes).unwrap();
    assert!(
        recent_json["captures"][0]["mcpSession"]["clientName"]
            .as_str()
            .is_some(),
        "expected mcpSession annotation on recent capture: {recent_json}"
    );

    // Timelapse days & raw JPEG endpoint
    let days_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/extras/mcp/api/timelapse/days")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(days_resp.status(), StatusCode::OK);

    let jpg_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/extras/mcp/api/timelapse/frame?frameId=2026-11-25/1700000000_abcd.jpg")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(jpg_resp.status(), StatusCode::OK);

    // WebUI key-rotate requires CSRF + confirm=true and hot-reloads Bearer auth immediately
    let no_csrf_rot = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/extras/mcp/api/key-rotate")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"confirm":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_csrf_rot.status(), StatusCode::FORBIDDEN);

    let no_confirm_rot = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/extras/mcp/api/key-rotate")
                .header("Content-Type", "application/json")
                .header("X-GLKVM-MCP-UI", "1")
                .body(Body::from(r#"{}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_confirm_rot.status(), StatusCode::BAD_REQUEST);

    let ok_rot = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/extras/mcp/api/key-rotate")
                .header("Content-Type", "application/json")
                .header("X-GLKVM-MCP-UI", "1")
                .body(Body::from(r#"{"confirm":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_rot.status(), StatusCode::OK);
    let rot_bytes = axum::body::to_bytes(ok_rot.into_body(), 4096)
        .await
        .unwrap();
    let rot_json: Value = serde_json::from_slice(&rot_bytes).unwrap();
    let new_key = rot_json["apiKey"].as_str().unwrap().to_string();
    assert!(new_key.starts_with("glk_mcp_"));
    assert_ne!(new_key, api_key);

    // Old key must now fail 401; new key succeeds
    let (old_st, _, _) = mcp_post(
        &router,
        Some(&api_key),
        None,
        json!({"jsonrpc": "2.0", "id": 98, "method": "initialize"}),
    )
    .await;
    assert_eq!(old_st, StatusCode::UNAUTHORIZED);

    let (new_st, _, _) = mcp_post(
        &router,
        Some(&new_key),
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "initialize",
            "params": {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "rot-test", "version": "0.2"}}
        }),
    )
    .await;
    assert_eq!(new_st, StatusCode::OK);

    // Webhooks WebUI API: defaults, CSRF, SSRF rejection, secret masking & preservation, delete
    let wh_get = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/extras/mcp/api/webhooks")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wh_get.status(), StatusCode::OK);
    let wh_get_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(wh_get.into_body(), 8192)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(wh_get_json["ok"], true);
    assert_eq!(wh_get_json["webhooksEnabled"], false);
    assert_eq!(wh_get_json["rules"].as_array().unwrap().len(), 0);

    let wh_nocsrf = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/extras/mcp/api/webhooks/config")
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"webhooksEnabled":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wh_nocsrf.status(), StatusCode::FORBIDDEN);

    let wh_cfg_ok = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/extras/mcp/api/webhooks/config")
                .header("Content-Type", "application/json")
                .header("X-GLKVM-MCP-UI", "1")
                .body(Body::from(r#"{"webhooksEnabled":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wh_cfg_ok.status(), StatusCode::OK);

    for ssrf_url in [
        "http://127.0.0.1:9999/hook",
        "http://169.254.169.254/latest/meta-data",
    ] {
        let bad_rule = json!({
            "name": "Bad SSRF",
            "keywords": ["panic"],
            "url": ssrf_url
        });
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/extras/mcp/api/webhooks/rules")
                    .header("Content-Type", "application/json")
                    .header("X-GLKVM-MCP-UI", "1")
                    .body(Body::from(bad_rule.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    let create_rule = json!({
        "name": "Kernel Panic",
        "enabled": true,
        "keywords": ["Kernel panic", "not syncing"],
        "matchMode": "fuzzy",
        "cooldownSec": 120,
        "minConsecutive": 2,
        "notifyResolved": true,
        "ignoreDuringMcp": true,
        "url": "http://192.168.8.250:5678/webhook/ocr",
        "authHeader": "Bearer top-secret-auth",
        "hmacSecret": "top-secret-hmac",
        "includeThumbnail": true,
        "bodyTemplate": "{\"text\":\"[{{state}}] {{rule}}: {{excerpt}}\"}"
    });
    let created_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/extras/mcp/api/webhooks/rules")
                .header("Content-Type", "application/json")
                .header("X-GLKVM-MCP-UI", "1")
                .body(Body::from(create_rule.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(created_resp.status(), StatusCode::OK);
    let created_bytes = axum::body::to_bytes(created_resp.into_body(), 16384)
        .await
        .unwrap();
    let created_raw = String::from_utf8_lossy(&created_bytes);
    assert!(!created_raw.contains("top-secret-auth"));
    assert!(!created_raw.contains("top-secret-hmac"));
    let created_json: Value = serde_json::from_slice(&created_bytes).unwrap();
    assert_eq!(created_json["rule"]["id"], "kernel-panic");
    assert_eq!(created_json["rule"]["hasAuthHeader"], true);
    assert_eq!(
        created_json["rule"]["authHeaderPreview"],
        "Authorization: Bearer ••••auth"
    );
    assert_eq!(created_json["rule"]["hasHmacSecret"], true);
    assert_eq!(created_json["rule"]["includeThumbnail"], true);

    // Edit preserving HMAC secret while clearing authHeader
    let edit_rule = json!({
        "id": "kernel-panic",
        "name": "Kernel Panic Updated",
        "keywords": ["Kernel panic"],
        "url": "http://192.168.8.250:5678/webhook/ocr",
        "clearAuthHeader": true
    });
    let edit_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/extras/mcp/api/webhooks/rules")
                .header("Content-Type", "application/json")
                .header("X-GLKVM-MCP-UI", "1")
                .body(Body::from(edit_rule.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(edit_resp.status(), StatusCode::OK);
    let edit_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(edit_resp.into_body(), 16384)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(edit_json["rule"]["hasAuthHeader"], false);
    assert_eq!(edit_json["rule"]["hasHmacSecret"], true);

    let del_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/extras/mcp/api/webhooks/rules/delete")
                .header("Content-Type", "application/json")
                .header("X-GLKVM-MCP-UI", "1")
                .body(Body::from(r#"{"id":"kernel-panic"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    // Preset integration (Telegram) + ReDoS-safe Regex mode validation
    let bad_regex_rule = json!({
        "name": "Bad Regex",
        "integration": "discord",
        "keywords": ["[unclosed"],
        "matchMode": "regex",
        "url": "https://discord.com/api/webhooks/1/abc"
    });
    let bad_regex_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/extras/mcp/api/webhooks/rules")
                .header("Content-Type", "application/json")
                .header("X-GLKVM-MCP-UI", "1")
                .body(Body::from(bad_regex_rule.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_regex_resp.status(), StatusCode::BAD_REQUEST);

    let tg_rule = json!({
        "name": "Disk Usage Telegram",
        "integration": "telegram",
        "keywords": ["disk\\s+(9\\d|100)%"],
        "matchMode": "regex",
        "target": "-1001234567",
        "authHeader": "123456:TG_SECRET_TOKEN",
        "includeThumbnail": true
    });
    let tg_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/extras/mcp/api/webhooks/rules")
                .header("Content-Type", "application/json")
                .header("X-GLKVM-MCP-UI", "1")
                .body(Body::from(tg_rule.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tg_resp.status(), StatusCode::OK);
    let tg_bytes = axum::body::to_bytes(tg_resp.into_body(), 16384)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&tg_bytes).contains("TG_SECRET_TOKEN"));
    let tg_json: Value = serde_json::from_slice(&tg_bytes).unwrap();
    assert_eq!(tg_json["rule"]["integration"], "telegram");
    assert_eq!(tg_json["rule"]["matchMode"], "regex");
    assert_eq!(tg_json["rule"]["target"], "-1001234567");
    assert_eq!(tg_json["rule"]["hasAuthHeader"], true);

    let _ = std::fs::remove_dir_all(&tmp);
}

async fn spawn_mock_memfab(sock: PathBuf, interlocks: Arc<Mutex<Vec<(bool, Instant)>>>) {
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let interlocks = interlocks.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = raw.lines().next().unwrap_or("");
                let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                let body = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");

                let resp_json = if target == "/health" {
                    json!({
                        "ok": true,
                        "version": 1,
                        "memfabEnabled": true,
                        "timelapseEnabled": true,
                        "msdPaused": false,
                        "dbBytes": 4096,
                        "episodes": 1,
                        "captures": 2,
                        "timelapseFrames": 1,
                        "timelapseBytes": 128
                    })
                } else if target == "/v1/timelapse/days" {
                    json!({
                        "msdPaused": false,
                        "days": [{ "date": "2026-11-25", "count": 1, "bytes": 128 }]
                    })
                } else if target.starts_with("/v1/timelapse/jpeg") {
                    let jpg = b"\xff\xd8\xff\xd9";
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        jpg.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(jpg).await;
                    return;
                } else if target == "/v1/interlock" {
                    let parsed: Value = serde_json::from_str(body).unwrap_or_default();
                    let paused = parsed
                        .get("msdConnected")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    interlocks.lock().unwrap().push((paused, Instant::now()));
                    json!({"ok": true, "msdPaused": paused})
                } else if target == "/v1/tools/call" {
                    let parsed: Value = serde_json::from_str(body).unwrap_or_default();
                    let op = parsed.get("name").and_then(Value::as_str).unwrap_or("");
                    let now_ts = chrono::Utc::now().timestamp();
                    let res = if op == "recent" {
                        json!({
                            "captures": [{
                                "id": 1,
                                "episodeId": 1,
                                "ts": now_ts,
                                "titleHint": "proxmox",
                                "text": "proxmox login",
                                "framePath": "2026-11-27/1_ab.jpg"
                            }],
                            "truncated": false
                        })
                    } else {
                        json!({
                            "op": op,
                            "query": "proxmox",
                            "matches": [{"captureId": 1, "ts": now_ts, "snippet": "[proxmox] login"}]
                        })
                    };
                    json!({
                        "version": 1,
                        "ok": true,
                        "result": res
                    })
                } else {
                    json!({"version": 1, "tools": []})
                };

                let body_str = resp_json.to_string();
                let http_resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body_str.len(),
                    body_str
                );
                let _ = stream.write_all(http_resp.as_bytes()).await;
            });
        }
    });
}
