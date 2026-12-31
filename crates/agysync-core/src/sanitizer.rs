use crate::error::{AgySyncError, Result};
use crate::models::SanitizerConfig;
use regex::{Captures, Regex, RegexSet};
use std::borrow::Cow;
use std::sync::OnceLock;

struct BuiltinRule {
    name: &'static str,
    pattern: &'static str,
}

const BUILTIN_RULES: &[BuiltinRule] = &[
    BuiltinRule {
        name: "pem_private_key",
        pattern: r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
    },
    BuiltinRule {
        name: "groq_api_key",
        pattern: r"\bgsk_[A-Za-z0-9]{20,}\b",
    },
    BuiltinRule {
        name: "google_api_key",
        pattern: r"\bAIza[0-9A-Za-z_-]{35}\b",
    },
    BuiltinRule {
        name: "github_token",
        pattern: r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{30,}\b",
    },
    BuiltinRule {
        name: "github_fine_grained_pat",
        pattern: r"\bgithub_pat_[A-Za-z0-9_]{30,}\b",
    },
    BuiltinRule {
        name: "gitlab_pat",
        pattern: r"\bglpat-[A-Za-z0-9_-]{20,}\b",
    },
    BuiltinRule {
        name: "huggingface_token",
        pattern: r"\bhf_[A-Za-z0-9]{25,}\b",
    },
    BuiltinRule {
        name: "stripe_secret_key",
        pattern: r"\b(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{20,}\b",
    },
    BuiltinRule {
        name: "sk_secret_key",
        pattern: r"\bsk-(?:proj-|ant-|live-|test-)?[A-Za-z0-9_-]{20,}\b",
    },
    BuiltinRule {
        name: "aws_access_key_id",
        pattern: r"\bAKIA[0-9A-Z]{16}\b",
    },
    BuiltinRule {
        name: "slack_token",
        pattern: r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b",
    },
    BuiltinRule {
        name: "jwt_token",
        pattern: r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
    },
    BuiltinRule {
        name: "url_basic_auth",
        pattern: r"(?i)https?://[^/\s:@]+:[^/\s@]+@[^\s]+",
    },
];

struct CompiledBuiltins {
    set: RegexSet,
    regexes: Vec<(&'static str, Regex)>,
}

fn builtin_compiled() -> &'static CompiledBuiltins {
    static CELL: OnceLock<CompiledBuiltins> = OnceLock::new();
    CELL.get_or_init(|| {
        let patterns: Vec<&str> = BUILTIN_RULES.iter().map(|r| r.pattern).collect();
        let set = RegexSet::new(&patterns).expect("built-in sanitizer regexes must compile");
        let regexes = BUILTIN_RULES
            .iter()
            .map(|r| (r.name, Regex::new(r.pattern).expect("built-in regex valid")))
            .collect();
        CompiledBuiltins { set, regexes }
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactionHit {
    pub rule_name: String,
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SanitizeResult {
    pub content: String,
    pub redactions: Vec<RedactionHit>,
}

impl SanitizeResult {
    pub fn was_redacted(&self) -> bool {
        !self.redactions.is_empty()
    }
}

/// Scans text destined for the Vault and redacts API keys, tokens, and private keys
/// without ever mutating the live source files.
#[derive(Debug, Clone)]
pub struct Sanitizer {
    enabled: bool,
    placeholder: String,
    extra_set: Option<RegexSet>,
    extra_regexes: Vec<(String, Regex)>,
}

impl Sanitizer {
    pub fn from_config(config: &SanitizerConfig) -> Result<Self> {
        let mut extra_regexes = Vec::with_capacity(config.extra_patterns.len());
        for (idx, pattern) in config.extra_patterns.iter().enumerate() {
            let re = Regex::new(pattern).map_err(|e| AgySyncError::InvalidRegex {
                pattern: pattern.clone(),
                source: e,
            })?;
            extra_regexes.push((format!("custom_{idx}"), re));
        }
        let extra_set = if config.extra_patterns.is_empty() {
            None
        } else {
            Some(
                RegexSet::new(&config.extra_patterns).map_err(|e| AgySyncError::InvalidRegex {
                    pattern: config.extra_patterns.join("|"),
                    source: e,
                })?,
            )
        };

        Ok(Self {
            enabled: config.enabled,
            placeholder: config.placeholder.clone(),
            extra_set,
            extra_regexes,
        })
    }

    /// Sanitize UTF-8 text content, returning the redacted copy and per-rule counts (never values).
    /// Clean strings pay only a `RegexSet` scan and avoid double-scanning or `$` capture expansion.
    pub fn sanitize_str(&self, input: &str) -> SanitizeResult {
        if !self.enabled || input.is_empty() {
            return SanitizeResult {
                content: input.to_string(),
                redactions: Vec::new(),
            };
        }

        let builtins = builtin_compiled();
        let builtin_matches = builtins.set.matches(input);
        let extra_matches = self.extra_set.as_ref().map(|s| s.matches(input));
        let any_extra = extra_matches.as_ref().map(|m| m.matched_any()).unwrap_or(false);

        if !builtin_matches.matched_any() && !any_extra {
            return SanitizeResult {
                content: input.to_string(),
                redactions: Vec::new(),
            };
        }

        let mut current: Cow<'_, str> = Cow::Borrowed(input);
        let mut redactions = Vec::new();
        let placeholder = self.placeholder.as_str();

        for idx in builtin_matches.into_iter() {
            let (name, re) = &builtins.regexes[idx];
            let mut count = 0usize;
            let replaced = re.replace_all(&current, |_: &Captures| {
                count += 1;
                placeholder
            });
            if count > 0 {
                current = Cow::Owned(replaced.into_owned());
                redactions.push(RedactionHit {
                    rule_name: (*name).to_string(),
                    count,
                });
            }
        }

        if let Some(matches) = extra_matches {
            for idx in matches.into_iter() {
                let (name, re) = &self.extra_regexes[idx];
                let mut count = 0usize;
                let replaced = re.replace_all(&current, |_: &Captures| {
                    count += 1;
                    placeholder
                });
                if count > 0 {
                    current = Cow::Owned(replaced.into_owned());
                    redactions.push(RedactionHit {
                        rule_name: name.clone(),
                        count,
                    });
                }
            }
        }

        SanitizeResult {
            content: current.into_owned(),
            redactions,
        }
    }

    /// Sanitize raw bytes only if valid UTF-8 (binary payloads are returned untouched).
    pub fn sanitize_bytes(&self, input: &[u8]) -> (Vec<u8>, Vec<RedactionHit>) {
        if !self.enabled {
            return (input.to_vec(), Vec::new());
        }
        match std::str::from_utf8(input) {
            Ok(text) => {
                let res = self.sanitize_str(text);
                (res.content.into_bytes(), res.redactions)
            }
            Err(_) => (input.to_vec(), Vec::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_common_api_keys_and_pem_blocks() {
        let sanitizer = Sanitizer::from_config(&SanitizerConfig::default()).unwrap();
        let sample = "\
groq = gsk_1234567890abcdefghijklmnop
openai = sk-proj-abcdefghijklmnopqrstuvwxyz1234
google = AIzaSyA1234567890abcdefghijklmnopqrstuv
github = ghp_1234567890abcdefghijklmnopqrstuvwxyz
-----BEGIN RSA PRIVATE KEY-----
MIIEowIBAAKCAQEAnFakeKeyMaterialLine1
MIIEowIBAAKCAQEAnFakeKeyMaterialLine2
-----END RSA PRIVATE KEY-----
safe = hello_world
";
        let res = sanitizer.sanitize_str(sample);
        assert!(res.was_redacted());
        assert!(!res.content.contains("gsk_"));
        assert!(!res.content.contains("sk-proj-"));
        assert!(!res.content.contains("AIza"));
        assert!(!res.content.contains("ghp_"));
        assert!(!res.content.contains("PRIVATE KEY"));
        assert!(res.content.contains("safe = hello_world"));
        assert_eq!(res.redactions.len(), 5);
    }

    #[test]
    fn supports_custom_patterns_and_skips_binary() {
        let cfg = SanitizerConfig {
            extra_patterns: vec![r"CUSTOM_SECRET_[0-9]{6}".to_string()],
            ..Default::default()
        };
        let sanitizer = Sanitizer::from_config(&cfg).unwrap();
        let res = sanitizer.sanitize_str("token=CUSTOM_SECRET_987654");
        assert_eq!(res.content, "token=[REDACTED_BY_AGYSYNC]");
        assert_eq!(res.redactions.len(), 1);

        let bin = vec![0xff, 0xfe, 0x00, 0x01];
        let (out, hits) = sanitizer.sanitize_bytes(&bin);
        assert_eq!(out, bin);
        assert!(hits.is_empty());
    }
}
