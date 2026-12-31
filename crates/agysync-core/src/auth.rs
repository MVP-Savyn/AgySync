use crate::config::{atomic_write_str, save_config, AppPaths};
use crate::error::{AgySyncError, Result};
use crate::git_engine::GitEngine;
use crate::logging::log_diagnostic;
use crate::models::{AuthConfig, SyncConfig};
use reqwest::blocking::Client;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const KEYRING_SERVICE: &str = "agysync";
pub const KEYRING_ACCOUNT: &str = "github_oauth_token";
pub const GITHUB_OAUTH_BASE: &str = "https://github.com";
pub const GITHUB_API_BASE: &str = "https://api.github.com";
pub const DEFAULT_OAUTH_CALLBACK_PORT: u16 = 42819;
/// Public OAuth App Client ID (Device Flow enabled, no secret required) used as a zero-config
/// fallback on platforms without Git Credential Manager (such as Linux/CachyOS) when no custom
/// `AGYSYNC_GITHUB_CLIENT_ID` is baked into the build.
pub const FALLBACK_PUBLIC_GITHUB_CLIENT_ID: &str = "178c6fc778ccc68e1d6a";
pub const USER_AGENT: &str = concat!("agysync/", env!("CARGO_PKG_VERSION"));

/// Abstract credential store enabling OS keyring in production and in-memory isolation in tests.
pub trait SecretStore: Send + Sync {
    fn get_token(&self) -> Result<Option<String>>;
    fn set_token(&self, token: &str) -> Result<()>;
    fn delete_token(&self) -> Result<()>;
}

/// Native OS credential vault (Windows Credential Manager, macOS Keychain, Linux Secret Service)
/// with an optional `0o600` local fallback file on Linux when no D-Bus Secret Service daemon
/// (such as gnome-keyring or KWallet) is active (e.g. Hyprland/Sway/WSL Arch).
#[derive(Debug, Clone)]
pub struct KeyringSecretStore {
    service: String,
    account: String,
    fallback_file: Option<PathBuf>,
}

impl Default for KeyringSecretStore {
    fn default() -> Self {
        #[cfg(target_os = "linux")]
        let fallback_file = AppPaths::detect()
            .ok()
            .map(|p| p.agysync_dir.join(".github_token"));
        #[cfg(not(target_os = "linux"))]
        let fallback_file = None;

        Self {
            service: KEYRING_SERVICE.to_string(),
            account: KEYRING_ACCOUNT.to_string(),
            fallback_file,
        }
    }
}

impl KeyringSecretStore {
    pub fn new(service: impl Into<String>, account: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            account: account.into(),
            fallback_file: None,
        }
    }

    /// Create a store with an explicit local fallback path (primarily for isolated tests).
    pub fn with_fallback_file(
        service: impl Into<String>,
        account: impl Into<String>,
        fallback_file: PathBuf,
    ) -> Self {
        Self {
            service: service.into(),
            account: account.into(),
            fallback_file: Some(fallback_file),
        }
    }

    fn entry(&self) -> Result<keyring::Entry> {
        keyring::Entry::new(&self.service, &self.account)
            .map_err(|e| AgySyncError::Auth(format!("Failed to access OS keyring entry: {e}")))
    }

    fn read_fallback(&self) -> Option<String> {
        let path = self.fallback_file.as_ref()?;
        let content = fs::read_to_string(path).ok()?;
        let trimmed = content.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    fn write_fallback(path: &Path, token: &str) -> Result<()> {
        atomic_write_str(path, token.trim())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    fn remove_fallback(&self) {
        if let Some(path) = &self.fallback_file {
            let _ = fs::remove_file(path);
        }
    }
}

impl SecretStore for KeyringSecretStore {
    fn get_token(&self) -> Result<Option<String>> {
        match self.entry().and_then(|e| {
            e.get_password().map_err(|err| match err {
                keyring::Error::NoEntry => AgySyncError::Auth("__no_entry__".to_string()),
                other => AgySyncError::Auth(format!("Failed to read token from OS keyring: {other}")),
            })
        }) {
            Ok(secret) if !secret.trim().is_empty() => Ok(Some(secret)),
            Ok(_) => Ok(self.read_fallback()),
            Err(AgySyncError::Auth(msg)) if msg == "__no_entry__" => Ok(self.read_fallback()),
            Err(err) => {
                if let Some(tok) = self.read_fallback() {
                    return Ok(Some(tok));
                }
                if self.fallback_file.is_some() {
                    Ok(None)
                } else {
                    Err(err)
                }
            }
        }
    }

    fn set_token(&self, token: &str) -> Result<()> {
        let keyring_res = self.entry().and_then(|entry| {
            entry.set_password(token).map_err(|e| {
                AgySyncError::Auth(format!("Failed to save token in OS keyring: {e}"))
            })
        });

        match keyring_res {
            Ok(()) => {
                self.remove_fallback();
                Ok(())
            }
            Err(err) => {
                if let Some(path) = &self.fallback_file {
                    log_diagnostic(
                        "WARN",
                        &format!(
                            "OS keyring unavailable ({err}); storing GitHub token with 0600 permissions at {}",
                            path.display()
                        ),
                    );
                    Self::write_fallback(path, token)
                } else {
                    Err(err)
                }
            }
        }
    }

    fn delete_token(&self) -> Result<()> {
        self.remove_fallback();
        let entry = self.entry()?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => {
                if self.fallback_file.is_some() {
                    log_diagnostic(
                        "WARN",
                        &format!("Ignoring unavailable OS keyring during token cleanup: {e}"),
                    );
                    Ok(())
                } else {
                    Err(AgySyncError::Auth(format!(
                        "Failed to delete token from OS keyring: {e}"
                    )))
                }
            }
        }
    }
}

/// Thread-safe in-memory credential store for deterministic unit/integration tests.
#[derive(Debug, Default)]
pub struct MemorySecretStore {
    token: Mutex<Option<String>>,
}

impl SecretStore for MemorySecretStore {
    fn get_token(&self) -> Result<Option<String>> {
        Ok(self.token.lock().unwrap().clone())
    }

    fn set_token(&self, token: &str) -> Result<()> {
        *self.token.lock().unwrap() = Some(token.to_string());
        Ok(())
    }

    fn delete_token(&self) -> Result<()> {
        *self.token.lock().unwrap() = None;
        Ok(())
    }
}

/// Resolve the distributable public GitHub OAuth Client ID:
/// 1. Runtime env `AGYSYNC_GITHUB_CLIENT_ID`
/// 2. `config.auth.github_client_id`
/// 3. Compile-time `option_env!("AGYSYNC_GITHUB_CLIENT_ID")` baked into release installers
pub fn resolve_github_client_id(auth: &AuthConfig) -> Result<String> {
    if let Ok(env_id) = std::env::var("AGYSYNC_GITHUB_CLIENT_ID") {
        let trimmed = env_id.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    if let Some(cfg_id) = &auth.github_client_id {
        let trimmed = cfg_id.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    if let Some(baked) = option_env!("AGYSYNC_GITHUB_CLIENT_ID") {
        let trimmed = baked.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    Err(AgySyncError::Auth(
        "No hay una credencial de aplicación de GitHub integrada en esta compilación.".to_string(),
    ))
}

/// Resolve optional GitHub OAuth Client Secret (runtime env or compile-time baked) used by
/// native desktop loopback PKCE code exchange (since GitHub still requires `client_secret`
/// alongside `code_verifier`).
pub fn resolve_github_client_secret() -> Option<String> {
    if let Ok(env_sec) = std::env::var("AGYSYNC_GITHUB_CLIENT_SECRET") {
        let trimmed = env_sec.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(baked) = option_env!("AGYSYNC_GITHUB_CLIENT_SECRET") {
        let trimmed = baked.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

/// Resolve optional stateless OAuth token-exchange proxy URL (e.g. a Cloudflare Worker)
/// so release builds can use loopback PKCE without baking `client_secret` into binaries.
pub fn resolve_oauth_exchange_url() -> Option<String> {
    let raw = if let Ok(env_url) = std::env::var("AGYSYNC_OAUTH_EXCHANGE_URL") {
        let trimmed = env_url.trim();
        if !trimmed.is_empty() {
            Some(trimmed.to_string())
        } else {
            None
        }
    } else if let Some(baked) = option_env!("AGYSYNC_OAUTH_EXCHANGE_URL") {
        let trimmed = baked.trim();
        if !trimmed.is_empty() {
            Some(trimmed.to_string())
        } else {
            None
        }
    } else {
        None
    };
    raw.filter(|u| {
        #[cfg(any(test, debug_assertions))]
        {
            u.starts_with("https://") || u.starts_with("http://127.0.0.1")
        }
        #[cfg(not(any(test, debug_assertions)))]
        {
            u.starts_with("https://")
        }
    })
}

/// Resolve local loopback callback port for automatic browser OAuth (`http://127.0.0.1:<port>/callback`).
pub fn resolve_oauth_callback_port() -> u16 {
    if let Ok(raw) = std::env::var("AGYSYNC_OAUTH_CALLBACK_PORT") {
        if let Ok(port) = raw.trim().parse::<u16>() {
            return port;
        }
    }
    if let Some(baked) = option_env!("AGYSYNC_OAUTH_CALLBACK_PORT") {
        if let Ok(port) = baked.trim().parse::<u16>() {
            return port;
        }
    }
    DEFAULT_OAUTH_CALLBACK_PORT
}

/// Returns true when the current build/environment supports 100% automatic loopback browser login.
pub fn supports_automatic_browser_oauth(auth: &AuthConfig) -> bool {
    resolve_github_client_id(auth).is_ok()
        && (resolve_github_client_secret().is_some() || resolve_oauth_exchange_url().is_some())
}

/// Resolve an active GitHub token from env (`AGYSYNC_GITHUB_TOKEN`) or the native OS keyring.
pub fn resolve_active_token(store: &dyn SecretStore) -> Option<String> {
    if let Ok(tok) = std::env::var("AGYSYNC_GITHUB_TOKEN") {
        let t = tok.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    store.get_token().ok().flatten()
}

/// Resolve an active GitHub token from env/keyring, and if the OS keyring entry is missing
/// while the user already has a configured GitHub session (`allow_system_recovery == true`),
/// silently recover a non-interactive session from GitHub CLI (`gh auth token`) or Git Credential
/// Manager (`GCM_INTERACTIVE=never`) and re-persist it into the keyring.
pub fn resolve_active_token_or_recover(
    store: &dyn SecretStore,
    allow_system_recovery: bool,
) -> Option<String> {
    if let Some(tok) = resolve_active_token(store) {
        return Some(tok);
    }
    if !allow_system_recovery {
        return None;
    }
    let recovered = try_silent_gh_cli_token().or_else(try_silent_gcm_github_token)?;
    let _ = store.set_token(&recovered);
    Some(recovered)
}

fn try_silent_gh_cli_token() -> Option<String> {
    let mut cmd = Command::new("gh");
    cmd.args(["auth", "token"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if tok.is_empty() {
        None
    } else {
        Some(tok)
    }
}

fn try_silent_gcm_github_token() -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.args(["credential-manager", "get"])
        .env("GCM_PROVIDER", "github")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"protocol=https\nhost=github.com\n\n");
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        if let Some(pwd) = line.strip_prefix("password=") {
            let trimmed = pwd.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// RFC 7636 PKCE (`S256`) + CSRF `state` parameters generated with OS CSPRNG entropy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkceParameters {
    pub code_verifier: String,
    pub code_challenge: String,
    pub state: String,
}

impl PkceParameters {
    pub fn generate() -> Self {
        let mut verifier_bytes = Vec::with_capacity(48);
        verifier_bytes.extend_from_slice(Uuid::new_v4().as_bytes());
        verifier_bytes.extend_from_slice(Uuid::new_v4().as_bytes());
        verifier_bytes.extend_from_slice(Uuid::new_v4().as_bytes());
        let code_verifier = base64url_encode_no_pad(&verifier_bytes);

        let digest = Sha256::digest(code_verifier.as_bytes());
        let code_challenge = base64url_encode_no_pad(&digest);

        let mut state_bytes = Vec::with_capacity(32);
        state_bytes.extend_from_slice(Uuid::new_v4().as_bytes());
        state_bytes.extend_from_slice(Uuid::new_v4().as_bytes());
        let state = base64url_encode_no_pad(&state_bytes);

        Self {
            code_verifier,
            code_challenge,
            state,
        }
    }
}

/// Ephemeral HTTP listener bound to `127.0.0.1` to capture the GitHub browser OAuth redirect
/// automatically without asking the user to copy/paste any code.
pub struct LoopbackOAuthServer {
    listener: TcpListener,
    port: u16,
}

impl LoopbackOAuthServer {
    pub fn bind(preferred_port: u16) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", preferred_port)).map_err(|e| {
            AgySyncError::Auth(format!(
                "No se pudo iniciar la espera local en 127.0.0.1:{preferred_port}: {e}"
            ))
        })?;
        listener
            .set_nonblocking(true)
            .map_err(|e| AgySyncError::Auth(format!("Error configurando socket local: {e}")))?;
        let port = listener
            .local_addr()
            .map_err(|e| AgySyncError::Auth(format!("No se pudo leer el puerto local: {e}")))?
            .port();
        Ok(Self { listener, port })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/callback", self.port)
    }

    /// Block (with fast cancellation polling) until GitHub redirects the browser to `/callback`,
    /// validate CSRF `state`, render a clean confirmation page, and return the authorization `code`.
    pub fn wait_for_callback(
        &self,
        expected_state: &str,
        cancel: &AtomicBool,
        timeout: Duration,
    ) -> Result<String> {
        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            if cancel.load(Ordering::SeqCst) {
                return Err(AgySyncError::Auth(
                    "Inicio de sesión cancelado por el usuario.".to_string(),
                ));
            }

            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut req_buf = Vec::with_capacity(2048);
                    let mut chunk = [0u8; 1024];
                    loop {
                        match stream.read(&mut chunk) {
                            Ok(0) => break,
                            Ok(n) => {
                                req_buf.extend_from_slice(&chunk[..n]);
                                if req_buf
                                    .windows(4)
                                    .any(|w| w == b"\r\n\r\n")
                                    || req_buf.len() >= 16 * 1024
                                {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    if req_buf.is_empty() {
                        continue;
                    }
                    let req = String::from_utf8_lossy(&req_buf);
                    let first_line = req.lines().next().unwrap_or("");
                    let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let (req_path, query) = target.split_once('?').unwrap_or((target, ""));

                    // Ignore browser housekeeping requests (e.g. /favicon.ico) and unexpected paths.
                    if req_path != "/callback" && !(req_path == "/" && !query.is_empty()) {
                        let _ = stream.write_all(
                            b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
                        );
                        let _ = stream.flush();
                        continue;
                    }

                    let params = parse_query_params(query);

                    // Always validate CSRF `state` BEFORE honoring `error` so stray local tabs cannot abort login.
                    let received_state = params.get("state").map(String::as_str).unwrap_or("");
                    if received_state != expected_state {
                        write_html_response(
                            &mut stream,
                            "400 Bad Request",
                            "Enlace de verificación inválido",
                            "Esta solicitud no coincide con la sesión activa de agysync. Vuelve a la aplicación e inténtalo de nuevo.",
                            false,
                        );
                        continue;
                    }

                    if let Some(err_code) = params.get("error") {
                        let desc = params
                            .get("error_description")
                            .cloned()
                            .unwrap_or_else(|| err_code.clone());
                        write_html_response(
                            &mut stream,
                            "400 Bad Request",
                            "No se completó el inicio de sesión",
                            "Has cancelado o rechazado el acceso en GitHub. Puedes volver a agysync para intentarlo de nuevo.",
                            false,
                        );
                        return Err(AgySyncError::Auth(format!(
                            "GitHub no completó la autorización: {desc}"
                        )));
                    }

                    if let Some(code) = params.get("code").filter(|c| !c.is_empty()) {
                        write_html_response(
                            &mut stream,
                            "200 OK",
                            "¡Sesión iniciada correctamente!",
                            "Ya puedes cerrar esta pestaña y volver a agysync. Todo continuará automáticamente.",
                            true,
                        );
                        return Ok(code.clone());
                    }

                    write_html_response(
                        &mut stream,
                        "400 Bad Request",
                        "Respuesta incompleta de GitHub",
                        "No se recibió el código de confirmación. Vuelve a agysync e inténtalo de nuevo.",
                        false,
                    );
                    return Err(AgySyncError::Auth(
                        "GitHub no devolvió ningún código de autorización.".to_string(),
                    ));
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(err) => {
                    return Err(AgySyncError::Auth(format!(
                        "Error escuchando la confirmación local: {err}"
                    )));
                }
            }
        }

        Err(AgySyncError::Auth(
            "Se agotó el tiempo de espera para completar el inicio de sesión en el navegador."
                .to_string(),
        ))
    }
}

/// Response returned when initiating GitHub OAuth Device Flow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    #[serde(default = "default_poll_interval")]
    pub interval: u64,
}

fn default_poll_interval() -> u64 {
    5
}

/// Single polling step outcome during GitHub OAuth Device Flow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DevicePollResult {
    Authorized {
        access_token: String,
        token_type: String,
        scope: String,
    },
    AuthorizationPending,
    SlowDown {
        interval_secs: u64,
    },
    Expired,
    AccessDenied,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubUser {
    pub login: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnsureRepoResult {
    pub owner: String,
    pub name: String,
    pub clone_url: String,
    pub private: bool,
    pub created: bool,
}

/// HTTP client implementing GitHub OAuth (automatic loopback PKCE + Device Flow)
/// and private Vault repository provisioning.
#[derive(Debug, Clone)]
pub struct GitHubAuthClient {
    http: Client,
    oauth_base: String,
    api_base: String,
}

impl GitHubAuthClient {
    pub fn new() -> Result<Self> {
        Self::with_endpoints(GITHUB_OAUTH_BASE, GITHUB_API_BASE)
    }

    pub fn with_endpoints(
        oauth_base: impl Into<String>,
        api_base: impl Into<String>,
    ) -> Result<Self> {
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| AgySyncError::Auth(format!("Failed to initialize HTTP client: {e}")))?;

        Ok(Self {
            http,
            oauth_base: oauth_base.into().trim_end_matches('/').to_string(),
            api_base: api_base.into().trim_end_matches('/').to_string(),
        })
    }

    /// Build the GitHub browser authorization URL using PKCE (`S256`) and CSRF `state`.
    pub fn build_authorize_url(
        &self,
        client_id: &str,
        redirect_uri: &str,
        pkce: &PkceParameters,
    ) -> String {
        format!(
            "{}/login/oauth/authorize?client_id={}&redirect_uri={}&scope=repo&state={}&code_challenge={}&code_challenge_method=S256",
            self.oauth_base,
            url_encode(client_id),
            url_encode(redirect_uri),
            url_encode(&pkce.state),
            url_encode(&pkce.code_challenge),
        )
    }

    /// Exchange the loopback browser authorization `code` + PKCE `code_verifier` for an access token,
    /// either via an optional stateless proxy (`exchange_url`) or directly against GitHub OAuth.
    pub fn exchange_browser_code(
        &self,
        client_id: &str,
        client_secret: Option<&str>,
        exchange_url: Option<&str>,
        code: &str,
        redirect_uri: &str,
        code_verifier: &str,
    ) -> Result<String> {
        #[derive(Deserialize)]
        struct TokenResponse {
            access_token: Option<String>,
            error: Option<String>,
            error_description: Option<String>,
        }

        let resp = if let Some(proxy_url) = exchange_url {
            self.http
                .post(proxy_url)
                .header("Accept", "application/json")
                .json(&serde_json::json!({
                    "client_id": client_id,
                    "code": code,
                    "redirect_uri": redirect_uri,
                    "code_verifier": code_verifier,
                }))
                .send()
                .map_err(|e| {
                    AgySyncError::Auth(format!("No se pudo completar el inicio de sesión: {e}"))
                })?
        } else {
            let url = format!("{}/login/oauth/access_token", self.oauth_base);
            let mut form: Vec<(&str, &str)> = vec![
                ("client_id", client_id),
                ("code", code),
                ("redirect_uri", redirect_uri),
                ("code_verifier", code_verifier),
            ];
            if let Some(sec) = client_secret {
                form.push(("client_secret", sec));
            }
            self.http
                .post(&url)
                .header("Accept", "application/json")
                .form(&form)
                .send()
                .map_err(|e| {
                    AgySyncError::Auth(format!("No se pudo contactar con GitHub para validar la sesión: {e}"))
                })?
        };

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(AgySyncError::Auth(format!(
                "GitHub rechazó la confirmación de sesión ({status}): {body}"
            )));
        }

        let payload: TokenResponse = resp.json().map_err(|e| {
            AgySyncError::Auth(format!("Respuesta inesperada al confirmar la sesión: {e}"))
        })?;

        if let Some(tok) = payload.access_token.filter(|t| !t.trim().is_empty()) {
            return Ok(tok);
        }

        let detail = payload
            .error_description
            .or(payload.error)
            .unwrap_or_else(|| "sin detalles".to_string());
        Err(AgySyncError::Auth(format!(
            "No se pudo completar el inicio de sesión con GitHub: {detail}"
        )))
    }

    /// Step 1 of OAuth Device Flow: request a device code & user verification URL.
    pub fn start_device_flow(&self, client_id: &str) -> Result<DeviceCodeResponse> {
        let url = format!("{}/login/device/code", self.oauth_base);
        let resp = self
            .http
            .post(&url)
            .header("Accept", "application/json")
            .form(&[("client_id", client_id), ("scope", "repo")])
            .send()
            .map_err(|e| AgySyncError::Auth(format!("Failed to reach GitHub OAuth endpoint: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(AgySyncError::Auth(format!(
                "GitHub device code request failed ({status}): {body}"
            )));
        }

        resp.json::<DeviceCodeResponse>().map_err(|e| {
            AgySyncError::Auth(format!("Invalid GitHub device code response JSON: {e}"))
        })
    }

    /// Step 2 of OAuth Device Flow: perform one non-blocking poll for authorization completion.
    pub fn poll_device_token_once(
        &self,
        client_id: &str,
        device_code: &str,
    ) -> Result<DevicePollResult> {
        let url = format!("{}/login/oauth/access_token", self.oauth_base);
        let resp = self
            .http
            .post(&url)
            .header("Accept", "application/json")
            .form(&[
                ("client_id", client_id),
                ("device_code", device_code),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ])
            .send()
            .map_err(|e| AgySyncError::Auth(format!("Failed to poll GitHub OAuth token: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(AgySyncError::Auth(format!(
                "GitHub token poll returned HTTP {status}: {body}"
            )));
        }

        #[derive(Deserialize)]
        struct RawPoll {
            access_token: Option<String>,
            token_type: Option<String>,
            scope: Option<String>,
            error: Option<String>,
            error_description: Option<String>,
            interval: Option<u64>,
        }

        let payload: RawPoll = resp.json().map_err(|e| {
            AgySyncError::Auth(format!("Invalid GitHub token poll JSON: {e}"))
        })?;

        if let Some(access_token) = payload.access_token {
            return Ok(DevicePollResult::Authorized {
                access_token,
                token_type: payload.token_type.unwrap_or_else(|| "bearer".to_string()),
                scope: payload.scope.unwrap_or_default(),
            });
        }

        match payload.error.as_deref() {
            Some("authorization_pending") => Ok(DevicePollResult::AuthorizationPending),
            Some("slow_down") => Ok(DevicePollResult::SlowDown {
                interval_secs: payload.interval.unwrap_or(10),
            }),
            Some("expired_token") => Ok(DevicePollResult::Expired),
            Some("access_denied") => Ok(DevicePollResult::AccessDenied),
            Some(other) => Err(AgySyncError::Auth(format!(
                "GitHub OAuth error '{other}': {}",
                payload.error_description.unwrap_or_default()
            ))),
            None => Err(AgySyncError::Auth(
                "Unexpected empty response from GitHub OAuth endpoint".to_string(),
            )),
        }
    }

    /// Blocking convenience loop for CLI login that respects GitHub's polling interval and expiry.
    pub fn wait_for_device_token(
        &self,
        client_id: &str,
        device: &DeviceCodeResponse,
    ) -> Result<String> {
        let deadline = Instant::now() + Duration::from_secs(device.expires_in.max(30));
        let mut interval = Duration::from_secs(device.interval.max(1));

        while Instant::now() < deadline {
            thread::sleep(interval);
            match self.poll_device_token_once(client_id, &device.device_code)? {
                DevicePollResult::Authorized { access_token, .. } => return Ok(access_token),
                DevicePollResult::AuthorizationPending => {}
                DevicePollResult::SlowDown { interval_secs } => {
                    interval = Duration::from_secs(interval_secs.max(interval.as_secs() + 5));
                }
                DevicePollResult::Expired => {
                    return Err(AgySyncError::Auth(
                        "GitHub device code expired before authorization completed".to_string(),
                    ));
                }
                DevicePollResult::AccessDenied => {
                    return Err(AgySyncError::Auth(
                        "GitHub authorization was denied by user".to_string(),
                    ));
                }
            }
        }

        Err(AgySyncError::Auth(
            "Timed out waiting for GitHub device authorization".to_string(),
        ))
    }

    /// Fetch the authenticated GitHub user profile for `token`.
    pub fn get_authenticated_user(&self, token: &str) -> Result<GitHubUser> {
        let url = format!("{}/user", self.api_base);
        let resp = self
            .http
            .get(&url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .map_err(|e| AgySyncError::Auth(format!("Failed to query GitHub /user: {e}")))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(AgySyncError::Auth(format!(
                "GitHub authentication check failed ({status}): {body}"
            )));
        }

        resp.json::<GitHubUser>()
            .map_err(|e| AgySyncError::Auth(format!("Invalid GitHub /user JSON: {e}")))
    }

    /// Check if private sync repo `<owner>/<repo_name>` exists; if not, create it automatically
    /// as a private repository via GitHub REST API.
    pub fn ensure_private_sync_repo(
        &self,
        token: &str,
        repo_name: &str,
    ) -> Result<EnsureRepoResult> {
        let user = self.get_authenticated_user(token)?;
        let check_url = format!(
            "{}/repos/{}/{}",
            self.api_base,
            crate::providers::github_releases::url_encode_component(&user.login),
            crate::providers::github_releases::url_encode_component(repo_name)
        );

        #[derive(Deserialize)]
        struct RepoDto {
            name: String,
            clone_url: String,
            private: bool,
        }

        let check = self
            .http
            .get(&check_url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .map_err(|e| AgySyncError::Auth(format!("Failed to check GitHub repo: {e}")))?;

        if check.status() == StatusCode::OK {
            let mut dto: RepoDto = check
                .json()
                .map_err(|e| AgySyncError::Auth(format!("Invalid repo JSON: {e}")))?;

            // Strictly guarantee the sync & projects vault repository is private.
            if !dto.private {
                let patch = self
                    .http
                    .patch(&check_url)
                    .bearer_auth(token)
                    .header("Accept", "application/vnd.github+json")
                    .header("X-GitHub-Api-Version", "2022-11-28")
                    .json(&serde_json::json!({ "private": true }))
                    .send()
                    .map_err(|e| {
                        AgySyncError::Auth(format!("Failed to set GitHub repo private: {e}"))
                    })?;
                if !patch.status().is_success() {
                    let status = patch.status();
                    let body = patch.text().unwrap_or_default();
                    return Err(AgySyncError::Auth(format!(
                        "GitHub repo '{}' is public and could not be switched to private ({status}): {body}",
                        dto.name
                    )));
                }
                if let Ok(patched) = patch.json::<RepoDto>() {
                    dto = patched;
                } else {
                    dto.private = true;
                }
            }

            return Ok(EnsureRepoResult {
                owner: user.login,
                name: dto.name,
                clone_url: dto.clone_url,
                private: dto.private,
                created: false,
            });
        }

        if check.status() != StatusCode::NOT_FOUND {
            let status = check.status();
            let body = check.text().unwrap_or_default();
            return Err(AgySyncError::Auth(format!(
                "GitHub repo lookup failed ({status}): {body}"
            )));
        }

        let create_url = format!("{}/user/repos", self.api_base);
        let create = self
            .http
            .post(&create_url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .json(&serde_json::json!({
                "name": repo_name,
                "private": true,
                "auto_init": true,
                "description": "Private Antigravity memory and settings vault managed by agysync"
            }))
            .send()
            .map_err(|e| AgySyncError::Auth(format!("Failed to create GitHub repo: {e}")))?;

        if !create.status().is_success() {
            let status = create.status();
            let body = create.text().unwrap_or_default();
            return Err(AgySyncError::Auth(format!(
                "GitHub private repo creation failed ({status}): {body}"
            )));
        }

        let dto: RepoDto = create
            .json()
            .map_err(|e| AgySyncError::Auth(format!("Invalid created repo JSON: {e}")))?;

        Ok(EnsureRepoResult {
            owner: user.login,
            name: dto.name,
            clone_url: dto.clone_url,
            private: dto.private,
            created: true,
        })
    }
}

/// Step A of GitHub onboarding: validate the access token against `/user`, persist it securely
/// in the native OS keyring (`SecretStore`), and save `github_username` in `config.toml`.
pub fn store_authorized_user(
    paths: &AppPaths,
    config: &mut SyncConfig,
    client: &GitHubAuthClient,
    store: &dyn SecretStore,
    token: &str,
) -> Result<GitHubUser> {
    let user = client.get_authenticated_user(token)?;
    store.set_token(token)?;
    config.auth.github_username = Some(user.login.clone());
    config.auth.github_avatar_url = user
        .avatar_url
        .clone()
        .or_else(|| Some(format!("https://github.com/{}.png?size=240", user.login)));
    save_config(paths, config)?;
    Ok(user)
}

/// Ensure the Vault repository has at least one commit pushed to the remote branch so that
/// GitHub Releases API never rejects uploads with HTTP 422 ("Repository is empty.").
pub fn ensure_vault_not_empty(
    effective: &AppPaths,
    config: &SyncConfig,
    token: Option<&str>,
    allow_local_only: bool,
) -> Result<()> {
    let _vault_lock =
        crate::locking::SyncLock::acquire_with_timeout(effective, Duration::from_secs(15))?;
    let branch = config.branch_for(effective.session);
    let git = GitEngine::new(&effective.vault_dir);
    git.ensure_initialized(branch, config.git.remote_url.as_deref())?;

    let has_commits = git.has_head_commit();
    if !has_commits {
        let transfers_path = effective.transfers_file();
        if !transfers_path.exists() {
            crate::config::atomic_write_str(
                &transfers_path,
                "{\n  \"schema_version\": 1,\n  \"bundles\": {}\n}\n",
            )?;
        }
        let _ = git.commit_all("agysync: initialize sync repository")?;
        if !allow_local_only && config.git.remote_url.is_some() {
            let _ = git.push(branch, token);
        }
    }
    Ok(())
}

/// Step B of GitHub onboarding: detect or auto-create the private sync repository on GitHub,
/// save `remote_url`, and clone or initialize the isolated local Vault (without writing tokens
/// into `.git/config`).
pub fn provision_github_vault(
    paths: &AppPaths,
    config: &mut SyncConfig,
    client: &GitHubAuthClient,
    token: &str,
) -> Result<EnsureRepoResult> {
    let repo = client.ensure_private_sync_repo(token, &config.git.repo_name)?;
    config.auth.github_username = Some(repo.owner.clone());
    if config.auth.github_avatar_url.is_none() {
        config.auth.github_avatar_url = Some(format!(
            "https://github.com/{}.png?size=240",
            repo.owner
        ));
    }
    config.git.remote_url = Some(repo.clone_url.clone());
    save_config(paths, config)?;

    let effective = paths.with_config_overrides(config);
    let git = GitEngine::new(&effective.vault_dir);
    git.clone_or_init(&repo.clone_url, &config.git.branch, Some(token))?;
    let _ = ensure_vault_not_empty(&effective, config, Some(token), false);

    Ok(repo)
}

/// Complete zero-friction GitHub setup in one call (used by CLI & direct connect flows).
pub fn complete_github_setup(
    paths: &AppPaths,
    config: &mut SyncConfig,
    client: &GitHubAuthClient,
    store: &dyn SecretStore,
    token: &str,
) -> Result<EnsureRepoResult> {
    let _ = store_authorized_user(paths, config, client, store, token)?;
    provision_github_vault(paths, config, client, token)
}

// ============================================================================
// Internal RFC 7636 / URL / Loopback HTTP helpers (zero external deps needed)
// ============================================================================

fn base64url_encode_no_pad(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    let (chunks, rem) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
    }
    match rem.len() {
        1 => {
            let n = (rem[0] as u32) << 16;
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        }
        2 => {
            let n = ((rem[0] as u32) << 16) | ((rem[1] as u32) << 8);
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        }
        _ => {}
    }
    out
}

fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    out
}

fn url_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((h << 4) | l);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_query_params(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(url_decode(k), url_decode(v));
    }
    map
}

fn write_html_response(
    stream: &mut std::net::TcpStream,
    status: &str,
    title: &str,
    subtitle: &str,
    ok: bool,
) {
    let accent = if ok { "#22c55e" } else { "#ef4444" };
    let symbol = if ok { "&#10003;" } else { "!" };
    let html = format!(
        r#"<!doctype html>
<html lang="es">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>agysync — {title}</title>
<style>
  :root {{ color-scheme: light dark; }}
  body {{
    margin: 0; min-height: 100vh; display: grid; place-items: center;
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif;
    background: #0b0f19; color: #e6edf7;
  }}
  @media (prefers-color-scheme: light) {{
    body {{ background: #f8fafc; color: #0f172a; }}
    .card {{ background: #ffffff !important; border-color: #e2e8f0 !important; box-shadow: 0 12px 32px rgba(15,23,42,.08); }}
    p {{ color: #475569 !important; }}
  }}
  .card {{
    max-width: 420px; width: 90%; padding: 36px 32px; border-radius: 16px;
    background: #121826; border: 1px solid #253047; text-align: center;
  }}
  .icon {{
    width: 52px; height: 52px; border-radius: 50%; margin: 0 auto 18px;
    display: grid; place-items: center; font-size: 24px; font-weight: 700;
    color: #fff; background: {accent};
  }}
  h1 {{ margin: 0 0 10px; font-size: 20px; font-weight: 600; }}
  p {{ margin: 0; font-size: 14.5px; line-height: 1.55; color: #94a3b8; }}
</style>
</head>
<body>
  <div class="card">
    <div class="icon">{symbol}</div>
    <h1>{title}</h1>
    <p>{subtitle}</p>
  </div>
</body>
</html>"#
    );
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tempfile::TempDir;

    fn spawn_mock_github_server(bare_remote_url: String) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let poll_count = Arc::new(AtomicUsize::new(0));
        let repo_created = Arc::new(AtomicUsize::new(0));

        let poll_c = Arc::clone(&poll_count);
        let repo_c = Arc::clone(&repo_created);

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");

                let (status, body) = if first_line.starts_with("POST /login/device/code") {
                    (
                        "200 OK",
                        r#"{"device_code":"dev_123","user_code":"ABCD-1234","verification_uri":"https://github.com/login/device","expires_in":900,"interval":1}"#.to_string(),
                    )
                } else if first_line.starts_with("POST /login/oauth/access_token") {
                    if req.contains("code_verifier=") && req.contains("code=auth_code_pkce_999") {
                        (
                            "200 OK",
                            r#"{"access_token":"gho_pkce_browser_token","token_type":"bearer","scope":"repo"}"#.to_string(),
                        )
                    } else {
                        let attempt = poll_c.fetch_add(1, Ordering::SeqCst);
                        if attempt == 0 {
                            ("200 OK", r#"{"error":"authorization_pending"}"#.to_string())
                        } else {
                            (
                                "200 OK",
                                r#"{"access_token":"gho_mocked_token_12345","token_type":"bearer","scope":"repo"}"#.to_string(),
                            )
                        }
                    }
                } else if first_line.starts_with("GET /user ") {
                    ("200 OK", r#"{"login":"testuser","name":"Test User"}"#.to_string())
                } else if first_line.starts_with("GET /repos/testuser/antigravity-memory-sync") {
                    if repo_c.load(Ordering::SeqCst) == 0 {
                        ("404 Not Found", r#"{"message":"Not Found"}"#.to_string())
                    } else {
                        (
                            "200 OK",
                            serde_json::json!({
                                "name": "antigravity-memory-sync",
                                "clone_url": bare_remote_url,
                                "private": true
                            })
                            .to_string(),
                        )
                    }
                } else if first_line.starts_with("POST /user/repos") {
                    repo_c.store(1, Ordering::SeqCst);
                    (
                        "201 Created",
                        serde_json::json!({
                            "name": "antigravity-memory-sync",
                            "clone_url": bare_remote_url,
                            "private": true
                        })
                        .to_string(),
                    )
                } else {
                    ("404 Not Found", r#"{"message":"unknown route"}"#.to_string())
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        format!("http://{addr}")
    }

    #[test]
    fn oauth_device_flow_auto_repo_creation_and_vault_clone_end_to_end() {
        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("remote.git");
        let init = std::process::Command::new("git")
            .args(["init", "--bare"])
            .arg(&bare)
            .output()
            .unwrap();
        assert!(init.status.success());
        let bare_url = bare.to_string_lossy().to_string();

        let base = spawn_mock_github_server(bare_url.clone());
        let client = GitHubAuthClient::with_endpoints(&base, &base).unwrap();
        let store = MemorySecretStore::default();

        // 1. Device flow: start -> pending -> authorized
        let device = client.start_device_flow("Iv1.testclientid").unwrap();
        assert_eq!(device.user_code, "ABCD-1234");
        assert_eq!(
            client
                .poll_device_token_once("Iv1.testclientid", &device.device_code)
                .unwrap(),
            DevicePollResult::AuthorizationPending
        );
        let token = match client
            .poll_device_token_once("Iv1.testclientid", &device.device_code)
            .unwrap()
        {
            DevicePollResult::Authorized { access_token, .. } => access_token,
            other => panic!("expected Authorized, got {other:?}"),
        };

        // 2. Complete setup: creates private repo, stores token in MemorySecretStore, clones Vault
        let paths = AppPaths::from_roots(
            tmp.path().join("home"),
            tmp.path().join("home/.gemini"),
            tmp.path().join("home/.agysync"),
        );
        let mut cfg = SyncConfig::default();

        let created = complete_github_setup(&paths, &mut cfg, &client, &store, &token).unwrap();
        assert!(created.created);
        assert!(created.private);
        assert_eq!(created.owner, "testuser");
        assert_eq!(store.get_token().unwrap().as_deref(), Some(token.as_str()));
        assert_eq!(cfg.git.remote_url.as_deref(), Some(bare_url.as_str()));
        assert!(paths.vault_dir.join(".git").exists());

        // 3. Re-running detects existing repo (`created == false`) and never leaks token in .git/config
        let existing = client
            .ensure_private_sync_repo(&token, &cfg.git.repo_name)
            .unwrap();
        assert!(!existing.created);
        let git_config_text =
            std::fs::read_to_string(paths.vault_dir.join(".git/config")).unwrap();
        assert!(!git_config_text.contains(&token));
    }

    #[test]
    fn browser_pkce_loopback_flow_validates_state_and_exchanges_token() {
        let tmp = TempDir::new().unwrap();
        let bare = tmp.path().join("remote.git");
        assert!(std::process::Command::new("git")
            .args(["init", "--bare"])
            .arg(&bare)
            .output()
            .unwrap()
            .status
            .success());
        let bare_url = bare.to_string_lossy().to_string();

        let base = spawn_mock_github_server(bare_url);
        let client = GitHubAuthClient::with_endpoints(&base, &base).unwrap();
        let pkce = PkceParameters::generate();
        assert!(pkce.code_verifier.len() >= 43);
        assert!(!pkce.code_challenge.contains('='));

        let server = LoopbackOAuthServer::bind(0).unwrap();
        let redirect_uri = server.redirect_uri();
        let port = server.port();

        let auth_url = client.build_authorize_url("Ov23liTest", &redirect_uri, &pkce);
        assert!(auth_url.contains("code_challenge_method=S256"));
        assert!(auth_url.contains(&pkce.state));

        let expected_state = pkce.state.clone();
        let sim_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            // 1. Browser requests /favicon.ico (must be ignored gracefully)
            if let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) {
                let _ = s.write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
            }
            // 2. Wrong state (CSRF attempt, must be rejected without finishing)
            if let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) {
                let _ = s.write_all(
                    b"GET /callback?code=evil&state=wrong_state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                );
            }
            // 3. Valid callback with matching state
            if let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) {
                let req = format!(
                    "GET /callback?code=auth_code_pkce_999&state={expected_state} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
                );
                let _ = s.write_all(req.as_bytes());
                let mut resp = String::new();
                let _ = s.read_to_string(&mut resp);
                assert!(resp.contains("200 OK"));
            }
        });

        let cancel = AtomicBool::new(false);
        let code = server
            .wait_for_callback(&pkce.state, &cancel, Duration::from_secs(5))
            .unwrap();
        sim_thread.join().unwrap();
        assert_eq!(code, "auth_code_pkce_999");

        let token = client
            .exchange_browser_code(
                "Ov23liTest",
                Some("mock_secret"),
                None,
                &code,
                &redirect_uri,
                &pkce.code_verifier,
            )
            .unwrap();
        assert_eq!(token, "gho_pkce_browser_token");

        // Decoupled Step 2 (store user) -> Step 3 (provision vault)
        let paths = AppPaths::from_roots(
            tmp.path().join("home"),
            tmp.path().join("home/.gemini"),
            tmp.path().join("home/.agysync"),
        );
        let mut cfg = SyncConfig::default();
        let store = MemorySecretStore::default();

        let user = store_authorized_user(&paths, &mut cfg, &client, &store, &token).unwrap();
        assert_eq!(user.login, "testuser");
        assert_eq!(store.get_token().unwrap().as_deref(), Some("gho_pkce_browser_token"));
        assert!(cfg.git.remote_url.is_none());

        let repo = provision_github_vault(&paths, &mut cfg, &client, &token).unwrap();
        assert!(repo.created);
        assert!(repo.private);
        assert!(cfg.git.remote_url.is_some());
        assert!(paths.vault_dir.join(".git").exists());
    }

    #[test]
    fn ensure_private_sync_repo_upgrades_public_existing_repo_to_private() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let patched = std::sync::Arc::new(AtomicBool::new(false));
        let patched_flag = std::sync::Arc::clone(&patched);

        thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = if first_line.starts_with("GET /user ") {
                    ("200 OK", r#"{"login":"testuser","avatar_url":null}"#.to_string())
                } else if first_line.starts_with("GET /repos/testuser/antigravity-memory-sync ") {
                    (
                        "200 OK",
                        r#"{"name":"antigravity-memory-sync","clone_url":"https://github.com/testuser/antigravity-memory-sync.git","private":false}"#
                            .to_string(),
                    )
                } else if first_line.starts_with("PATCH /repos/testuser/antigravity-memory-sync ") {
                    assert!(req.contains("\"private\":true"));
                    patched_flag.store(true, Ordering::SeqCst);
                    (
                        "200 OK",
                        r#"{"name":"antigravity-memory-sync","clone_url":"https://github.com/testuser/antigravity-memory-sync.git","private":true}"#
                            .to_string(),
                    )
                } else {
                    ("404 Not Found", "{}".to_string())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let base = format!("http://127.0.0.1:{port}");
        let client = GitHubAuthClient::with_endpoints(&base, &base).unwrap();
        let res = client
            .ensure_private_sync_repo("gho_test_token", "antigravity-memory-sync")
            .unwrap();
        assert!(!res.created);
        assert!(res.private);
        assert!(patched.load(Ordering::SeqCst));
    }

    #[test]
    fn keyring_fallback_file_writes_reads_and_cleans_up_atomically() {
        let dir = TempDir::new().unwrap();
        let fallback = dir.path().join(".agysync").join(".github_token");
        let store = KeyringSecretStore::with_fallback_file(
            "agysync-test-nonexistent",
            "test-user",
            fallback.clone(),
        );
        assert_eq!(store.read_fallback(), None);

        KeyringSecretStore::write_fallback(&fallback, "gho_fallback_secret\n").unwrap();
        assert_eq!(
            store.read_fallback().as_deref(),
            Some("gho_fallback_secret")
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&fallback).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        store.remove_fallback();
        assert!(!fallback.exists());
        assert_eq!(store.read_fallback(), None);
    }
}
