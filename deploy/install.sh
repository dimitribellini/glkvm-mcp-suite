#!/bin/sh
set -eu

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
SRC_ROOT=$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)
DEST_BASE="/userdata/glkvm-mcp"
NGINX_EXTRAS="/usr/share/kvmd/extras/mcp"
USER_SCRIPTS="/etc/kvmd/user/scripts"

echo "Installing glkvm-mcp-suite into $DEST_BASE..."
mkdir -p "$DEST_BASE/bin" "$DEST_BASE/deploy" "$DEST_BASE/memfab" "$DEST_BASE/models"
mkdir -p /etc/kvmd/user/mcp "$USER_SCRIPTS"
chmod 0755 "$USER_SCRIPTS"

cp -f "$SRC_ROOT/bin/"* "$DEST_BASE/bin/"
chmod 0755 "$DEST_BASE/bin/"*

cp -f "$SRC_ROOT/deploy/"* "$DEST_BASE/deploy/"
chmod 0755 "$DEST_BASE/deploy/S99glkvm-mcp" "$DEST_BASE/deploy/install.sh" "$DEST_BASE/deploy/uninstall.sh"

if [ -d "$SRC_ROOT/models" ]; then
    cp -rf "$SRC_ROOT/models/." "$DEST_BASE/models/"
fi

# Overlay symlinks (re-applied idempotently post-OTA via `glkvm-mcpctl restore-links`)
ln -sf "$DEST_BASE/bin/glkvm-mcpctl" /usr/bin/glkvm-mcpctl
mkdir -p "$NGINX_EXTRAS"
chmod 0755 "$NGINX_EXTRAS"
ln -sf "$DEST_BASE/deploy/manifest.yaml" "$NGINX_EXTRAS/manifest.yaml"
ln -sf "$DEST_BASE/deploy/nginx.ctx-http.conf" "$NGINX_EXTRAS/nginx.ctx-http.conf"
ln -sf "$DEST_BASE/deploy/nginx.ctx-server.conf" "$NGINX_EXTRAS/nginx.ctx-server.conf"
# S99custom executes /etc/kvmd/user/scripts/S??* after S08overlayfs + S98kvmd; S23config preserves it across OTA
ln -sf "$DEST_BASE/deploy/S99glkvm-mcp" "$USER_SCRIPTS/S99glkvm-mcp"
ln -sf "$DEST_BASE/deploy/S99glkvm-mcp" /etc/init.d/S99glkvm-mcp

KVMD_RESTART=0
if [ -f /etc/kvmd/override.yaml ] && ! grep -q "usc:" /etc/kvmd/override.yaml; then
    if [ ! -f /etc/kvmd/override.yaml.bak.glkvm-mcp ]; then
        cp /etc/kvmd/override.yaml /etc/kvmd/override.yaml.bak.glkvm-mcp
    fi
    printf "\n" >> /etc/kvmd/override.yaml
    cat "$DEST_BASE/deploy/override.yaml.snippet" >> /etc/kvmd/override.yaml
    KVMD_RESTART=1
fi

nginx -t -p /etc/kvmd/nginx -c /etc/kvmd/nginx-kvmd.conf

if [ "$KVMD_RESTART" -eq 1 ] && [ -x /etc/init.d/S98kvmd ]; then
    /etc/init.d/S98kvmd restart || true
fi

if [ -x /etc/init.d/S99kvmd-nginx ]; then
    /etc/init.d/S99kvmd-nginx restart || /etc/init.d/S99kvmd-nginx reload
fi

/etc/init.d/S99glkvm-mcp restart
echo "Install complete. Run 'glkvm-mcpctl init && glkvm-mcpctl key-rotate && glkvm-mcpctl enable' if first install."
