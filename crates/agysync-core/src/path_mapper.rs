use crate::error::{AgySyncError, Result};
use crate::models::{OsKind, WorkspaceMapping};
use serde_json::Value;
use std::path::Path;

pub const HOME_TOKEN: &str = "{{AGY_HOME}}";
const WS_TOKEN_PREFIX: &str = "{{AGY_WS:";
const PROJ_TOKEN_PREFIX: &str = "{{AGY_PROJ:";
const TOKEN_SUFFIX: &str = "}}";

/// Extensions eligible for bidirectional path translation.
pub const MAPPABLE_EXTENSIONS: &[&str] = &["json", "jsonl", "md", "txt", "yaml", "yml"];

#[derive(Debug, Clone)]
struct PrefixRule {
    token: String,
    /// Native path trimmed of trailing slashes (e.g., `C:\Users\T0xic` or `/home/t0xic`).
    native_path: String,
    /// Forward-slash path trimmed of trailing slashes (e.g., `C:/Users/T0xic` or `/home/t0xic`).
    slash_path: String,
    /// Path formatted for appending after `file:///` (no leading slash: `C:/Users/T0xic` or `home/t0xic`).
    uri_body: String,
    /// Percent-encoded URI body for spaces (`%20`).
    uri_body_encoded: String,
}

/// Deterministic, bidirectional path translator between Local OS paths and Canonical placeholders
/// (`{{AGY_HOME}}` and `{{AGY_WS:<alias>}}`).
#[derive(Debug, Clone)]
pub struct PathMapper {
    os: OsKind,
    /// Sorted from longest local path to shortest so nested workspaces always match before HOME.
    rules: Vec<PrefixRule>,
}

impl PathMapper {
    pub fn new(os: OsKind, home_dir: &Path, workspaces: &[WorkspaceMapping]) -> Self {
        let mut entries: Vec<(String, String)> = Vec::with_capacity(workspaces.len() * 2 + 1);
        for ws in workspaces {
            let trimmed = trim_trailing_seps(&ws.local_path.to_string_lossy());
            if !trimmed.is_empty() {
                entries.push((format!("{WS_TOKEN_PREFIX}{}{TOKEN_SUFFIX}", ws.alias), trimmed.clone()));
                if let Some(pid) = &ws.project_id {
                    let pid_trimmed = pid.trim();
                    if !pid_trimmed.is_empty() {
                        entries.push((
                            format!("{PROJ_TOKEN_PREFIX}{pid_trimmed}{TOKEN_SUFFIX}"),
                            trimmed,
                        ));
                    }
                }
            }
        }
        let home_trimmed = trim_trailing_seps(&home_dir.to_string_lossy());
        if !home_trimmed.is_empty() {
            entries.push((HOME_TOKEN.to_string(), home_trimmed));
        }

        // Longest prefix first so a workspace inside $HOME matches before {{AGY_HOME}}.
        entries.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));

        let rules = entries
            .into_iter()
            .map(|(token, raw)| build_rule(os, token, &raw))
            .collect();

        Self { os, rules }
    }

    pub fn is_mappable_file(path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|ext| {
                let lower = ext.to_ascii_lowercase();
                MAPPABLE_EXTENSIONS.contains(&lower.as_str())
            })
            .unwrap_or(false)
    }

    /// Translate local OS paths to canonical tokens (`Local -> Canonical`) for a given file path.
    /// JSON and JSONL files are parsed, transformed at the string-value level, and validated.
    pub fn normalize_file(&self, file_path: &Path, content: &str) -> Result<String> {
        match file_ext_lower(file_path).as_deref() {
            Some("json") => self.transform_json(file_path, content, true),
            Some("jsonl") => self.transform_jsonl(file_path, content, true),
            Some(ext) if MAPPABLE_EXTENSIONS.contains(&ext) => Ok(self.normalize_text(content)),
            _ => Ok(content.to_string()),
        }
    }

    /// Translate canonical tokens to local OS paths (`Canonical -> Local`) for a given file path.
    /// JSON and JSONL files are parsed, transformed at the string-value level, and validated.
    pub fn denormalize_file(&self, file_path: &Path, content: &str) -> Result<String> {
        match file_ext_lower(file_path).as_deref() {
            Some("json") => self.transform_json(file_path, content, false),
            Some("jsonl") => self.transform_jsonl(file_path, content, false),
            Some(ext) if MAPPABLE_EXTENSIONS.contains(&ext) => Ok(self.denormalize_text(content)),
            _ => Ok(content.to_string()),
        }
    }

    /// Normalize plain text (Markdown, TXT, YAML) including raw paths, JSON-escaped `\\` snippets,
    /// forward-slash Windows paths, and `file:///` URIs.
    pub fn normalize_text(&self, input: &str) -> String {
        self.normalize_string_impl(input, true)
    }

    /// Denormalize canonical text into local OS paths while keeping `file:///` URIs with `/`.
    pub fn denormalize_text(&self, input: &str) -> String {
        self.denormalize_string_impl(input)
    }

    fn transform_json(&self, file_path: &Path, content: &str, normalize: bool) -> Result<String> {
        if content.trim().is_empty() {
            return Ok(content.to_string());
        }
        let mut val: Value =
            serde_json::from_str(content).map_err(|e| AgySyncError::InvalidJsonAfterMapping {
                path: file_path.to_path_buf(),
                reason: e.to_string(),
            })?;
        self.transform_json_value(&mut val, normalize);
        let serialized = serde_json::to_string_pretty(&val)?;
        // Explicit syntactic validation before returning any JSON output.
        serde_json::from_str::<Value>(&serialized).map_err(|e| {
            AgySyncError::InvalidJsonAfterMapping {
                path: file_path.to_path_buf(),
                reason: e.to_string(),
            }
        })?;
        Ok(serialized)
    }

    fn transform_jsonl(&self, file_path: &Path, content: &str, normalize: bool) -> Result<String> {
        let trailing_newline = content.ends_with('\n');
        let mut out_lines = Vec::new();
        for (idx, line) in content.lines().enumerate() {
            if line.trim().is_empty() {
                out_lines.push(String::new());
                continue;
            }
            let mut val: Value =
                serde_json::from_str(line).map_err(|e| AgySyncError::InvalidJsonAfterMapping {
                    path: file_path.to_path_buf(),
                    reason: format!("line {}: {}", idx + 1, e),
                })?;
            self.transform_json_value(&mut val, normalize);
            let serialized = serde_json::to_string(&val)?;
            serde_json::from_str::<Value>(&serialized).map_err(|e| {
                AgySyncError::InvalidJsonAfterMapping {
                    path: file_path.to_path_buf(),
                    reason: format!("line {}: {}", idx + 1, e),
                }
            })?;
            out_lines.push(serialized);
        }
        let mut joined = out_lines.join("\n");
        if trailing_newline {
            joined.push('\n');
        }
        Ok(joined)
    }

    fn transform_json_value(&self, val: &mut Value, normalize: bool) {
        match val {
            Value::String(s) => {
                *s = if normalize {
                    self.normalize_string_impl(s, false)
                } else {
                    self.denormalize_string_impl(s)
                };
            }
            Value::Array(arr) => {
                for item in arr {
                    self.transform_json_value(item, normalize);
                }
            }
            Value::Object(map) => {
                for (_, v) in map.iter_mut() {
                    self.transform_json_value(v, normalize);
                }
            }
            _ => {}
        }
    }

    fn normalize_string_impl(&self, input: &str, allow_double_backslash: bool) -> String {
        if self.rules.is_empty() || input.is_empty() {
            return input.to_string();
        }

        let case_insensitive = self.os == OsKind::Windows;
        let mut out = String::with_capacity(input.len());
        let bytes = input.as_bytes();
        let mut i = 0;

        while i < bytes.len() {
            let slice = &input[i..];

            if let Some((consumed, replacement, sep_mode)) =
                self.match_local_prefix(slice, case_insensitive, allow_double_backslash)
            {
                out.push_str(&replacement);
                i += consumed;

                // Convert path separators in the immediately following path tail to `/`.
                match sep_mode {
                    SepConvertMode::None => {}
                    SepConvertMode::SingleBackslash => {
                        let tail_len = scan_path_tail_len(&input[i..]);
                        let tail = &input[i..i + tail_len];
                        out.push_str(&tail.replace('\\', "/"));
                        i += tail_len;
                    }
                    SepConvertMode::DoubleBackslash => {
                        let tail_len = scan_path_tail_len(&input[i..]);
                        let tail = &input[i..i + tail_len];
                        out.push_str(&tail.replace("\\\\", "/").replace('\\', "/"));
                        i += tail_len;
                    }
                }
                continue;
            }

            let ch = slice.chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }

        out
    }

    fn match_local_prefix(
        &self,
        slice: &str,
        case_insensitive: bool,
        allow_double_backslash: bool,
    ) -> Option<(usize, String, SepConvertMode)> {
        // 1. Check file:/// URI forms first.
        if let Some(after_scheme) = strip_prefix_ci(slice, "file:///") {
            let scheme_len = "file:///".len();
            for rule in &self.rules {
                // Encoded spaces variant
                if let Some(matched_len) =
                    match_prefix_with_boundary(after_scheme, &rule.uri_body_encoded, case_insensitive)
                {
                    return Some((
                        scheme_len + matched_len,
                        format!("file:///{}", rule.token),
                        SepConvertMode::SingleBackslash,
                    ));
                }
                // Raw URI body variant
                if let Some(matched_len) =
                    match_prefix_with_boundary(after_scheme, &rule.uri_body, case_insensitive)
                {
                    return Some((
                        scheme_len + matched_len,
                        format!("file:///{}", rule.token),
                        SepConvertMode::SingleBackslash,
                    ));
                }
                // Windows drive colon encoded as %3A (e.g., file:///C%3A/Users/...)
                if let Some(encoded_colon) = encode_drive_colon(&rule.uri_body_encoded) {
                    if let Some(matched_len) =
                        match_prefix_with_boundary(after_scheme, &encoded_colon, case_insensitive)
                    {
                        return Some((
                            scheme_len + matched_len,
                            format!("file:///{}", rule.token),
                            SepConvertMode::SingleBackslash,
                        ));
                    }
                }
            }
        }

        // 2. Plain, forward-slash, and JSON-escaped (double backslash) paths.
        for rule in &self.rules {
            if allow_double_backslash && rule.native_path.contains('\\') {
                let escaped = rule.native_path.replace('\\', "\\\\");
                if let Some(matched_len) =
                    match_prefix_with_boundary(slice, &escaped, case_insensitive)
                {
                    return Some((
                        matched_len,
                        rule.token.clone(),
                        SepConvertMode::DoubleBackslash,
                    ));
                }
            }

            if let Some(matched_len) =
                match_prefix_with_boundary(slice, &rule.native_path, case_insensitive)
            {
                let mode = if self.os == OsKind::Windows {
                    SepConvertMode::SingleBackslash
                } else {
                    SepConvertMode::None
                };
                return Some((matched_len, rule.token.clone(), mode));
            }

            if rule.slash_path != rule.native_path {
                if let Some(matched_len) =
                    match_prefix_with_boundary(slice, &rule.slash_path, case_insensitive)
                {
                    return Some((
                        matched_len,
                        rule.token.clone(),
                        SepConvertMode::SingleBackslash,
                    ));
                }
            }
        }

        None
    }

    fn denormalize_string_impl(&self, input: &str) -> String {
        if self.rules.is_empty() || !input.contains("{{AGY_") {
            return input.to_string();
        }

        let mut out = String::with_capacity(input.len());
        let bytes = input.as_bytes();
        let mut i = 0;

        while i < bytes.len() {
            let slice = &input[i..];

            // 1. URI form: `file:///{{TOKEN}}` -> always uses forward slashes and exact 3 slashes.
            if let Some(after_scheme) = strip_prefix_ci(slice, "file:///") {
                let scheme_len = "file:///".len();
                if let Some((token_len, rule)) = self.match_token(after_scheme) {
                    out.push_str("file:///");
                    out.push_str(&rule.uri_body_encoded);
                    i += scheme_len + token_len;
                    // Keep URI tail forward-slashed; advance past tail so nothing rewrites it.
                    let tail_len = scan_path_tail_len(&input[i..]);
                    out.push_str(&input[i..i + tail_len]);
                    i += tail_len;
                    continue;
                }
            }

            // 2. Plain token: `{{TOKEN}}`
            if let Some((token_len, rule)) = self.match_token(slice) {
                out.push_str(&rule.native_path);
                i += token_len;

                if self.os == OsKind::Windows {
                    let tail_len = scan_path_tail_len(&input[i..]);
                    let tail = &input[i..i + tail_len];
                    out.push_str(&tail.replace('/', "\\"));
                    i += tail_len;
                }
                continue;
            }

            let ch = slice.chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }

        out
    }

    fn match_token(&self, slice: &str) -> Option<(usize, &PrefixRule)> {
        if !slice.starts_with("{{AGY_") {
            return None;
        }
        for rule in &self.rules {
            if slice.starts_with(&rule.token) {
                return Some((rule.token.len(), rule));
            }
        }
        None
    }
}

#[derive(Debug, Clone, Copy)]
enum SepConvertMode {
    None,
    SingleBackslash,
    DoubleBackslash,
}

fn build_rule(os: OsKind, token: String, raw: &str) -> PrefixRule {
    let slash_path = raw.replace('\\', "/");
    let native_path = match os {
        OsKind::Windows => slash_path.replace('/', "\\"),
        OsKind::Linux | OsKind::MacOs => slash_path.clone(),
    };
    let uri_body = slash_path.trim_start_matches('/').to_string();
    let uri_body_encoded = uri_body.replace(' ', "%20");

    PrefixRule {
        token,
        native_path,
        slash_path,
        uri_body,
        uri_body_encoded,
    }
}

fn trim_trailing_seps(s: &str) -> String {
    let trimmed = s.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() && !s.is_empty() {
        // Preserve root `/` if someone somehow passed `/`
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

fn file_ext_lower(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() < prefix.len() || !s.is_char_boundary(prefix.len()) {
        return None;
    }
    if s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// Match `prefix` at the start of `slice` and verify the next character is a safe path boundary
/// (preventing `/home/user` from matching `/home/user2/file`).
fn match_prefix_with_boundary(slice: &str, prefix: &str, case_insensitive: bool) -> Option<usize> {
    if prefix.is_empty() {
        return None;
    }

    let matched_len = if case_insensitive {
        match_case_insensitive_len(slice, prefix)?
    } else if slice.starts_with(prefix) {
        prefix.len()
    } else {
        return None;
    };

    let rest = &slice[matched_len..];
    match rest.chars().next() {
        None => Some(matched_len),
        Some(c) if is_valid_prefix_boundary(c) => Some(matched_len),
        Some(_) => None,
    }
}

fn match_case_insensitive_len(slice: &str, prefix: &str) -> Option<usize> {
    let mut s_chars = slice.char_indices();
    for p_ch in prefix.chars() {
        let (_, s_ch) = s_chars.next()?;
        if !s_ch.to_lowercase().eq(p_ch.to_lowercase()) {
            return None;
        }
    }
    let end = match s_chars.next() {
        Some((idx, _)) => idx,
        None => slice.len(),
    };
    Some(end)
}

fn is_valid_prefix_boundary(c: char) -> bool {
    matches!(
        c,
        '/' | '\\'
            | ' '
            | '\t'
            | '\r'
            | '\n'
            | '"'
            | '\''
            | '`'
            | ')'
            | ']'
            | '}'
            | ','
            | ';'
            | '>'
            | '#'
            | '?'
    )
}

/// Scan the tail of a path following a matched prefix/token up to the first hard delimiter
/// or start of another URL/token. Allows spaces and Unicode accents inside path segments.
fn scan_path_tail_len(s: &str) -> usize {
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let rem = &s[idx..];
        if rem.starts_with("http://")
            || rem.starts_with("https://")
            || rem.starts_with("file://")
            || rem.starts_with("{{AGY_")
        {
            break;
        }
        if matches!(
            ch,
            '\r' | '\n' | '"' | '\'' | '`' | ')' | ']' | '}' | '<' | '>' | ';' | ',' | '|'
        ) {
            break;
        }
        end = idx + ch.len_utf8();
    }
    end
}

fn encode_drive_colon(uri_body: &str) -> Option<String> {
    let bytes = uri_body.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(format!("{}%3A{}", bytes[0] as char, &uri_body[2..]))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn win_mapper() -> PathMapper {
        PathMapper::new(
            OsKind::Windows,
            Path::new(r"C:\Users\T0xic"),
            &[
                WorkspaceMapping {
                    alias: "nested".to_string(),
                    local_path: PathBuf::from(r"C:\Users\T0xic\Mi Espacio\Proyecto Café"),
                    project_id: None,
                    last_synced_sha256: None,
                    last_synced_at_unix_secs: None,
                },
                WorkspaceMapping {
                    alias: "sync".to_string(),
                    local_path: PathBuf::from(r"D:\PROJECTS\AntigravitySYNC"),
                    project_id: None,
                    last_synced_sha256: None,
                    last_synced_at_unix_secs: None,
                },
            ],
        )
    }

    fn linux_mapper() -> PathMapper {
        PathMapper::new(
            OsKind::Linux,
            Path::new("/home/t0xic"),
            &[
                WorkspaceMapping {
                    alias: "nested".to_string(),
                    local_path: PathBuf::from("/home/t0xic/trabajo/Proyecto Café"),
                    project_id: None,
                    last_synced_sha256: None,
                    last_synced_at_unix_secs: None,
                },
                WorkspaceMapping {
                    alias: "sync".to_string(),
                    local_path: PathBuf::from("/home/t0xic/dev/AntigravitySYNC"),
                    project_id: None,
                    last_synced_sha256: None,
                    last_synced_at_unix_secs: None,
                },
            ],
        )
    }

    fn mac_mapper() -> PathMapper {
        PathMapper::new(
            OsKind::MacOs,
            Path::new("/Users/t0xic"),
            &[
                WorkspaceMapping {
                    alias: "nested".to_string(),
                    local_path: PathBuf::from("/Users/t0xic/Documents/Proyecto Café"),
                    project_id: None,
                    last_synced_sha256: None,
                    last_synced_at_unix_secs: None,
                },
                WorkspaceMapping {
                    alias: "sync".to_string(),
                    local_path: PathBuf::from("/Users/t0xic/Code/AntigravitySYNC"),
                    project_id: None,
                    last_synced_sha256: None,
                    last_synced_at_unix_secs: None,
                },
            ],
        )
    }

    #[test]
    fn round_trip_json_windows_linux_macos_with_spaces_accents_and_uris() {
        let win = win_mapper();
        let linux = linux_mapper();
        let mac = mac_mapper();

        let original_win_json = r#"{
  "home_file": "C:\\Users\\T0xic\\notas\\árbol con espacios\\plan.md",
  "nested_ws": "C:\\Users\\T0xic\\Mi Espacio\\Proyecto Café\\src\\lib.rs",
  "other_ws": "d:\\projects\\AntigravitySYNC\\Cargo.toml",
  "uri_home": "file:///C:/Users/T0xic/notas/plan.md",
  "uri_nested": "file:///C:/Users/T0xic/Mi%20Espacio/Proyecto%20Café/README.md",
  "untouched_similar_user": "C:\\Users\\T0xic2\\file.txt"
}"#;

        let canonical = win
            .normalize_file(Path::new("mcp_config.json"), original_win_json)
            .unwrap();
        let parsed_canon: Value = serde_json::from_str(&canonical).unwrap();
        assert_eq!(
            parsed_canon["home_file"],
            "{{AGY_HOME}}/notas/árbol con espacios/plan.md"
        );
        assert_eq!(parsed_canon["nested_ws"], "{{AGY_WS:nested}}/src/lib.rs");
        assert_eq!(parsed_canon["other_ws"], "{{AGY_WS:sync}}/Cargo.toml");
        assert_eq!(
            parsed_canon["uri_home"],
            "file:///{{AGY_HOME}}/notas/plan.md"
        );
        assert_eq!(
            parsed_canon["uri_nested"],
            "file:///{{AGY_WS:nested}}/README.md"
        );
        assert_eq!(
            parsed_canon["untouched_similar_user"],
            r"C:\Users\T0xic2\file.txt"
        );

        // Canonical -> Linux
        let on_linux = linux
            .denormalize_file(Path::new("mcp_config.json"), &canonical)
            .unwrap();
        let parsed_linux: Value = serde_json::from_str(&on_linux).unwrap();
        assert_eq!(
            parsed_linux["home_file"],
            "/home/t0xic/notas/árbol con espacios/plan.md"
        );
        assert_eq!(
            parsed_linux["nested_ws"],
            "/home/t0xic/trabajo/Proyecto Café/src/lib.rs"
        );
        assert_eq!(
            parsed_linux["uri_home"],
            "file:///home/t0xic/notas/plan.md"
        );
        assert_eq!(
            parsed_linux["uri_nested"],
            "file:///home/t0xic/trabajo/Proyecto%20Café/README.md"
        );

        // Linux -> Canonical -> macOS -> Canonical -> Windows
        let canon_from_linux = linux
            .normalize_file(Path::new("mcp_config.json"), &on_linux)
            .unwrap();
        assert_eq!(canon_from_linux, canonical);

        let on_mac = mac
            .denormalize_file(Path::new("mcp_config.json"), &canon_from_linux)
            .unwrap();
        let parsed_mac: Value = serde_json::from_str(&on_mac).unwrap();
        assert_eq!(
            parsed_mac["nested_ws"],
            "/Users/t0xic/Documents/Proyecto Café/src/lib.rs"
        );
        assert_eq!(parsed_mac["uri_home"], "file:///Users/t0xic/notas/plan.md");

        let canon_from_mac = mac
            .normalize_file(Path::new("mcp_config.json"), &on_mac)
            .unwrap();
        assert_eq!(canon_from_mac, canonical);

        let back_to_win = win
            .denormalize_file(Path::new("mcp_config.json"), &canon_from_mac)
            .unwrap();
        let parsed_win: Value = serde_json::from_str(&back_to_win).unwrap();
        assert_eq!(
            parsed_win["home_file"],
            r"C:\Users\T0xic\notas\árbol con espacios\plan.md"
        );
        assert_eq!(
            parsed_win["nested_ws"],
            r"C:\Users\T0xic\Mi Espacio\Proyecto Café\src\lib.rs"
        );
        assert_eq!(parsed_win["other_ws"], r"D:\PROJECTS\AntigravitySYNC\Cargo.toml");
        assert_eq!(parsed_win["uri_home"], "file:///C:/Users/T0xic/notas/plan.md");
    }

    #[test]
    fn markdown_with_links_escaped_snippets_and_multiple_paths() {
        let win = win_mapper();
        let linux = linux_mapper();

        let md = "Ver [plan](file:///C:/Users/T0xic/Mi%20Espacio/Proyecto%20Café/guía.md)\n\
                  Ruta local: `D:\\PROJECTS\\AntigravitySYNC\\SPEC.md`\n\
                  Snippet JSON: \"p\": \"C:\\\\Users\\\\T0xic\\\\config\\\\GEMINI.md\"\n";

        let canonical = win.normalize_file(Path::new("notes.md"), md).unwrap();
        assert!(canonical.contains("file:///{{AGY_WS:nested}}/guía.md"));
        assert!(canonical.contains("`{{AGY_WS:sync}}/SPEC.md`"));
        assert!(canonical.contains("\"{{AGY_HOME}}/config/GEMINI.md\""));

        let on_linux = linux
            .denormalize_file(Path::new("notes.md"), &canonical)
            .unwrap();
        assert!(on_linux.contains("file:///home/t0xic/trabajo/Proyecto%20Café/guía.md"));
        assert!(on_linux.contains("`/home/t0xic/dev/AntigravitySYNC/SPEC.md`"));
        assert!(on_linux.contains("\"/home/t0xic/config/GEMINI.md\""));
    }

    #[test]
    fn invalid_json_is_rejected() {
        let win = win_mapper();
        let err = win
            .normalize_file(Path::new("broken.json"), "{ invalid json")
            .unwrap_err();
        assert!(matches!(err, AgySyncError::InvalidJsonAfterMapping { .. }));
    }

    #[test]
    fn jsonl_round_trip() {
        let win = win_mapper();
        let linux = linux_mapper();
        let jsonl = "{\"p\":\"D:\\\\PROJECTS\\\\AntigravitySYNC\\\\a.md\"}\n{\"u\":\"file:///C:/Users/T0xic/x.md\"}\n";
        let canon = win.normalize_file(Path::new("dump.jsonl"), jsonl).unwrap();
        assert!(canon.contains("{{AGY_WS:sync}}/a.md"));
        assert!(canon.contains("file:///{{AGY_HOME}}/x.md"));

        let on_linux = linux.denormalize_file(Path::new("dump.jsonl"), &canon).unwrap();
        assert!(on_linux.contains("/home/t0xic/dev/AntigravitySYNC/a.md"));
        assert!(on_linux.contains("file:///home/t0xic/x.md"));
    }
}
