#!/bin/sh
set -eu

PURGE=0
if [ "${1:-}" = "--purge" ]; then
    PURGE=1
fi

if [ -x /etc/kvmd/user/scripts/S99glkvm-mcp ]; then
    /etc/kvmd/user/scripts/S99glkvm-mcp stop || true
elif [ -x /etc/init.d/S99glkvm-mcp ]; then
    /etc/init.d/S99glkvm-mcp stop || true
fi

rm -f /etc/kvmd/user/scripts/S99glkvm-mcp
rm -f /etc/init.d/S99glkvm-mcp
rm -f /usr/bin/glkvm-mcpctl
rm -rf /usr/share/kvmd/extras/mcp

if [ -x /etc/init.d/S99kvmd-nginx ]; then
    nginx -t -p /etc/kvmd/nginx -c /etc/kvmd/nginx-kvmd.conf
    /etc/init.d/S99kvmd-nginx restart || /etc/init.d/S99kvmd-nginx reload
fi

if [ "$PURGE" -eq 1 ]; then
    rm -rf /userdata/glkvm-mcp
    rm -rf /etc/kvmd/user/mcp
    echo "Purged /userdata/glkvm-mcp and /etc/kvmd/user/mcp."
else
    echo "Service uninstalled (preserved /userdata/glkvm-mcp and /etc/kvmd/user/mcp)."
fi

echo "Note: if you want to revert kvmd.auth.usc in /etc/kvmd/override.yaml, restore its backup and restart S98kvmd."
