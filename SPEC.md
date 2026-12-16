# Especificación Técnica Maestra: `agysync` (v2.1 — Auditada contra `~/.gemini/` real)

Este documento refina la especificación original con los hallazgos verificados sobre una instalación real de Antigravity 2.0 y su documentación oficial de *Lifecycle Hooks*.

## 1. Objetivo
Sincronizar de forma automática, segura y multiplataforma (**Windows, Linux/CachyOS y macOS**) únicamente el estado necesario de **Antigravity** para retomar el trabajo en otro sistema operativo como si se continuara en la misma máquina, usando un repositorio privado de GitHub y un binario nativo ultraligero en Rust + Tauri v2 (Svelte 5).

## 2. Arquitectura (Cargo Workspace)
- `crates/agysync-core`: Motor compartido (patrón *Vault*, `path_mapper`, `sanitizer`, `exclusions`, `manifest`, `locking`, `vault_sync`, `git_engine`, `hooks`, `doctor`, `auth`, `sqlite_sync`).
- `crates/agysync-cli`: Binario *headless* invocado por los *hooks* (`SessionStart`, `Stop`) y línea de comandos.
- `apps/agysync-gui`: App Tauri v2 + Svelte 5 + TypeScript en bandeja del sistema e instalador nativo (`setup.exe` NSIS, `.AppImage`/`PKGBUILD`, `.dmg`).

## 3. Inventario de Sincronización Efectiva (Cero Basura)

| Origen (relativo a `~/.gemini/`) | Destino en Vault (`~/.agysync/vault/`) | Política por defecto |
| :--- | :--- | :--- |
| `antigravity/knowledge/**` | `knowledge/` | Bidireccional completa (excluyendo `*.lock`). |
| `antigravity/brain/<uuid>/*` (artefactos raíz de texto/contexto) | `brain/<uuid>/` | Bidireccional para artefactos de trabajo (`.md`, `.json`, `.txt`, `.yaml`, `.yml`, `.html`, `.mermaid`, `.svg`), excluyendo `.system_generated/`, `scratch/`, `.tempmediaStorage/`, `browser_sandbox/`, `.user_uploaded/` y media binaria pesada por defecto (`max_file_size_mb = 25`). |
| `antigravity/annotations/**` | `annotations/` | Bidireccional completa. |
| `antigravity/chapter_titles/**` | `chapter_titles/` | Bidireccional completa. |
| `config/GEMINI.md`, `config/AGENTS.md` | `config/` | Bidireccional con normalización de rutas (opcional si aún no existe). |
| `config/skills/**`, `config/rules/**` | `config/skills/`, `config/rules/` | Bidireccional (excluyendo `node_modules/`). |
| `config/mcp_config.json` | `config/mcp_config.json` | Opcional (toggle en GUI, respetando symlinks). |
| `antigravity/conversation_summaries.db` | `conversations_meta/summaries.jsonl` | **Fase 6:** Snapshot WAL-safe vía SQLite Online Backup API → JSONL determinista con normalización de `workspace_uris` y merge por `(conversation_id, last_modified_time)`. |

## 4. Contrato Oficial de Hooks (`~/.gemini/config/hooks.json`)
- Estructura plana para `SessionStart` y `Stop` (sin wrapper `matcher`/`hooks`).
- `SessionStart` (`timeout: 15`): `"<abs_path_agysync_cli>" pull --hook-event session-start --quiet --timeout 10`
- `Stop` (`timeout: 10`): `"<abs_path_agysync_cli>" push --detached --hook-event stop --quiet`
- En modo `--hook-event`, `stdout` emite estrictamente `{}` para cumplir el parser `protojson` de Antigravity, todo diagnóstico se escribe en `~/.agysync/sync.log` (rotativo ≤5 MB) y el código de salida es siempre `0`.

## 5. Autenticación Distributable (Fase 4)
- GitHub OAuth Device Flow usando `client_id` público inyectable en build-time (`AGYSYNC_GITHUB_CLIENT_ID` en release CI) o runtime (`config.toml` / env), almacenando el token en el llavero nativo (`keyring`).
- Fallback limpio a Personal Access Token (PAT) o importación desde `gh auth token` para entornos sin OAuth App configurada.
- Nunca se persisten tokens en `.git/config`; las operaciones Git usan credenciales efímeras por invocación.

## 6. Fases y Gates
Cada fase requiere `cargo test --workspace` y `cargo clippy --workspace --all-targets -- -D warnings` en verde antes de avanzar.
