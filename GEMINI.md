# `agysync` — Guía de Arquitectura e Invariantes

## Mapa del Workspace
- `crates/agysync-core`: Librería compartida de negocio (CERO lógica UI, CERO rutas hardcodeadas).
  - `error.rs`: `AgySyncError` tipado (`thiserror`).
  - `models.rs`: Única fuente de verdad para DTOs serializables (`SyncConfig`, `SyncState`, `SyncReport`, `ConflictRecord`, `TrayHealth`, `DoctorReport`, `TransfersManifest`, `BundleRecord`, `DiscoveredProject`, `UploadQueueFile`, `UploadJob`, etc.) compartidos entre core, CLI y Tauri IPC.
  - `config.rs`: `AppPaths` (inyección total + detección por SO + env overrides `AGYSYNC_*`) y carga/guardado atómico de `config.toml`.
  - `path_mapper.rs`: Traducción bidireccional `{{AGY_HOME}}`, `{{AGY_WS:<alias>}}` y `{{AGY_PROJ:<project_id>}}` en texto, JSON (`serde_json::Value` + validación estricta), JSONL y `file:///`.
  - `sanitizer.rs`: Redacción declarativa (`RegexSet` + reglas extensibles) solo sobre el Vault, nunca sobre archivos vivos.
  - `exclusions.rs`, `manifest.rs`, `locking.rs`, `vault_sync.rs`: Motor Vault aislado con SHA-256, locks exclusivos `fs2` y copias de conflicto seguras.
  - `git_engine.rs`, `hooks.rs`, `doctor.rs`, `auth.rs`, `sqlite_sync.rs`: Git con cola offline, hooks Antigravity, OAuth Device Flow + `keyring`, y merge WAL-safe de `conversation_summaries.db`.
  - **Traslado de Proyectos (v2):**
    - `projects/discovery.rs`: Descubrimiento automático de proyectos (`config.workspaces` + `conversation_summaries.db` + `brain/`/`knowledge/`), `project_id` estable y detección de cambios excluyendo `node_modules/`, `target/`, `.venv/`, etc.
    - `bundler/{archiver.rs, chunker.rs, extractor.rs}`: Compresión streaming multihilo (`tar` + `zstdmt`, `max(1, num_cpus - 1)`), troceado `1,900 MiB` con SHA-256 por parte y global, y extracción segura por staging que preserva dependencias del SO destino, confirma sobrescritura con backup rápido y reescribe memoria de Antigravity.
    - `providers/{mod.rs, github_releases.rs, gofile.rs, transfers_manifest.rs}`: Almacenamiento híbrido (`<= 2 GiB` GitHub Release único, `2 GiB..10 GB` GitHub multipart, `> 10 GB` Gofile con aviso explícito de enlace público) y retención estricta por SO (`{project_id}:{source_os}`: subir → verificar SHA-256 → `git push` `transfers.json` → solo entonces borrar versión previa del mismo SO).
    - `queue/worker.rs`: Cola persistente (`upload_queue.json`, `dirty_projects.json`), bloqueo exclusivo (`worker.lock`) y worker desacoplado (`DETACHED_PROCESS` / `setsid`) que continúa subiendo tras cerrar Antigravity o la GUI.
    - `skill.rs`: Instalador/desinstalador de la Skill global en `~/.gemini/config/skills/agysync/SKILL.md`.
- `crates/agysync-cli`: Binario headless (<5 MB) para `hooks.json`, worker en segundo plano, Skill y terminal (`projects`, `bundle push/pull`, `queue`, `worker run`, `hook-stop`, `session-end`, `install-skill`, `uninstall-cleanup`).
- `apps/agysync-gui`: App Tauri v2 + Svelte 5 + TypeScript + System Tray persistente con progreso en vivo de subidas + panel **Proyectos** + instalador NSIS.

## Invariantes Críticas
1. **Patrón Vault:** Jamás inicializar `.git` ni editar in-place en `~/.gemini/antigravity/`. Toda escritura local usa archivo temporal + `rename` atómico.
2. **Alcance efectivo:** Sincronizar solo lo necesario para continuar el trabajo en otro SO (`knowledge/`, artefactos de texto/planes en raíz de `brain/<uuid>/`, `config/GEMINI.md`, `config/AGENTS.md`, `config/skills/`, `config/rules/`, `annotations/`, `chapter_titles/`, opcionalmente `mcp_config.json`, y resúmenes SQLite). Excluir `.system_generated/`, `scratch/`, `.tempmediaStorage/`, `browser_sandbox/`, `node_modules/`, logs, locks, WAL/SHM y media pesada por defecto.
3. **Contrato `hooks.json`:** `~/.gemini/config/hooks.json` usa arrays planos para `SessionStart` y `Stop`. En modo hook (`--hook-event` / `--quiet`), `stdout` emite únicamente `{}` (protojson válido), los logs van a `~/.agysync/sync.log` (rotativo ≤5 MB) y el proceso siempre sale con código `0`.
4. **Retención por SO y Privacidad Gofile:** Jamás eliminar la versión anterior del mismo SO antes de verificar SHA-256 y confirmar `git push` de `transfers.json`. Jamás subir a Gofile gratuito sin mostrar el aviso explícito (*"Cualquier persona con el enlace puede descargar estos datos"*) y recibir confirmación.
5. **Cero hardcoding / Tests aislados:** Todo test usa `AppPaths::from_roots(tempdir)` y nunca toca `~/.gemini/` real.
6. **Desinstalación segura:** Limpia hooks, `skills/agysync/`, cola/staging y token del llavero; jamás elimina `~/.gemini/` ni datos del usuario.

## Comandos de Verificación
```powershell
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```
