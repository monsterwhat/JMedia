#!/usr/bin/env bash
# Auto-updater for the Rust JMedia server.
#
# Checks the latest GitHub release for a Rust asset bundle
# (jmedia-server, jmedia-assets.tar.gz, SHA256SUMS), verifies checksums,
# atomically installs the new binary/assets, restarts jmedia.service and
# verifies /q/health. Rolls back automatically if the new version fails.
#
# Legacy Java releases (for example v1.53.6) do not contain a jmedia-server
# asset and are skipped safely, so this timer can run continuously while the
# Rust release pipeline is being rolled out.
set -euo pipefail

INSTALL_DIR="${JMEDIA_INSTALL_DIR:-/home/alvaro/JMedia-Rust}"
SERVICE_NAME="${JMEDIA_SERVICE_NAME:-jmedia.service}"
REPO="${JMEDIA_UPDATE_REPO:-monsterwhat/JMedia}"
BINARY_PATH="$INSTALL_DIR/jmedia-server"
ASSETS_DIR="$INSTALL_DIR/assets"
VERSION_FILE="$INSTALL_DIR/.jmedia-version"
BACKUP_DIR="$INSTALL_DIR/backups/previous"
LOCK_FILE="$INSTALL_DIR/.updater.lock"
HEALTH_URL="${JMEDIA_HEALTH_URL:-http://127.0.0.1:8080/q/health}"
HEALTH_TIMEOUT_SECS="${JMEDIA_HEALTH_TIMEOUT_SECS:-120}"
RUN_USER="${JMEDIA_RUN_USER:-alvaro}"
RUN_GROUP="${JMEDIA_RUN_GROUP:-alvaro}"
ASSET_BINARY="jmedia-server"
ASSET_ASSETS="jmedia-assets.tar.gz"
ASSET_CHECKSUMS="SHA256SUMS"
REDIRECT_URL="${JMEDIA_RELEASE_LATEST_URL:-https://github.com/$REPO/releases/latest}"
API_URL="${JMEDIA_RELEASE_API_URL:-https://api.github.com/repos/$REPO/releases/latest}"
RELEASE_BASE="${JMEDIA_RELEASE_BASE_URL:-https://github.com/$REPO/releases/download}"
HEALTH_CODE="000"
TMP=""

log() {
    printf '%s [jmedia-updater] %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "$*"
}

cleanup() {
    if [ -n "$TMP" ] && [ -d "$TMP" ]; then
        rm -rf "$TMP"
    fi
}
trap cleanup EXIT

# Prints -1 if $1 < $2, 0 if equal, 1 if $1 > $2.
compare_versions() {
    python3 - "$1" "$2" <<'PY'
import re
import sys

def parse(value):
    match = re.fullmatch(r"v?(\d+)\.(\d+)\.(\d+)", value.strip())
    if not match:
        return None
    return tuple(int(part) for part in match.groups())

left = parse(sys.argv[1])
right = parse(sys.argv[2])
if left is None or right is None:
    left, right = sys.argv[1], sys.argv[2]
if left < right:
    print(-1)
elif left > right:
    print(1)
else:
    print(0)
PY
}

wait_for_health() {
    local deadline=$(( $(date +%s) + HEALTH_TIMEOUT_SECS ))
    while [ "$(date +%s)" -le "$deadline" ]; do
        HEALTH_CODE=$(curl -sS -m 5 -o /dev/null -w '%{http_code}' "$HEALTH_URL" 2>/dev/null || true)
        if [ "$HEALTH_CODE" = "200" ]; then
            return 0
        fi
        sleep 1
    done
    return 1
}

rollback_update() {
    local reason="$1"
    log "ERROR: $reason; rolling back to previous installation"
    if [ -d "$ASSETS_DIR" ]; then
        mv "$ASSETS_DIR" "$INSTALL_DIR/assets.failed" 2>/dev/null || true
    fi
    if [ -d "$TMP/old/assets" ]; then
        cp -a "$TMP/old/assets" "$ASSETS_DIR"
        chown -R "$RUN_USER:$RUN_GROUP" "$ASSETS_DIR"
    fi
    if [ -f "$TMP/old/jmedia-server" ]; then
        cp -a "$TMP/old/jmedia-server" "$INSTALL_DIR/jmedia-server.rollback"
        chown "$RUN_USER:$RUN_GROUP" "$INSTALL_DIR/jmedia-server.rollback"
        chmod 755 "$INSTALL_DIR/jmedia-server.rollback"
        mv -f "$INSTALL_DIR/jmedia-server.rollback" "$BINARY_PATH"
    fi
    if [ -f "$TMP/old/.jmedia-version" ]; then
        cp -a "$TMP/old/.jmedia-version" "$VERSION_FILE"
        chown "$RUN_USER:$RUN_GROUP" "$VERSION_FILE" 2>/dev/null || true
    else
        rm -f "$VERSION_FILE"
    fi
    rm -rf "$INSTALL_DIR/assets.failed"
    if ! systemctl restart "$SERVICE_NAME"; then
        log "ERROR: rollback systemctl restart failed for $SERVICE_NAME"
        return 1
    fi
    if wait_for_health; then
        log "Rollback complete; previous version is healthy (HTTP $HEALTH_CODE)."
    else
        log "ERROR: previous version still unhealthy after rollback (HTTP $HEALTH_CODE); manual intervention required."
    fi
    return 1
}

mkdir -p "$INSTALL_DIR" "$INSTALL_DIR/backups"
exec 9>"$LOCK_FILE"
if ! flock -n 9; then
    log "Another update is already running; skipping"
    exit 0
fi

CURRENT_TAG=""
if [ -f "$VERSION_FILE" ]; then
    CURRENT_TAG=$(tr -d '[:space:]' < "$VERSION_FILE")
fi
CURRENT_TAG="${CURRENT_TAG:-v0.0.0}"

# Resolve the latest release from the browser-facing redirect first (avoids
# unauthenticated GitHub API rate limits), falling back to the REST API.
LATEST_TAG=$(curl -fsSIL --max-time 30 -o /dev/null -w '%{url_effective}' "$REDIRECT_URL" 2>/dev/null \
    | sed -n 's#.*/releases/tag/##p' | head -1 || true)
if ! printf '%s' "$LATEST_TAG" | grep -Eq '^v?[0-9]+(\.[0-9]+)*$'; then
    log "WARN: release redirect returned no usable tag ('$LATEST_TAG'), trying the REST API"
    API_JSON=$(curl -fsSL --max-time 30 -H 'Accept: application/vnd.github+json' "$API_URL") || {
        log "ERROR: could not reach GitHub (redirect and API both failed)"
        exit 1
    }
    LATEST_TAG=$(printf '%s' "$API_JSON" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("tag_name") or "")' 2>/dev/null || true)
fi
if ! printf '%s' "$LATEST_TAG" | grep -Eq '^v?[0-9]+(\.[0-9]+)*$'; then
    log "ERROR: could not determine latest release tag ('$LATEST_TAG')"
    exit 1
fi

CMP=$(compare_versions "$CURRENT_TAG" "$LATEST_TAG")
if [ "$CMP" -eq 0 ]; then
    log "Already up to date ($CURRENT_TAG)."
    exit 0
fi
if [ "$CMP" -gt 0 ]; then
    log "Already up to date (installed $CURRENT_TAG is newer than latest release $LATEST_TAG)."
    exit 0
fi

log "Update found: $CURRENT_TAG -> $LATEST_TAG"
TAG_BASE="$RELEASE_BASE/$LATEST_TAG"

# A release without the Rust binary is a legacy Java release. Skip cleanly.
if ! curl -fsSIL --max-time 30 "$TAG_BASE/$ASSET_BINARY" >/dev/null 2>&1; then
    log "WARN: release $LATEST_TAG has no Rust $ASSET_BINARY asset (legacy Java release or assets not ready); skipping."
    exit 0
fi
for asset in "$ASSET_ASSETS" "$ASSET_CHECKSUMS"; do
    if ! curl -fsSIL --max-time 30 "$TAG_BASE/$asset" >/dev/null 2>&1; then
        log "ERROR: release $LATEST_TAG is missing required asset: $asset"
        exit 1
    fi
done

TMP=$(mktemp -d "$INSTALL_DIR/.update.XXXXXX")
chmod 755 "$TMP"
for asset in "$ASSET_BINARY" "$ASSET_ASSETS" "$ASSET_CHECKSUMS"; do
    log "Downloading $TAG_BASE/$asset ..."
    curl -fSL --retry 3 --retry-delay 5 --max-time 600 -o "$TMP/$asset" "$TAG_BASE/$asset" || {
        log "ERROR: download failed: $asset"
        exit 1
    }
done
log "Verifying SHA256SUMS ..."
if ! ( cd "$TMP" && sha256sum -c "$ASSET_CHECKSUMS" ); then
    log "ERROR: checksum verification failed"
    exit 1
fi

ELF_MAGIC=$(head -c 4 "$TMP/$ASSET_BINARY" | od -An -tx1 | tr -d ' \n')
if [ "$ELF_MAGIC" != "7f454c46" ]; then
    log "ERROR: downloaded $ASSET_BINARY is not an ELF binary"
    exit 1
fi
BIN_SIZE=$(stat -c '%s' "$TMP/$ASSET_BINARY")
if [ "$BIN_SIZE" -lt 10000000 ]; then
    log "ERROR: downloaded $ASSET_BINARY is suspiciously small ($BIN_SIZE bytes)"
    exit 1
fi
ARCHIVE_LIST=$(tar -tzf "$TMP/$ASSET_ASSETS") || {
    log "ERROR: downloaded $ASSET_ASSETS is not a valid tar.gz archive"
    exit 1
}
if printf '%s\n' "$ARCHIVE_LIST" | grep -Eq '(^/|(^|/)\.\.(/|$))'; then
    log "ERROR: $ASSET_ASSETS contains unsafe paths"
    exit 1
fi
log "Release assets verified (binary: $BIN_SIZE bytes)."

mkdir -p "$TMP/assets.new" "$TMP/old"
tar -xzf "$TMP/$ASSET_ASSETS" -C "$TMP/assets.new"
chown -R "$RUN_USER:$RUN_GROUP" "$TMP/assets.new"
chown "$RUN_USER:$RUN_GROUP" "$TMP/$ASSET_BINARY"
chmod 755 "$TMP/$ASSET_BINARY"

if [ ! -x "$BINARY_PATH" ] || [ ! -d "$ASSETS_DIR" ]; then
    log "ERROR: current installation incomplete at $INSTALL_DIR; refusing to update"
    exit 1
fi
cp -a "$BINARY_PATH" "$TMP/old/jmedia-server"
cp -a "$ASSETS_DIR" "$TMP/old/assets"
if [ -f "$VERSION_FILE" ]; then
    cp -a "$VERSION_FILE" "$TMP/old/.jmedia-version"
fi

# Stage and atomically swap binary plus assets.
cp -a "$TMP/$ASSET_BINARY" "$INSTALL_DIR/jmedia-server.new"
chown "$RUN_USER:$RUN_GROUP" "$INSTALL_DIR/jmedia-server.new"
chmod 755 "$INSTALL_DIR/jmedia-server.new"
rm -rf "$INSTALL_DIR/assets.old"
mv "$ASSETS_DIR" "$INSTALL_DIR/assets.old"
mv "$TMP/assets.new" "$ASSETS_DIR"
mv -f "$INSTALL_DIR/jmedia-server.new" "$BINARY_PATH"

log "Installed $LATEST_TAG; restarting $SERVICE_NAME ..."
if ! systemctl restart "$SERVICE_NAME"; then
    rollback_update "systemctl restart failed for $SERVICE_NAME" || true
    exit 1
fi
if wait_for_health; then
    printf '%s\n' "$LATEST_TAG" > "$VERSION_FILE"
    chown "$RUN_USER:$RUN_GROUP" "$VERSION_FILE"
    rm -rf "$BACKUP_DIR"
    mv "$TMP/old" "$BACKUP_DIR"
    chown -R "$RUN_USER:$RUN_GROUP" "$BACKUP_DIR" 2>/dev/null || true
    rm -rf "$INSTALL_DIR/assets.old"
    log "JMedia Rust successfully updated to $LATEST_TAG and healthy (HTTP $HEALTH_CODE)."
    exit 0
fi
rollback_update "health check failed after updating to $LATEST_TAG (last HTTP $HEALTH_CODE)" || true
exit 1
