# AgySync

Sincronización automática y 100% privada de tu **memoria de trabajo de Antigravity** y tus **proyectos completos** entre **Windows, Linux y macOS**, usando tu propio **repositorio privado de GitHub**.

- **Web oficial y descargas:** https://mvp-savyn.github.io/AgySync/
- **Última versión (Windows / Linux / macOS):** https://github.com/MVP-Savyn/AgySync/releases/latest
- **Sin procesos al arrancar el PC:** AgySync se despierta automáticamente cuando abres Antigravity (mediante `SessionStart` / `Stop` hooks), termina cualquier subida pendiente incluso al cerrarlo y se cierra limpiamente al vaciar la cola.

---

## Instalación rápida

### Windows (x64)
Descarga y ejecuta el instalador gráfico:
- [AgySync-Windows-Setup.exe](https://github.com/MVP-Savyn/AgySync/releases/latest/download/AgySync-Windows-Setup.exe) *(actualiza encima conservando tu sesión y configuración)*
- Versión portátil: [AgySync-Windows-Portable.exe](https://github.com/MVP-Savyn/AgySync/releases/latest/download/AgySync-Windows-Portable.exe)

### Linux (cualquier distribución)
Comando universal compatible con Arch, Debian, Ubuntu, Mint, Fedora, openSUSE, NixOS y cualquier distro `x86_64` (sin necesitar root):
```bash
curl -fsSL https://mvp-savyn.github.io/AgySync/install.sh | bash
```
Paquetes directos también disponibles en Releases: `.AppImage`, `.deb`, `.rpm` y `PKGBUILD` (Arch).

Para desinstalar limpiamente (sin tocar `~/.gemini`):
```bash
curl -fsSL https://mvp-savyn.github.io/AgySync/install.sh | bash -s -- --uninstall
```

### macOS (Apple Silicon & Intel)
Descarga la imagen universal:
- [AgySync-macOS.dmg](https://github.com/MVP-Savyn/AgySync/releases/latest/download/AgySync-macOS.dmg)

---

## Características principales
- **Patrón Vault aislado:** jamás inicializa `.git` ni edita archivos vivos in-place dentro de `~/.gemini/antigravity/`. Toda escritura local usa archivo temporal + `rename` atómico.
- **Traducción automática de rutas multi-SO:** convierte rutas entre Windows, Linux y macOS (`{{AGY_HOME}}`, `{{AGY_WS:<alias>}}`, `{{AGY_PROJ:<project_id>}}`) en memoria, planes, JSON y resúmenes SQLite WAL-safe.
- **Traslado rápido de proyectos (`tar + zstdmt`):** compresión streaming multihilo que excluye `node_modules/`, `target/`, `.venv/` y artefactos del SO, actualiza proyectos existentes en su propia carpeta original y preserva tus dependencias locales.
- **Almacenamiento privado verificado:** el repositorio sincronizado en GitHub (`antigravity-memory-sync`) se crea y verifica como **privado**; retención segura por SO (nunca borra la versión previa hasta confirmar el SHA-256 y el push de `transfers.json`).
- **Sanitizador integrado:** redacta claves API, tokens y bloques PEM antes de subir al Vault.
- **Asistente de 1 minuto:** inicio de sesión con GitHub en 1 clic sin pedir Client IDs, tokens ni claves SSH.

## Arquitectura (Cargo Workspace)
- `crates/agysync-core`: motor compartido (Vault, traductor de rutas, sanitizador, Git con cola offline, hooks, keyring nativo, SQLite WAL-safe, bundler streaming `tar + zstdmt`, proveedores GitHub Private Releases / Gofile, worker desacoplado y Skill global).
- `crates/agysync-cli`: binario *headless* ligero invocado por los hooks `SessionStart` y `Stop` de Antigravity, el worker desacoplado y la terminal.
- `apps/agysync-gui`: app de escritorio Tauri v2 + Svelte 5 + bandeja del sistema minimalista y modo acompañante (`--minimized --companion`).
- `docs/`: landing page y documentación en GitHub Pages + instalador universal `install.sh`.

## Desarrollo y verificación
```powershell
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```
