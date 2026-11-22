//! Credential-shaped redaction for in-place scrubbing.
//!
//! Conversation artifacts routinely hold provider credentials in places a
//! human reader would not call "message text": tool arguments, shell
//! history, HTTP headers, environment dumps and lease documents. Blanking
//! every textual field destroys the audit value of a transcript; leaving
//! credentials in place leaks them into archives and cross-environment
//! migrations.
//!
//! This module masks only spans that match a known credential shape:
//!
//! - vendor API keys and tokens (OpenAI/Anthropic/OpenRouter, Google,
//!   AWS, GitHub, GitLab, Slack, Stripe, npm, Shopify, Square, PyPI,
//!   Hugging Face, DigitalOcean, Twilio, SendGrid, Mailgun, Telegram,
//!   Discord, Groq, xAI, Cohere, Perplexity, Replicate, Fireworks,
//!   Together, Azure storage),
//! - `Authorization: Bearer …` and Basic credentials,
//! - JWT-shaped tokens and PEM private-key blocks,
//! - lease descriptors (`lease:`, `lease_…`, `lico-lease-…`, `lease://…`
//!   URIs, descriptor-named assignments and structured `leaseDescriptor`
//!   objects) plus credential assignments to a secret-named key.
//!
//! Prefix rules are deliberately narrow, and ordinary assignment rules
//! require an opaque value (16+ non-space characters containing a digit),
//! so prose and source snippets such as `let api_key = get_api_key();` are
//! left untouched. A descriptor-named key is its own signal, so it accepts
//! an opaque words-joined value without a digit. Replacements cover the
//! credential span only: the key name, quotes and surrounding text survive.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

/// Marker used when the caller does not supply one.
pub const DEFAULT_MARKER: &str = "<redacted>";

/// One masked span in the source text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Hit {
    /// Stable rule name that recognized the credential.
    pub rule: &'static str,
    /// Byte offset of the first masked byte.
    pub start: usize,
    /// Byte offset one past the last masked byte.
    pub end: usize,
}

/// Result of masking one string.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Redaction {
    /// Text with every recognized credential span replaced by the marker.
    pub text: String,
    /// Recognized spans in source order.
    pub hits: Vec<Hit>,
}

impl Redaction {
    /// Whether no credential-shaped span was found.
    pub fn is_empty(&self) -> bool {
        self.hits.is_empty()
    }
}

type Validator = fn(&str) -> bool;

struct Rule {
    name: &'static str,
    regex: Regex,
    /// Capture groups that may hold the credential. The first group that
    /// participates is replaced; group 0 is the whole match, and named
    /// prefix rules capture only the secret part.
    capture: &'static [usize],
    validate: Validator,
}

/// Compiled rule set. Build once and reuse; [`redact_text`] uses a
/// process-wide instance.
pub struct Redactor {
    rules: Vec<Rule>,
}

static SHARED: OnceLock<Redactor> = OnceLock::new();

/// The process-wide default redactor.
pub fn shared() -> &'static Redactor {
    SHARED.get_or_init(Redactor::new)
}

/// Mask every credential-shaped span in `text`.
pub fn redact_text(text: &str, marker: &str) -> Redaction {
    shared().redact(text, marker)
}

/// Recursively mask credential-shaped strings in a JSON value. Structured
/// lease-descriptor containers are replaced whole.
///
/// Returns `true` when at least one value changed.
pub fn redact_value(value: &mut Value, marker: &str) -> bool {
    match value {
        Value::String(text) => {
            let redacted = redact_text(text, marker);
            if redacted.is_empty() {
                false
            } else {
                *text = redacted.text;
                true
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |touched, item| redact_value(item, marker) | touched),
        Value::Object(fields) => {
            let mut touched = false;
            for (key, field) in fields.iter_mut() {
                // A structured lease descriptor is a secret-bearing
                // container: mask it whole instead of walking its fields
                // (the inner names need not look credential-shaped).
                if is_lease_descriptor_key(key) && (field.is_object() || field.is_array()) {
                    *field = Value::String(marker.to_string());
                    touched = true;
                } else {
                    touched |= redact_value(field, marker);
                }
            }
            touched
        }
        _ => false,
    }
}

/// Whether an object key names a lease descriptor container.
fn is_lease_descriptor_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    matches!(
        normalized.as_str(),
        "lease" | "leasedescriptor" | "leasetoken" | "leasekey" | "leasesecret"
    )
}

/// Clone one native line and mask credential-shaped strings in every
/// field. `None` means nothing matched; the edit operator then skips the
/// line for `--scrub`.
pub fn redact_line(line: &Value, marker: &str) -> Option<Value> {
    let mut out = line.clone();
    redact_value(&mut out, marker).then_some(out)
}

impl Redactor {
    /// Compile the built-in rule set.
    pub fn new() -> Self {
        Self {
            rules: vec![
                rule(
                    "private-key-block",
                    r"(?s)-----BEGIN (?:[A-Z0-9]+ )?PRIVATE KEY-----.*?-----END (?:[A-Z0-9]+ )?PRIVATE KEY-----",
                    &[0],
                    acceptable,
                ),
                rule(
                    "json-web-token",
                    r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
                    &[0],
                    acceptable,
                ),
                // Covers legacy OpenAI, project/service-account keys,
                // Anthropic (`sk-ant-…`) and OpenRouter (`sk-or-v1-…`).
                rule(
                    "openai-family-key",
                    r"\bsk-(?:(?:ant-(?:api\d+-)?)|(?:proj-)|(?:svcacct-)|(?:admin-)|(?:or-v1-))?[A-Za-z0-9_-]{20,}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "google-api-key",
                    r"\bAIza[0-9A-Za-z_-]{35}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "aws-access-key",
                    r"\b(?:AKIA|ASIA|ABIA|ACCA|AGPA|AIDA|AIPA|ANPA|ANVA|AROA)[A-Z0-9]{16}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "github-token",
                    r"\b(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{22,})\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "gitlab-token",
                    r"\bglpat-[A-Za-z0-9_-]{20,}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "slack-token",
                    r"\b(?:xox[baprs]|xapp)-[A-Za-z0-9-]{10,}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "stripe-key",
                    r"\b[rs]k_(?:live|test)_[A-Za-z0-9]{16,}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "stripe-webhook-secret",
                    r"\bwhsec_[A-Za-z0-9]{16,}\b",
                    &[0],
                    acceptable,
                ),
                rule("npm-token", r"\bnpm_[A-Za-z0-9]{36}\b", &[0], acceptable),
                rule(
                    "shopify-token",
                    r"\bshp(?:at|ca|pa|ss)_[a-fA-F0-9]{32}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "square-token",
                    r"\bsq0(?:atp|csp)-[A-Za-z0-9_-]{22,}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "google-oauth-token",
                    r"\bya29\.[A-Za-z0-9_-]{20,}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "pypi-token",
                    r"\bpypi-AgEIcHlwaS5vcmc[A-Za-z0-9_-]{50,}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "huggingface-token",
                    r"\bhf_[A-Za-z0-9]{30,}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "digitalocean-token",
                    r"\bdop_v1_[a-f0-9]{64}\b",
                    &[0],
                    acceptable,
                ),
                rule("twilio-key", r"\bSK[0-9a-fA-F]{32}\b", &[0], acceptable),
                rule(
                    "sendgrid-key",
                    r"\bSG\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43}\b",
                    &[0],
                    acceptable,
                ),
                rule("mailgun-key", r"\bkey-[0-9a-zA-Z]{32}\b", &[0], acceptable),
                rule(
                    "telegram-bot-token",
                    r"\b\d{8,10}:[A-Za-z0-9_-]{35}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "discord-bot-token",
                    r"\b[MN][A-Za-z0-9]{23}\.[A-Za-z0-9_-]{6}\.[A-Za-z0-9_-]{27}\b",
                    &[0],
                    acceptable,
                ),
                rule("groq-key", r"\bgsk_[A-Za-z0-9]{20,}\b", &[0], acceptable),
                rule("xai-key", r"\bxai-[A-Za-z0-9]{20,}\b", &[0], acceptable),
                rule(
                    "cohere-key",
                    r"\bcohere_[A-Za-z0-9]{16,}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "perplexity-key",
                    r"\bpplx-[A-Za-z0-9]{32,}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "replicate-token",
                    r"\br8_[A-Za-z0-9]{30,}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "fireworks-key",
                    r"\bfw_[A-Za-z0-9]{24,}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "together-key",
                    r"\btgp_v1_[A-Za-z0-9_-]{20,}\b",
                    &[0],
                    acceptable,
                ),
                rule(
                    "azure-account-key",
                    r"(?i)\bAccountKey\s*=\s*([A-Za-z0-9+/=]{40,})",
                    &[1],
                    acceptable,
                ),
                rule(
                    "bearer-token",
                    r"(?i)\b(?:authorization\s*:\s*)?bearer\s+([A-Za-z0-9._~+/=-]{12,})",
                    &[1],
                    plausible_token,
                ),
                rule(
                    "basic-auth",
                    r"(?i)\bauthorization\s*:\s*basic\s+([A-Za-z0-9+/=]{8,})",
                    &[1],
                    acceptable,
                ),
                rule(
                    "lease-uri",
                    r"\blease://[A-Za-z0-9._~:/?#\[\]@!$&*+,;=%-]{12,}",
                    &[0],
                    plausible_token,
                ),
                rule(
                    "lease-prefixed-token",
                    r"(?i)\blease[_:][A-Za-z0-9._~+/=-]{16,}\b",
                    &[0],
                    plausible_token,
                ),
                rule(
                    "lease-named-token",
                    r"(?i)\blease[-.](?:descriptor|token|key|secret)[-_.:=][A-Za-z0-9._~+/=-]{16,}\b",
                    &[0],
                    plausible_token,
                ),
                rule(
                    "lease-vendor-token",
                    r"(?i)\b(?:lico(?:arc)?|acop|credential)[-_.]lease[-_.:=][A-Za-z0-9._~+/=-]{16,}\b",
                    &[0],
                    plausible_token,
                ),
                rule(
                    "env-secret-assignment",
                    r#"\b[A-Z][A-Z0-9_]*(?:_KEY|_TOKEN|_SECRET|_PASSWORD|_CREDENTIAL|_LEASE_DESCRIPTOR|_LEASE_TOKEN)\b\s*[:=]\s*(?:"([^"\r\n]{16,})"|'([^'\r\n]{16,})'|([A-Za-z0-9_./+~=-]{16,}))"#,
                    &[1, 2, 3],
                    plausible_assignment,
                ),
                // A descriptor-named key is itself a strong signal, so an
                // opaque value that is merely long enough is masked even
                // without a digit (descriptors are often words-joined).
                rule(
                    "lease-assignment",
                    r#"(?i)["']?lease(?:[_-]?(?:descriptor|token|key|secret))?\b["']?\s*[:=]\s*(?:"([^"\r\n]{16,})"|'([^'\r\n]{16,})'|([A-Za-z0-9_./+~=-]{16,}))"#,
                    &[1, 2, 3],
                    opaque,
                ),
                rule(
                    "secret-assignment",
                    r#"(?i)["']?(?:api[_-]?key|apikey|access[_-]?key|access[_-]?token|auth[_-]?token|authorization|aws[_-]?secret[_-]?access[_-]?key|bearer[_-]?token|client[_-]?secret|client[_-]?key|id[_-]?token|private[_-]?key|refresh[_-]?token|secret[_-]?key|session[_-]?token|account[_-]?key|password|passwd)\b["']?\s*[:=]\s*(?:"([^"\r\n]{16,})"|'([^'\r\n]{16,})'|([A-Za-z0-9_./+~=-]{16,}))"#,
                    &[1, 2, 3],
                    plausible_assignment,
                ),
            ],
        }
    }

    /// Stable names of every built-in rule, in match-priority order.
    pub fn rule_names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.rules.iter().map(|r| r.name)
    }

    /// Mask every recognized credential span in `text`.
    pub fn redact(&self, text: &str, marker: &str) -> Redaction {
        let mut candidates: Vec<(usize, usize, usize)> = Vec::new();
        for (index, rule) in self.rules.iter().enumerate() {
            for captures in rule.regex.captures_iter(text) {
                let Some(found) = rule.capture.iter().find_map(|group| captures.get(*group)) else {
                    continue;
                };
                if found.start() == found.end() {
                    continue;
                }
                if !(rule.validate)(found.as_str()) {
                    continue;
                }
                candidates.push((found.start(), found.end(), index));
            }
        }

        // Longest match wins at a shared start; earlier (more specific)
        // rules break ties. Overlapping shorter matches are discarded.
        candidates.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(&b.2))
        });

        let mut text_out = String::with_capacity(text.len());
        let mut hits = Vec::new();
        let mut cursor = 0;
        for (start, end, index) in candidates {
            if start < cursor {
                continue;
            }
            text_out.push_str(&text[cursor..start]);
            text_out.push_str(marker);
            hits.push(Hit {
                rule: self.rules[index].name,
                start,
                end,
            });
            cursor = end;
        }
        text_out.push_str(&text[cursor..]);
        Redaction {
            text: text_out,
            hits,
        }
    }
}

impl Default for Redactor {
    fn default() -> Self {
        Self::new()
    }
}

fn rule(name: &'static str, pattern: &str, capture: &'static [usize], validate: Validator) -> Rule {
    Rule {
        name,
        regex: Regex::new(pattern).expect("built-in redaction regex compiles"),
        capture,
        validate,
    }
}

/// Reject the fixture-shaped values that appear in documentation and
/// source snippets rather than in real credentials.
fn acceptable(value: &str) -> bool {
    let value = value.trim();
    if value.len() < 8 {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    const PLACEHOLDERS: &[&str] = &[
        "your-",
        "your_",
        "example",
        "sample",
        "placeholder",
        "redacted",
        "redaction",
        "changeme",
        "change-me",
        "replace-me",
        "insert-",
        "dummy",
        "<",
        "${",
        "{{",
        "...",
        "xxx",
        "todo",
    ];
    if PLACEHOLDERS.iter().any(|marker| lower.contains(marker)) {
        return false;
    }
    // A run like `aaaaaaaaaaaaaaaa` is a fixture, not a credential.
    if lower.bytes().all(|byte| byte == lower.as_bytes()[0]) {
        return false;
    }
    true
}

/// An opaque value with no whitespace. Used when the surrounding key name
/// already names a credential (`leaseDescriptor:`, `lease_token =`).
fn opaque(value: &str) -> bool {
    acceptable(value) && !value.chars().any(char::is_whitespace)
}

/// Opaque lease/bearer values: either contain a digit or are long enough
/// that a prose word is improbable. No whitespace is allowed.
fn plausible_token(value: &str) -> bool {
    if !acceptable(value) || value.chars().any(char::is_whitespace) {
        return false;
    }
    value.bytes().any(|byte| byte.is_ascii_digit()) || value.len() >= 20
}

/// Assignment values are held to the stricter shape: a single opaque token
/// with at least one digit. This keeps `let api_key = get_api_key();` and
/// ordinary quoted prose out of the match set.
fn plausible_assignment(value: &str) -> bool {
    plausible_token(value) && value.bytes().any(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Build a synthetic opaque body without writing a credential-shaped
    /// literal into this source file.
    fn body(len: usize) -> String {
        (0..len)
            .map(|index| if index % 2 == 0 { 'A' } else { '7' })
            .collect()
    }

    fn body_upper(len: usize) -> String {
        (0..len)
            .map(|index| if index % 2 == 0 { 'Q' } else { '4' })
            .collect()
    }

    fn body_hex(len: usize) -> String {
        (0..len)
            .map(|index| if index % 2 == 0 { 'a' } else { '1' })
            .collect()
    }

    fn token(prefix: &str, len: usize) -> String {
        format!("{prefix}{}", body(len))
    }

    #[test]
    fn every_rule_has_a_stable_unique_name() {
        let redactor = Redactor::new();
        let names: Vec<_> = redactor.rule_names().collect();
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), names.len(), "{names:?}");
        assert!(names.contains(&"bearer-token"));
        assert!(names.contains(&"lease-vendor-token"));
        assert!(names.contains(&"openai-family-key"));
    }

    #[test]
    fn masks_vendor_prefixed_credentials() {
        let cases = [
            ("openai-family-key", token("sk-", 40)),
            ("openai-family-key", token("sk-proj-", 40)),
            ("openai-family-key", token("sk-ant-api03-", 40)),
            ("openai-family-key", token("sk-or-v1-", 40)),
            ("google-api-key", token("AIza", 35)),
            ("aws-access-key", format!("AKIA{}", body_upper(16))),
            ("github-token", token("ghp_", 36)),
            ("github-token", format!("github_pat_{}", body(22))),
            ("gitlab-token", token("glpat-", 24)),
            ("slack-token", token("xoxb-", 24)),
            ("stripe-key", token("sk_live_", 24)),
            ("stripe-key", token("rk_test_", 24)),
            ("stripe-webhook-secret", token("whsec_", 24)),
            ("slack-token", token("xapp-", 24)),
            ("npm-token", token("npm_", 36)),
            ("shopify-token", format!("shpat_{}", body_hex(32))),
            ("square-token", token("sq0atp-", 24)),
            ("google-oauth-token", token("ya29.", 24)),
            ("pypi-token", format!("pypi-AgEIcHlwaS5vcmc{}", body(50))),
            ("huggingface-token", token("hf_", 32)),
            ("digitalocean-token", format!("dop_v1_{}", body_hex(64))),
            ("twilio-key", format!("SK{}", body_hex(32))),
            ("sendgrid-key", format!("SG.{}.{}", body(22), body(43))),
            ("mailgun-key", token("key-", 32)),
            ("telegram-bot-token", format!("123456789:{}", body(35))),
            (
                "discord-bot-token",
                format!("M{}.{}.{}", body(23), body(6), body(27)),
            ),
            ("groq-key", token("gsk_", 24)),
            ("xai-key", token("xai-", 24)),
            ("cohere-key", token("cohere_", 24)),
            ("perplexity-key", token("pplx-", 32)),
            ("replicate-token", token("r8_", 32)),
            ("fireworks-key", token("fw_", 26)),
            ("together-key", token("tgp_v1_", 24)),
        ];

        for (expected, secret) in cases {
            let text = format!("before {secret} after");
            let redacted = redact_text(&text, "<redacted>");
            assert_eq!(
                redacted.text, "before <redacted> after",
                "rule {expected} did not mask its credential"
            );
            assert_eq!(redacted.hits.len(), 1, "{expected}");
            assert_eq!(redacted.hits[0].rule, expected);
        }
    }

    #[test]
    fn masks_bearer_basic_azure_jwt_and_private_keys() {
        let bearer = token("opaque.", 32);
        let text = format!("Authorization: Bearer {bearer}");
        let redacted = redact_text(&text, "<redacted>");
        assert_eq!(redacted.text, "Authorization: Bearer <redacted>");
        assert_eq!(redacted.hits[0].rule, "bearer-token");

        let basic = body(20);
        let text = format!("Authorization: Basic {basic}");
        let redacted = redact_text(&text, "<redacted>");
        assert_eq!(redacted.text, "Authorization: Basic <redacted>");
        assert_eq!(redacted.hits[0].rule, "basic-auth");

        let azure = body(44);
        let text = format!("AccountKey={azure};EndpointSuffix=core.windows.net");
        let redacted = redact_text(&text, "<redacted>");
        assert_eq!(
            redacted.text,
            "AccountKey=<redacted>;EndpointSuffix=core.windows.net"
        );
        assert_eq!(redacted.hits[0].rule, "azure-account-key");

        let jwt = format!("{}.{}.{}", token("eyJ", 20), body(20), body(20));
        let redacted = redact_text(&format!("token={jwt}"), "<redacted>");
        assert_eq!(redacted.text, "token=<redacted>");
        assert_eq!(redacted.hits[0].rule, "json-web-token");

        let pem = format!(
            "{}\n{}\n{}",
            ["-----BEGIN ", "OPENSSH ", "PRIVATE KEY-----"].concat(),
            body(40),
            ["-----END ", "OPENSSH ", "PRIVATE KEY-----"].concat(),
        );
        let redacted = redact_text(&format!("key:\n{pem}\ndone"), "<redacted>");
        assert_eq!(redacted.text, "key:\n<redacted>\ndone");
        assert_eq!(redacted.hits[0].rule, "private-key-block");
    }

    #[test]
    fn masks_lease_descriptors() {
        let cases = [
            ("lease-uri", format!("lease://{}", body(24))),
            ("lease-prefixed-token", format!("lease:{}", body(24))),
            ("lease-prefixed-token", format!("lease_{}", body(24))),
            (
                "lease-named-token",
                format!("lease-descriptor-{}", body(24)),
            ),
            ("lease-vendor-token", format!("lico-lease-{}", body(24))),
            (
                "lease-vendor-token",
                format!("credential.lease:{}", body(24)),
            ),
        ];
        for (expected, secret) in cases {
            let redacted = redact_text(&format!("before {secret} after"), "<redacted>");
            assert_eq!(redacted.text, "before <redacted> after", "{expected}");
            assert_eq!(redacted.hits[0].rule, expected);
        }

        let descriptor = format!("leaseDescriptor: \"{}\"", body(24));
        let redacted = redact_text(&descriptor, "<redacted>");
        assert_eq!(redacted.text, "leaseDescriptor: \"<redacted>\"");
        assert_eq!(redacted.hits[0].rule, "lease-assignment");

        // A descriptor value may be a words-joined opaque token without a
        // digit; the key name is the signal.
        let words = "synthetic-lease-descriptor-value";
        let redacted = redact_text(&format!("leaseDescriptor = \"{words}\""), "<redacted>");
        assert_eq!(redacted.text, "leaseDescriptor = \"<redacted>\"");

        let token_value = format!("lease_token = {}", body(24));
        let redacted = redact_text(&token_value, "<redacted>");
        assert_eq!(redacted.text, "lease_token = <redacted>");
        assert_eq!(redacted.hits[0].rule, "lease-assignment");
    }

    #[test]
    fn masks_named_assignments_but_keeps_key_and_context() {
        let key = token("ghp_", 36);
        let line = format!("export GITHUB_TOKEN=\"{key}\"");
        let redacted = redact_text(&line, "<redacted>");
        assert_eq!(redacted.text, "export GITHUB_TOKEN=\"<redacted>\"");
        assert_eq!(redacted.hits[0].rule, "github-token");

        let unknown = body(24);
        let line = format!("OPENAI_API_KEY={unknown}");
        let redacted = redact_text(&line, "<redacted>");
        assert_eq!(redacted.text, "OPENAI_API_KEY=<redacted>");
        assert_eq!(redacted.hits[0].rule, "env-secret-assignment");

        let line = format!("api_key = \"{unknown}\"");
        let redacted = redact_text(&line, "<redacted>");
        assert_eq!(redacted.text, "api_key = \"<redacted>\"");
        assert_eq!(redacted.hits[0].rule, "secret-assignment");
    }

    #[test]
    fn leaves_ordinary_code_and_prose_untouched() {
        let samples = [
            "let api_key = get_api_key();",
            "if api_key.is_empty() { return; }",
            "the quick brown fox jumps over the lazy dog",
            "lease duration is 30 seconds; release it afterwards",
            "Authorization: Bearer token",
            "authorization: bearer authentication",
            "sk-learn",
            "sk-",
            "task-abcdefghijklmnopqrstuvwxyz012345",
            "commit 3f7a9c2b4d6e8f0a1b2c3d4e5f60718293a4b5c6",
            "id 550e8400-e29b-41d4-a716-446655440000",
            "api_key = \"your-api-key-here\"",
            "api_key = \"not-a-real-key\"",
            "api_key = get_api_key()",
            "token = tokenizer(input)",
            "password = \"short\"",
            "console.log(\"release notes summary here\")",
            "the leaseDescriptor field is documented below",
            "BEGIN PRIVATE KEY is mentioned in this sentence",
        ];
        for sample in samples {
            let redacted = redact_text(sample, "<redacted>");
            assert!(
                redacted.is_empty(),
                "false positive on {sample:?}: {redacted:?}"
            );
            assert_eq!(redacted.text, sample);
        }
    }

    #[test]
    fn boundary_cases_keep_delimiters_and_reject_embedded_prefixes() {
        let secret = token("sk-", 40);
        let github = token("ghp_", 36);
        for (input, expected) in [
            (format!("({secret})"), "(<redacted>)".to_string()),
            (format!("\"{secret}\""), "\"<redacted>\"".to_string()),
            (format!("key={secret};"), "key=<redacted>;".to_string()),
            (format!("x{secret}"), format!("x{secret}")),
            (format!("x{github}"), format!("x{github}")),
        ] {
            let redacted = redact_text(&input, "<redacted>");
            assert_eq!(redacted.text, expected, "input {input:?}");
        }

        let bearer = token("opaque.", 24);
        let redacted = redact_text(&format!("Bearer {bearer}, then continue"), "<redacted>");
        assert_eq!(redacted.text, "Bearer <redacted>, then continue");
    }

    #[test]
    fn masks_multiple_spans_and_uses_the_custom_marker() {
        let first = token("ghp_", 36);
        let second = token("sk-", 40);
        let text = format!("one {first} two {second} three");
        let redacted = redact_text(&text, "[scrubbed]");
        assert_eq!(redacted.text, "one [scrubbed] two [scrubbed] three");
        assert_eq!(redacted.hits.len(), 2);
        assert_eq!(redacted.hits[0].start, 4);
        assert_eq!(redacted.hits[1].start, 49);
    }

    #[test]
    fn redact_line_walks_every_string_field_and_preserves_ordinary_ones() {
        let secret = token("ghp_", 36);
        let line = json!({
            "type": "response_item",
            "payload": {
                "role": "user",
                "content": [
                    {"type": "input_text", "text": format!("deploy with {secret} now")}
                ],
                "headers": {"authorization": format!("Bearer {}", token("opaque.", 24))},
                "env": {"OPENAI_API_KEY": token("sk-proj-", 40)},
                "command": "cargo test --workspace",
                "count": 3,
                "ok": true
            }
        });
        let redacted = redact_line(&line, "<redacted>").expect("credential found");
        assert_eq!(
            redacted["payload"]["content"][0]["text"],
            "deploy with <redacted> now"
        );
        assert_eq!(
            redacted["payload"]["headers"]["authorization"],
            "Bearer <redacted>"
        );
        assert_eq!(redacted["payload"]["env"]["OPENAI_API_KEY"], "<redacted>");
        assert_eq!(redacted["payload"]["command"], "cargo test --workspace");
        assert_eq!(redacted["payload"]["count"], 3);
        assert_eq!(redacted["payload"]["ok"], true);
        assert_eq!(redacted["type"], "response_item");
    }

    #[test]
    fn redact_line_masks_a_structured_lease_descriptor_whole() {
        let line = json!({
            "type": "approval",
            "data": {
                "leaseDescriptor": {
                    "id": "opaque-id",
                    "holder": "runtime",
                    "material": ["not", "credential-shaped"]
                },
                "lease": {"epoch": "11111111-1111-4111-8111-111111111111"},
                "note": "leaseDescriptor is masked as a container"
            }
        });
        let redacted = redact_line(&line, "<redacted>").expect("descriptor masked");
        assert_eq!(redacted["data"]["leaseDescriptor"], "<redacted>");
        assert_eq!(redacted["data"]["lease"], "<redacted>");
        assert_eq!(
            redacted["data"]["note"],
            "leaseDescriptor is masked as a container"
        );
    }

    #[test]
    fn redact_line_reports_no_match_for_clean_lines() {
        assert!(redact_line(
            &json!({"type": "session", "id": "s1", "cwd": "/synthetic/project"}),
            "<redacted>"
        )
        .is_none());
    }
}
