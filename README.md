# GLKVM MCP Suite

<div align="center">

[![GitHub](https://img.shields.io/badge/GITHUB-DIMITRIBELLINI%2FGLKVM--MCP--SUITE-24292F?style=for-the-badge&logo=github&logoColor=white)](https://github.com/dimitribellini/glkvm-mcp-suite)
[![Release](https://img.shields.io/github/v/release/dimitribellini/glkvm-mcp-suite?style=for-the-badge&label=RELEASE&color=0A84FF&logo=github&logoColor=white)](https://github.com/dimitribellini/glkvm-mcp-suite/releases)
<br />
[![Hardware](https://img.shields.io/badge/HARDWARE-GL--RM10%20%7C%20GL--RM1PE%20(ARM64)-EE7F2D?style=for-the-badge&logo=arm&logoColor=white)](#supported-hardware)
[![Engine](https://img.shields.io/badge/ENGINE-RUST%20%2B%20RKNN%20NPU%20%2B%20FTS5-8A2BE2?style=for-the-badge&logo=rust&logoColor=white)](#what-it-does)
[![License](https://img.shields.io/badge/LICENSE-MIT-4CC61E?style=for-the-badge)](#license)

On-device MCP server, NPU screen OCR, AI out-of-band screen alerts & webhooks, searchable Timelapse history, and AI audit log for GL.iNet Comet IP-KVMs — 100% local, zero cloud calls, ~30 MB RAM.

[**Quick Start**](#quick-start) · [**What It Does**](#what-it-does) · [**AI Screen Alerts**](#ai-out-of-band-screen-alerts--webhooks) · [**Web Dashboard**](#web-dashboard-extrasmcp) · [**MCP Tools & Safety**](#mcp-tools--safety-guardrails) · [**CLI Reference**](#cli--service-reference) · [**Hardware**](#supported-hardware) · [**License**](#license)

</div>

---

<div align="center">
  <img src="screenshots/timelapse.jpg" alt="GLKVM MCP Suite Timelapse and Screen History dashboard" width="100%" />
  <p><em>Built-in Timelapse &amp; MCP dashboard on GL-RM10: change-only screen history, local full-text search, and MCP session playback.</em></p>
</div>

---

## What It Does

- **On-Device NPU OCR:** Reads screen text locally on the RV1126B NPU (`~250–500 ms`) so AI agents inspect text/diffs instead of streaming screenshots on every step.
- **Token-Lean MCP Server:** Exposes safe keyboard/mouse input, click-by-text, screen inspection, and opt-in history/power/virtual-media tools over Streamable HTTP (`/api/mcp`).
- **AI Out-of-Band Screen Alerts & Webhooks:** Monitors HDMI text locally via NPU OCR (including BIOS/boot failures, kernel panics, and offline hosts) and dispatches Discord, Telegram, Slack, ntfy, Gotify, or custom webhooks with optional JPEG screenshots and HMAC-SHA256 signing — for operator notifications or triggering automated MCP agents.
- **Searchable History & Timelapse:** Captures screen changes every `10s`, indexes text in local SQLite FTS5, and records Timelapse frames (auto-paused whenever USB Virtual Media is active).
- **AI Activity Audit:** Records every MCP tool call locally with typed text masked by default and direct links to the matching Timelapse frame.

Everything runs strictly on-device (`~25–42 MB` RAM, `~18 MB` disk), leaves read-only `/rom` untouched, and makes zero outbound cloud calls.

---

## Quick Start

### 1. Download and Copy Release Archives

Download the latest release assets from [GitHub Releases](https://github.com/dimitribellini/glkvm-mcp-suite/releases/latest):
- `glkvm-mcp-suite-<version>-aarch64.tar.gz`
- `glkvm-ocr-models-rv1126b.tar.gz`
- `SHA256SUMS`

Verify checksums and copy both archives to your KVM:

```bash
sha256sum -c SHA256SUMS --ignore-missing
scp glkvm-mcp-suite-*-aarch64.tar.gz glkvm-ocr-models-rv1126b.tar.gz root@<kvm-ip>:/tmp/
```

### 2. Install on the KVM

SSH into the KVM (`ssh root@<kvm-ip>`) and run:

```sh
mkdir -p /tmp/glkvm-install /userdata/glkvm-mcp/models
tar -C /tmp/glkvm-install -xzf /tmp/glkvm-mcp-suite-*-aarch64.tar.gz
tar -C /userdata/glkvm-mcp/models -xzf /tmp/glkvm-ocr-models-rv1126b.tar.gz
/tmp/glkvm-install/deploy/install.sh
rm -rf /tmp/glkvm-install /tmp/glkvm-mcp-suite-*-aarch64.tar.gz /tmp/glkvm-ocr-models-rv1126b.tar.gz
```

`install.sh` installs binaries and assets under `/userdata/glkvm-mcp/`, registers cold-boot autostart at `/etc/kvmd/user/scripts/S99glkvm-mcp`, adds Nginx routes under `/usr/share/kvmd/extras/mcp/`, enables `kvmd.auth.usc.users: [root]` and `kvmd.streamer.forever: true` in `/etc/kvmd/override.yaml`, and starts all services.

### 3. Enable Features & Generate API Key in the WebUI

1. Open your GLKVM web interface (`https://<kvm-ip>`), click **Timelapse & MCP** in the top bar, and open **Settings**.
2. Click **Generate Token** to create your `glk_mcp_*` API key (displayed once and populated into the client config box).
3. Toggle on **MCP Server**, **Screen History**, and **Timelapse** as needed — settings automatically initialize `/etc/kvmd/user/mcp/config.json` (`0600`) and apply live with no restart required.
4. Click **Copy JSON** to copy your ready-to-paste MCP client configuration.

> **Headless / SSH alternative:** You can also run `glkvm-mcpctl init`, `key-rotate`, `enable --memfab --timelapse`, and `doctor` from SSH (see [CLI & Service Reference](#cli--service-reference)).

### 4. Connect Your MCP Client

Paste the copied JSON into any Streamable HTTP (`2025-03-26`) MCP client (`https://<kvm-ip>/api/mcp` with `Authorization: Bearer glk_mcp_<your-64-hex-key>`):

```json
{
  "mcpServers": {
    "gl-rm10": {
      "url": "https://<kvm-ip>/api/mcp",
      "headers": {
        "Authorization": "Bearer glk_mcp_<your-64-hex-key>"
      }
    }
  }
}
```

> **TLS Note:** Stock `GL-RM10` firmware uses a self-signed HTTPS certificate. MCP clients that enforce strict certificate verification require enabling **Tailscale HTTPS** or uploading a trusted certificate in GLKVM settings.

### 5. Run the Smoke Test (Optional)

```bash
./tests/device-smoke.sh https://<kvm-ip> "glk_mcp_<your-64-hex-key>" --require-ocr --require-memfab
```

---

## AI Out-of-Band Screen Alerts & Webhooks

`HDMI frame → local NPU OCR → keyword/fuzzy/regex rule → webhook (human notification or AI agent trigger) → optional MCP action`

- **Out-of-band HDMI monitoring:** Watches the physical video output directly via on-device NPU OCR, catching BIOS/UEFI errors, kernel panics, login prompts, or hung services even when the target host's OS, SSH, or network is down.
- **Noise control & loop prevention:** Supports cooldowns, consecutive-check confirmation, clear/recovery notifications, and automatic `30s` suppression during active MCP sessions so an agent fixing an issue does not re-trigger its own alert.
- **Visual context & audit trail:** Attaches an optional JPEG screenshot of the matched frame, signs custom payloads with HMAC-SHA256, and logs every delivery with a one-click **View Frame** jump to Timelapse.

![Screen Alerts](screenshots/alerts.jpg)

| Integration | Required Settings | Screenshot Support |
| --- | --- | --- |
| **Discord** | Webhook URL | Color embed + JPEG image (`multipart`) |
| **Telegram** | Bot Token (`@BotFather`), Chat ID | JPEG photo (`sendPhoto`) or text (`sendMessage`) |
| **Slack** | Incoming Webhook URL | Text attachment only |
| **ntfy** | Topic URL (+ optional Access Token) | Notification + JPEG image attachment |
| **Gotify** | Server URL, App Token | Text notification (`X-Gotify-Key`) |
| **Custom** | URL (+ optional Auth Header, HMAC-SHA256, JSON/text template) | Optional base64 JPEG (`thumbnailBase64`) in JSON |

Inside **More Options**, choose **Match any keyword**, **Match all keywords**, **Match any keyword (allow 1-letter typos)**, or **Regular expression (Regex)** (linear-time pattern matching, one pattern per line).

> Requires **Screen History** enabled in **Settings** and starts turned off. Saved tokens, auth headers, and HMAC secrets stay masked and are never exposed on process command lines.

---

## Web Dashboard (`/extras/mcp/`)

Click **Timelapse & MCP** in the GLKVM top bar to open the dashboard (protected by GLKVM's existing login cookie). **Timelapse** is shown at the top and **Alerts** is covered above; the remaining tabs cover live OCR, AI audit logs, and device settings.

### Live On-Device NPU OCR

![Live NPU OCR Overlay](screenshots/ocr.png)

- **Hardware-accelerated text reading:** Runs `PP-OCRv4` on the RV1126B NPU (`~250–500 ms` on `1080p`/console screens) and enables GLKVM's native `/api/streamer/ocr` endpoint.
- **Interactive inspection:** View detected bounding boxes, normalized coordinates, and confidence scores, filter by confidence threshold, or copy recognized text with one click.

### AI Activity Audit Log

![AI Activity Audit Log](screenshots/audit.jpg)

- **Full session traceability:** Records every MCP tool call locally (`/userdata/glkvm-mcp/activity.jsonl`), grouped **By Session** or shown as a **Flat Log** with JSONL export.
- **Password & secret protection:** Typed strings (`kvm_input` `type`) are masked by default (`type=<N chars masked>`) unless **Log Typed Text** is explicitly enabled.
- **Jump straight to context:** Click **View** on any entry (or **Timelapse** on a session) to inspect the matching screen frame.

### Settings, Health & Client Setup

![Settings and MCP Client Setup](screenshots/settings.png)

- **Live health overview:** Monitor combined daemon RAM, `/userdata/glkvm-mcp` storage, USB HID keyboard/mouse online status, and capture/session counts.
- **Safe toggles & controls:** Toggle **MCP Server**, **Screen History**, **Timelapse**, **Top Bar Button**, or **Log Typed Text**, run **Reset HID**, or **Purge History**.
- **CLI-only guardrails:** Power and Virtual Media controls remain locked to SSH/CLI configuration and cannot be enabled from the browser UI.

---

## Supported Hardware

| Model | Platform | Status | Notes |
| --- | --- | --- | --- |
| **GL.iNet Comet Pro (`GL-RM10`)** | `RV1126B-P`, `aarch64`, 1 GB RAM | **Tested** | Verified on `GLKVM V1.10.3 release1` (`~25–42 MB` RAM, `~18 MB` disk). |
| **GL.iNet Comet PoE (`GL-RM1PE`)** | `RV1126B-P`, `aarch64`, 1 GB RAM | **Expected compatible** | Same SoC and firmware stack; run `glkvm-mcpctl preflight` and `doctor` after install. |
| **GL.iNet Comet V1 (`GL-RM1`)** | `RV1126`, 32-bit `Cortex-A7` | **Not supported** | Incompatible CPU architecture, kernel, and NPU runtime. |

---

## MCP Tools & Safety Guardrails

| Tool | Availability | Purpose |
| --- | --- | --- |
| `kvm_inspect` | Always (when MCP on) | Read screen via NPU OCR (`text`), session OCR `diff`, `status`, on-device `wait`, or opt-in `screenshot` |
| `kvm_input` | Always (when MCP on) | Click coordinates or OCR text (`click_text`), move/scroll, type text, press key chords, or batch `steps[]` |
| `kvm_memory` | Opt-in (`--memfab`) | Query local FTS5 screen history (`current`, `recent`, `search`, `read`, `list`) and Timelapse frames |
| `kvm_power` | CLI opt-in (`--destructive`) | ATX / Fingerbot / Wake-on-LAN power actions; requires `confirm: true` and `reason` |
| `kvm_msd` | CLI opt-in (`--destructive`) | Manage USB Virtual Media (`status`, `connect`, `disconnect`, `write_remote`) with Timelapse interlock |
| `kvm_media` | CLI opt-in (`--media`) | Issue short-lived (`60–600s`) scoped WebRTC signaling tokens for `/api/mcp/media/ws` |

Key built-in safeguards:
- **Off by default:** Fresh installs keep MCP, History, Timelapse, Alerts, and destructive tools disabled until you turn them on.
- **Hashed API credentials:** API keys are stored only as SHA-256 digests in `/etc/kvmd/user/mcp/config.json` (`0600`) and verified in constant time.
- **Destructive-action gating:** `kvm_power` and `kvm_msd` stay hidden unless `--destructive` is enabled via SSH, require `confirm: true` + `reason`, and write to `/userdata/glkvm-mcp/audit.log`.
- **Automatic HID recovery:** Key chords enforce strict Web `KeyboardEvent.code` names, verify USB HID online state, and automatically reset held keys on timeout or request cancellation.
- **100% local processing:** Screen OCR, perceptual deduplication, episode segmentation, and FTS5 indexing run strictly on-device with zero outbound cloud calls.

---

## CLI & Service Reference

### `glkvm-mcpctl`

| Command | Purpose |
| --- | --- |
| `init [--force]` | Create `/etc/kvmd/user/mcp/config.json` (`0600`) with all features disabled. |
| `key-rotate` | Generate a new `glk_mcp_*` Bearer token and store its SHA-256 hash. |
| `enable [--memfab] [--timelapse] [--media] [--destructive]` | Turn on `mcp_enabled` (`kvm_inspect` + `kvm_input`) and additively enable optional features. |
| `disable [--all]` | Turn off `/api/mcp` immediately (`403`); `--all` also disables optional features. |
| `status` | Print JSON summary of flags, sockets, and combined daemon RAM. |
| `doctor` | Verify permissions, sockets, NPU OCR, Memory Fabric, Nginx integration, RAM (`<= 200 MiB`), and disk (`<= 350 MiB`). |
| `restore-links [--restart]` | Restore overlay symlinks and permissions after a GL-RM10 firmware update. |
| `preflight` / `version` | Check runtime library compatibility or print suite version. |

`enable` is additive: to turn off a single optional flag (such as `--media`), run `glkvm-mcpctl disable --all` followed by `glkvm-mcpctl enable --memfab --timelapse`.

### Background Services

On the device, `/etc/init.d/S99glkvm-mcp {start|stop|restart|status|check-rss}` manages all three background services (`glkvm-ocr-rknnd`, `glkvm-memfabd`, `glkvm-mcpd`) with automatic crash restart and `2 MiB` log rotation.

---

## Display Resolution Tips & Known Limitations

- **Recommended resolution:** Best text accuracy at **`1280×720` – `1366×768`** (`~180–300 ms`) or **`1920×1080`** (`~250–450 ms`; use `125%` scaling on Windows if small menus blur). **`3840×2160` (`4K`)** is not recommended because full-frame JPEG decoding spikes RAM; cap EDID to `1080p` in GLKVM `Session Settings → EDID`.
- **Unlabeled icons:** Controls with no text label are not visible to OCR; agents can pass `mode="screenshot"` to `kvm_inspect`.
- **Keyboard layout:** `kvm_input(action="type")` uses the `en-us` layout; other OS keymaps require explicit `keys[]` scancodes.
- **OCR models:** Use the `960×640` `ppocrv4_det.rknn` and `en_PP-OCRv4_rec` models built with [`models/convert_ppocr.py`](models/convert_ppocr.py) (`models/en_dict.txt`) for clean terminal and desktop recognition across Windows, macOS, and Linux.

---

## Firmware Updates (OTA) & Uninstall

GL-RM10 firmware updates keep `/etc/kvmd/user/mcp/config.json`, `/etc/kvmd/user/scripts/S99glkvm-mcp`, `/etc/kvmd/override.yaml`, and `/userdata/glkvm-mcp/` intact, while clearing overlay symlinks. After updating firmware, run:

```sh
/userdata/glkvm-mcp/bin/glkvm-mcpctl restore-links --restart
```

To uninstall:

```sh
/userdata/glkvm-mcp/deploy/uninstall.sh          # Remove hooks and symlinks; keep data/config
/userdata/glkvm-mcp/deploy/uninstall.sh --purge  # Remove everything
```

---

## Building from Source

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

For `aarch64` (`glibc 2.31`) cross-compilation and `.rknn` model conversion, see [`Dockerfile.build`](Dockerfile.build) and [`models/README.md`](models/README.md).

---

## License

Released under the [MIT License](Cargo.toml).
