#!/usr/bin/env bash
set -euo pipefail

# =====================================================================
# AgySync — Instalador Universal para cualquier distribución de Linux
# Uso:         curl -fsSL https://mvp-savyn.github.io/AgySync/install.sh | bash
# Desinstalar: curl -fsSL https://mvp-savyn.github.io/AgySync/install.sh | bash -s -- --uninstall
# =====================================================================

REPO="MVP-Savyn/AgySync"
BASE_DL="https://github.com/$REPO/releases/latest/download"
XDG_DATA="${XDG_DATA_HOME:-$HOME/.local/share}"
BIN_DIR="$HOME/.local/bin"
APP_DIR="$XDG_DATA/applications"
ICON_DIR="$XDG_DATA/icons/hicolor/128x128/apps"
DESKTOP_FILE="$APP_DIR/agysync.desktop"
ICON_FILE="$ICON_DIR/agysync.png"

log()  { printf "\033[1;36m[AgySync]\033[0m %s\n" "$*"; }
warn() { printf "\033[1;33m[Aviso]\033[0m %s\n" "$*"; }
err()  { printf "\033[1;31m[Error]\033[0m %s\n" "$*" >&2; }

download_file() {
    local url="$1"
    local dest="$2"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL -o "$dest" "$url"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO "$dest" "$url"
    else
        err "Se necesita 'curl' o 'wget' para descargar AgySync."
        exit 1
    fi
}

do_uninstall() {
    log "Desinstalando AgySync (tus datos en ~/.gemini permanecerán intactos)..."
    pkill -x agysync-gui 2>/dev/null || true
    pkill -x agysync-cli 2>/dev/null || true

    if [ -x "$BIN_DIR/agysync-cli" ]; then
        "$BIN_DIR/agysync-cli" uninstall-cleanup || true
    elif command -v agysync-cli >/dev/null 2>&1; then
        agysync-cli uninstall-cleanup || true
    fi

    rm -f "$BIN_DIR/agysync-gui" "$BIN_DIR/agysync-cli" "$BIN_DIR/AgySync.AppImage"
    rm -f "$DESKTOP_FILE" "$ICON_FILE"
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database "$APP_DIR" 2>/dev/null || true
    fi
    log "AgySync desinstalado limpiamente."
    exit 0
}

if [ "${1:-}" = "--uninstall" ]; then
    do_uninstall
fi

ARCH="$(uname -m)"
case "$ARCH" in
    x86_64|amd64) ARCH_TAG="x86_64" ;;
    *)
        err "Arquitectura no soportada automáticamente aún: $ARCH (disponible para x86_64)."
        exit 1
        ;;
esac

log "Iniciando instalación universal de AgySync para Linux ($ARCH_TAG)..."

pkill -x agysync-gui 2>/dev/null || true
pkill -x agysync-cli 2>/dev/null || true

mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR"

TMP_DIR="$(mktemp -d /tmp/agysync-install-XXXXXX)"
trap 'rm -rf "$TMP_DIR"' EXIT

TAR_URL="$BASE_DL/AgySync-Linux-${ARCH_TAG}.tar.gz"
APPIMAGE_URL="$BASE_DL/AgySync-Linux-${ARCH_TAG}.AppImage"
CLI_URL="$BASE_DL/agysync-cli-linux-${ARCH_TAG}"

log "Descargando última versión desde GitHub Releases..."
if download_file "$TAR_URL" "$TMP_DIR/agysync.tar.gz" 2>/dev/null; then
    tar -xzf "$TMP_DIR/agysync.tar.gz" -C "$TMP_DIR"
    if [ -f "$TMP_DIR/agysync-cli" ]; then
        install -m 755 "$TMP_DIR/agysync-cli" "$BIN_DIR/agysync-cli"
    fi
    if [ -f "$TMP_DIR/agysync-gui" ]; then
        install -m 755 "$TMP_DIR/agysync-gui" "$BIN_DIR/agysync-gui"
    fi
    if [ -f "$TMP_DIR/agysync.png" ]; then
        install -m 644 "$TMP_DIR/agysync.png" "$ICON_FILE"
    fi
else
    warn "Paquete tar.gz no disponible; descargando CLI + AppImage directamente..."
    download_file "$CLI_URL" "$TMP_DIR/agysync-cli"
    install -m 755 "$TMP_DIR/agysync-cli" "$BIN_DIR/agysync-cli"
    if download_file "$APPIMAGE_URL" "$TMP_DIR/AgySync.AppImage" 2>/dev/null; then
        install -m 755 "$TMP_DIR/AgySync.AppImage" "$BIN_DIR/agysync-gui"
    fi
fi

# Fallback icon from GitHub Pages if not bundled
if [ ! -f "$ICON_FILE" ]; then
    download_file "https://mvp-savyn.github.io/AgySync/favicon.png" "$ICON_FILE" 2>/dev/null || true
fi

# Create standard XDG desktop launcher (works on GNOME, KDE, Hyprland, Sway, XFCE, Cinnamon, etc.)
if [ -x "$BIN_DIR/agysync-gui" ]; then
    cat > "$DESKTOP_FILE" <<EOF
[Desktop Entry]
Type=Application
Name=AgySync
GenericName=Antigravity Memory & Project Sync
Comment=Sincroniza tu memoria y proyectos de Antigravity automáticamente entre ordenadores
Exec=$BIN_DIR/agysync-gui
Icon=agysync
Terminal=false
Categories=Development;Utility;
StartupWMClass=agysync
EOF
    chmod 644 "$DESKTOP_FILE"
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database "$APP_DIR" 2>/dev/null || true
    fi
fi

# Register Antigravity lifecycle hooks & Skill so AgySync wakes automatically alongside Antigravity
log "Activando integración automática con Antigravity (hooks + Skill)..."
"$BIN_DIR/agysync-cli" install-hooks --cli-path "$BIN_DIR/agysync-cli" >/dev/null 2>&1 || true
"$BIN_DIR/agysync-cli" install-skill --cli-path "$BIN_DIR/agysync-cli" >/dev/null 2>&1 || true

# Ensure ~/.local/bin is in PATH notice if missing
if [[ ":$PATH:" != *":$BIN_DIR:"* ]]; then
    warn "$BIN_DIR no está todavía en tu PATH."
    warn "Añade esta línea a ~/.bashrc o ~/.zshrc:  export PATH=\"\$HOME/.local/bin:\$PATH\""
fi

log "¡AgySync instalado correctamente!"
log "No necesitas iniciarlo al encender el PC: se abrirá automáticamente junto a Antigravity."
if [ -x "$BIN_DIR/agysync-gui" ]; then
    log "También puedes abrir el panel en cualquier momento ejecutando: $BIN_DIR/agysync-gui"
fi
