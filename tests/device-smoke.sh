#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -lt 2 ]; then
    echo "Usage: $0 <base-url e.g. https://192.168.8.105> <bearer-key> [--require-ocr] [--require-memfab] [--require-media]"
    exit 1
fi

BASE_URL="${1%/}"
API_KEY="$2"
shift 2

REQUIRE_OCR=0
REQUIRE_MEMFAB=0
REQUIRE_MEDIA=0
for arg in "$@"; do
    case "$arg" in
        --require-ocr) REQUIRE_OCR=1 ;;
        --require-memfab) REQUIRE_MEMFAB=1 ;;
        --require-media) REQUIRE_MEDIA=1 ;;
        *)
            echo "Unknown option: $arg"
            exit 1
            ;;
    esac
done

MCP_URL="${BASE_URL}/api/mcp"
MEDIA_WS_URL="${BASE_URL}/api/mcp/media/ws"
PROTO="2025-03-26"

echo "=== 1. Missing/Invalid Bearer -> 401 ==="
CODE_UNAUTH=$(curl -ksS -o /dev/null -w "%{http_code}" -X POST "$MCP_URL" \
    -H "Content-Type: application/json" \
    -d '{"jsonrpc":"2.0","id":1,"method":"initialize"}')
echo "Missing Bearer HTTP: $CODE_UNAUTH"
test "$CODE_UNAUTH" = "401"

CODE_BAD=$(curl -ksS -o /dev/null -w "%{http_code}" -X POST "$MCP_URL" \
    -H "Authorization: Bearer glk_mcp_invalid" \
    -H "Content-Type: application/json" \
    -d '{"jsonrpc":"2.0","id":1,"method":"initialize"}')
echo "Bad Bearer HTTP: $CODE_BAD"
test "$CODE_BAD" = "401"

echo "=== 2. Initialize -> 200 + Mcp-Session-Id ==="
HDR_FILE=$(mktemp)
BODY_FILE=$(mktemp)
trap 'rm -f "$HDR_FILE" "$BODY_FILE"' EXIT

CODE_INIT=$(curl -ksS -D "$HDR_FILE" -o "$BODY_FILE" -w "%{http_code}" -X POST "$MCP_URL" \
    -H "Authorization: Bearer ${API_KEY}" \
    -H "Content-Type: application/json" \
    -H "Accept: application/json, text/event-stream" \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"${PROTO}\",\"capabilities\":{},\"clientInfo\":{\"name\":\"device-smoke\",\"version\":\"1.0\"}}}")
echo "Initialize HTTP: $CODE_INIT"
test "$CODE_INIT" = "200"
SESSION_ID=$(grep -i '^mcp-session-id:' "$HDR_FILE" | head -n1 | awk '{print $2}' | tr -d '\r\n')
echo "Session ID: $SESSION_ID"
test -n "$SESSION_ID"

curl -ksS -o /dev/null -X POST "$MCP_URL" \
    -H "Authorization: Bearer ${API_KEY}" \
    -H "Mcp-Session-Id: ${SESSION_ID}" \
    -H "MCP-Protocol-Version: ${PROTO}" \
    -H "Content-Type: application/json" \
    -H "Accept: application/json, text/event-stream" \
    -d '{"jsonrpc":"2.0","method":"notifications/initialized"}'

echo "=== 3. tools/list -> compact (< 4500 bytes when <=3 tools) & destructive tools hidden ==="
TOOLS_JSON=$(curl -ksS -X POST "$MCP_URL" \
    -H "Authorization: Bearer ${API_KEY}" \
    -H "Mcp-Session-Id: ${SESSION_ID}" \
    -H "MCP-Protocol-Version: ${PROTO}" \
    -H "Content-Type: application/json" \
    -H "Accept: application/json, text/event-stream" \
    -d '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}')
echo "tools/list bytes: ${#TOOLS_JSON}"
if ! echo "$TOOLS_JSON" | grep -q "kvm_media"; then
    test "${#TOOLS_JSON}" -lt 4500
fi
echo "$TOOLS_JSON" | grep -q "kvm_inspect"
echo "$TOOLS_JSON" | grep -q "kvm_input"
if echo "$TOOLS_JSON" | grep -q "kvm_power"; then
    echo "ERROR: kvm_power exposed when destructive_ops_enabled=false"
    exit 1
fi

echo "=== 4. Negative HID gates (KEY_A rejected, x=1.5 rejected) ==="
EVDEV_RES=$(curl -ksS -X POST "$MCP_URL" \
    -H "Authorization: Bearer ${API_KEY}" \
    -H "Mcp-Session-Id: ${SESSION_ID}" \
    -H "MCP-Protocol-Version: ${PROTO}" \
    -H "Content-Type: application/json" \
    -H "Accept: application/json, text/event-stream" \
    -d '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"kvm_input","arguments":{"steps":[{"action":"keys","keys":["KEY_A"]}]}}}')
echo "KEY_A response: $EVDEV_RES"
echo "$EVDEV_RES" | grep -qiE "error|invalid|unknown variant"

OOB_RES=$(curl -ksS -X POST "$MCP_URL" \
    -H "Authorization: Bearer ${API_KEY}" \
    -H "Mcp-Session-Id: ${SESSION_ID}" \
    -H "MCP-Protocol-Version: ${PROTO}" \
    -H "Content-Type: application/json" \
    -H "Accept: application/json, text/event-stream" \
    -d '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"kvm_input","arguments":{"steps":[{"action":"move","x":1.5,"y":0.5}]}}}')
echo "x=1.5 response: $OOB_RES"
echo "$OOB_RES" | grep -qiE "out of bounds|isError"

echo "=== 5. Screenshot + ifChangedSince hash short-circuit ==="
SHOT1=$(curl -ksS -X POST "$MCP_URL" \
    -H "Authorization: Bearer ${API_KEY}" \
    -H "Mcp-Session-Id: ${SESSION_ID}" \
    -H "MCP-Protocol-Version: ${PROTO}" \
    -H "Content-Type: application/json" \
    -H "Accept: application/json, text/event-stream" \
    -d '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"kvm_inspect","arguments":{"mode":"screenshot","maxWidth":640,"quality":60}}}')
echo "Screenshot 1 bytes: ${#SHOT1}"
FRAME_HASH=$(python3 -c '
import sys, re
raw = sys.stdin.read()
m = re.search(r"\"frameHash\"\s*:\s*\"([0-9a-f]{16})\"", raw.replace("\\\"", "\""))
print(m.group(1) if m else "")
' <<< "$SHOT1")
echo "Frame hash: $FRAME_HASH"
test -n "$FRAME_HASH"

SHOT2=$(curl -ksS -X POST "$MCP_URL" \
    -H "Authorization: Bearer ${API_KEY}" \
    -H "Mcp-Session-Id: ${SESSION_ID}" \
    -H "MCP-Protocol-Version: ${PROTO}" \
    -H "Content-Type: application/json" \
    -H "Accept: application/json, text/event-stream" \
    -d "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"tools/call\",\"params\":{\"name\":\"kvm_inspect\",\"arguments\":{\"mode\":\"screenshot\",\"ifChangedSince\":\"${FRAME_HASH}\"}}}")
echo "Screenshot 2 (short-circuit): $SHOT2"
echo "$SHOT2" | grep -q "unchanged"

echo "=== 6. Phase 2 NPU OCR Check (if active or --require-ocr) ==="
OCR_JSON=$(curl -ksS -X POST "$MCP_URL" \
    -H "Authorization: Bearer ${API_KEY}" \
    -H "Mcp-Session-Id: ${SESSION_ID}" \
    -H "MCP-Protocol-Version: ${PROTO}" \
    -H "Content-Type: application/json" \
    -H "Accept: application/json, text/event-stream" \
    -d '{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"kvm_inspect","arguments":{"mode":"text"}}}')
if echo "$OCR_JSON" | grep -q '"isError":false'; then
    echo "OCR text mode active: $OCR_JSON"
    echo "$OCR_JSON" | grep -q "elapsedMs"
elif [ "$REQUIRE_OCR" -eq 1 ]; then
    echo "ERROR: --require-ocr set but kvm_inspect(mode=text) failed: $OCR_JSON"
    exit 1
else
    echo "OCR models not yet active on device (skipping strict OCR gate): $OCR_JSON"
fi

echo "=== 7. Phase 3 Memory Fabric Check (if active or --require-memfab) ==="
if echo "$TOOLS_JSON" | grep -q "kvm_memory"; then
    MEM_SCHEMA=$(curl -ksS -X POST "$MCP_URL" \
        -H "Authorization: Bearer ${API_KEY}" \
        -H "Mcp-Session-Id: ${SESSION_ID}" \
        -H "MCP-Protocol-Version: ${PROTO}" \
        -H "Content-Type: application/json" \
        -H "Accept: application/json, text/event-stream" \
        -d '{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"kvm_memory","arguments":{"op":"schema"}}}')
    echo "kvm_memory(schema): $MEM_SCHEMA"
    echo "$MEM_SCHEMA" | grep -q "captures_fts"

    MEM_CUR=$(curl -ksS -X POST "$MCP_URL" \
        -H "Authorization: Bearer ${API_KEY}" \
        -H "Mcp-Session-Id: ${SESSION_ID}" \
        -H "MCP-Protocol-Version: ${PROTO}" \
        -H "Content-Type: application/json" \
        -H "Accept: application/json, text/event-stream" \
        -d '{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"kvm_memory","arguments":{"op":"current"}}}')
    echo "kvm_memory(current): $MEM_CUR"
    echo "$MEM_CUR" | grep -q '"isError":false'
elif [ "$REQUIRE_MEMFAB" -eq 1 ]; then
    echo "ERROR: --require-memfab set but kvm_memory missing from tools/list"
    exit 1
else
    echo "Memory Fabric disabled or not active (skipping strict memfab gate)"
fi

echo "=== 8. Phase 4 Media Session Check (if active or --require-media) ==="
if echo "$TOOLS_JSON" | grep -q "kvm_media"; then
    MEDIA_HELP=$(curl -ksS -X POST "$MCP_URL" \
        -H "Authorization: Bearer ${API_KEY}" \
        -H "Mcp-Session-Id: ${SESSION_ID}" \
        -H "MCP-Protocol-Version: ${PROTO}" \
        -H "Content-Type: application/json" \
        -H "Accept: application/json, text/event-stream" \
        -d '{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"kvm_media","arguments":{"op":"help"}}}')
    echo "$MEDIA_HELP" | grep -q "wsEndpoint"

    MEDIA_BAD_WS=$(curl -ksS -o /dev/null -w "%{http_code}" "${MEDIA_WS_URL}?token=glk_media_invalid")
    echo "Invalid media WS token HTTP: $MEDIA_BAD_WS"
    test "$MEDIA_BAD_WS" = "401"

    MEDIA_CREATE=$(curl -ksS -X POST "$MCP_URL" \
        -H "Authorization: Bearer ${API_KEY}" \
        -H "Mcp-Session-Id: ${SESSION_ID}" \
        -H "MCP-Protocol-Version: ${PROTO}" \
        -H "Content-Type: application/json" \
        -H "Accept: application/json, text/event-stream" \
        -d '{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"kvm_media","arguments":{"op":"create","ttlSec":120}}}')
    MEDIA_SID=$(python3 -c '
import sys, re
raw = sys.stdin.read()
m = re.search(r"\"sessionId\"\s*:\s*\"([^\"]+)\"", raw.replace("\\\"", "\""))
print(m.group(1) if m else "")
' <<< "$MEDIA_CREATE")
    test -n "$MEDIA_SID"
    echo "Created media session: $MEDIA_SID"

    MEDIA_STATUS=$(curl -ksS -X POST "$MCP_URL" \
        -H "Authorization: Bearer ${API_KEY}" \
        -H "Mcp-Session-Id: ${SESSION_ID}" \
        -H "MCP-Protocol-Version: ${PROTO}" \
        -H "Content-Type: application/json" \
        -H "Accept: application/json, text/event-stream" \
        -d '{"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"kvm_media","arguments":{"op":"status"}}}')
    echo "$MEDIA_STATUS" | grep -q "$MEDIA_SID"

    MEDIA_CLOSE=$(curl -ksS -X POST "$MCP_URL" \
        -H "Authorization: Bearer ${API_KEY}" \
        -H "Mcp-Session-Id: ${SESSION_ID}" \
        -H "MCP-Protocol-Version: ${PROTO}" \
        -H "Content-Type: application/json" \
        -H "Accept: application/json, text/event-stream" \
        -d "{\"jsonrpc\":\"2.0\",\"id\":13,\"method\":\"tools/call\",\"params\":{\"name\":\"kvm_media\",\"arguments\":{\"op\":\"close\",\"sessionId\":\"${MEDIA_SID}\"}}}")
    echo "$MEDIA_CLOSE" | grep -qE '"closed":1|\\"closed\\":1'
elif [ "$REQUIRE_MEDIA" -eq 1 ]; then
    echo "ERROR: --require-media set but kvm_media missing from tools/list"
    exit 1
else
    echo "Media sessions disabled (skipping strict media gate)"
fi

echo "=== 9. DELETE /api/mcp -> 204 ==="
CODE_DEL=$(curl -ksS -o /dev/null -w "%{http_code}" -X DELETE "$MCP_URL" \
    -H "Authorization: Bearer ${API_KEY}" \
    -H "Mcp-Session-Id: ${SESSION_ID}" \
    -H "MCP-Protocol-Version: ${PROTO}")
echo "DELETE HTTP: $CODE_DEL"
test "$CODE_DEL" = "204"

echo "ALL DEVICE SMOKE CHECKS PASSED"
