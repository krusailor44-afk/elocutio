use serde::Serialize;

use crate::config::Config;

const GITHUB_NEW_ISSUE_BASE: &str = "https://github.com/pri-te-sh/elocutio/issues/new";
const MAX_DIAGNOSTICS_CHARS: usize = 1_800;
const MAX_GITHUB_URL_LEN: usize = 7_500;
const MAX_RECENT_LOG_ENTRIES: usize = 8;

/// Payload returned to the UI for submitting or copying a GitHub feedback issue.
#[derive(Debug, Clone, Serialize)]
pub struct FeedbackIssuePayload {
    pub url: String,
    pub title: String,
    pub markdown_body: String,
}

/// Collects a redacted diagnostic summary from app configuration and recent
/// metadata-only network log entries. Never includes API keys, tokens,
/// user dictionary words, or user document text.
pub fn collect_redacted_diagnostics(config: &Config) -> String {
    let enabled_apps = config.integrations.iter().filter(|i| i.enabled).count();
    let total_apps = config.integrations.len();

    let mut lines = vec![
        format!("app_version: {}", env!("CARGO_PKG_VERSION")),
        format!("os: {} ({})", std::env::consts::OS, std::env::consts::ARCH),
        format!("dialect: {:?}", config.dialect),
        format!(
            "ai_auto_analyze: {} (provider={:?})",
            config.auto_analyze, config.provider_kind
        ),
        format!("learn_from_edits: {}", config.learn_from_edits),
        format!(
            "overlay_service_enabled: {}",
            config.highlighter_service_enabled
        ),
        format!(
            "auto_enable_new_apps: {} (apps={enabled_apps}/{total_apps})",
            config.auto_enable_new_apps
        ),
    ];

    if let Ok(entries) = crate::network_log::read()
        && !entries.is_empty()
    {
        lines.push("recent_network_metadata:".to_string());
        let start = entries.len().saturating_sub(MAX_RECENT_LOG_ENTRIES);
        for entry in &entries[start..] {
            let status_str = entry
                .status
                .map_or_else(|| "-".to_string(), |s| s.to_string());
            let err_str = entry
                .error
                .as_deref()
                .map(scrub_sensitive_tokens)
                .unwrap_or_default();
            if err_str.is_empty() {
                lines.push(format!(
                    "  - at={} host={} kind={} ok={} status={}",
                    entry.at,
                    entry.host,
                    entry.kind.label(),
                    entry.ok,
                    status_str
                ));
            } else {
                lines.push(format!(
                    "  - at={} host={} kind={} ok={} status={} err={}",
                    entry.at,
                    entry.host,
                    entry.kind.label(),
                    entry.ok,
                    status_str,
                    truncate_chars(&err_str, 120)
                ));
            }
        }
    }

    truncate_chars(&lines.join("\n"), MAX_DIAGNOSTICS_CHARS)
}

/// Builds a pre-filled `https://github.com/pri-te-sh/elocutio/issues/new` URL
/// and formatted Markdown body, capping total URL length to `<= 7,500` chars.
pub fn build_github_feedback_payload(
    kind: &str,
    title: &str,
    description: &str,
    steps: &str,
    diagnostics: Option<&str>,
) -> FeedbackIssuePayload {
    let (prefix, label) = match kind.trim().to_ascii_lowercase().as_str() {
        "bug" => ("[Bug]", Some("bug")),
        "feature" => ("[Feature]", Some("enhancement")),
        "suggestion" => ("[Suggestion Quality]", Some("enhancement")),
        _ => ("[Feedback]", None),
    };

    let clean_title = title.trim();
    let full_title = if clean_title.is_empty() {
        format!("{prefix} User feedback")
    } else if clean_title.starts_with('[') {
        clean_title.to_string()
    } else {
        format!("{prefix} {clean_title}")
    };

    let mut body_parts = Vec::new();
    let desc = description.trim();
    body_parts.push(if desc.is_empty() {
        "### Description\n_No description provided._".to_string()
    } else {
        format!("### Description\n{desc}")
    });

    let clean_steps = steps.trim();
    if !clean_steps.is_empty() {
        body_parts.push(format!("### Steps to Reproduce\n{clean_steps}"));
    }

    let tip = "_Tip: You can paste screenshots directly into this GitHub issue before submitting._";
    let clean_diag = diagnostics.map(str::trim).filter(|d| !d.is_empty());

    let mut markdown_body = if let Some(diag) = clean_diag {
        let diag_prefix = "<details>\n<summary>App Diagnostics (redacted)</summary>\n\n```\n";
        let diag_suffix = "\n```\n\n</details>";
        let mut prefix_parts = body_parts.clone();
        let before_diag = if prefix_parts.is_empty() {
            String::new()
        } else {
            format!("{}\n\n", prefix_parts.join("\n\n"))
        };
        let fixed_wrapper = format!("{before_diag}{diag_prefix}{diag_suffix}\n\n{tip}");
        let header_budget = url_body_budget(&full_title, label);
        let wrapper_encoded_len = percent_encode(&fixed_wrapper).len();
        let diag_budget = header_budget.saturating_sub(wrapper_encoded_len);
        let fitted_diag = fit_text_to_encoded_budget(diag, diag_budget);
        prefix_parts.push(format!("{diag_prefix}{fitted_diag}{diag_suffix}"));
        prefix_parts.push(tip.to_string());
        prefix_parts.join("\n\n")
    } else {
        body_parts.push(tip.to_string());
        body_parts.join("\n\n")
    };

    let header_budget = url_body_budget(&full_title, label);
    if percent_encode(&markdown_body).len() > header_budget {
        markdown_body = fit_text_to_encoded_budget(&markdown_body, header_budget);
    }
    let url = build_github_feedback_url_from_parts(&full_title, label, &markdown_body);

    FeedbackIssuePayload {
        url,
        title: full_title,
        markdown_body,
    }
}

fn url_body_budget(title: &str, label: Option<&str>) -> usize {
    let mut base_params = vec![format!("title={}", percent_encode(title))];
    if let Some(lbl) = label {
        base_params.push(format!("labels={}", percent_encode(lbl)));
    }
    let header = format!("{GITHUB_NEW_ISSUE_BASE}?{}&body=", base_params.join("&"));
    MAX_GITHUB_URL_LEN.saturating_sub(header.len())
}

fn fit_text_to_encoded_budget(text: &str, budget: usize) -> String {
    if percent_encode(text).len() <= budget {
        return text.to_string();
    }
    let notice = "\n\n...(truncated for URL length)";
    let notice_encoded_len = percent_encode(notice).len();
    let target = budget.saturating_sub(notice_encoded_len);

    let mut lo = 0usize;
    let mut hi = text.len();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let mut boundary = mid;
        while boundary > lo && !text.is_char_boundary(boundary) {
            boundary -= 1;
        }
        if boundary == lo {
            break;
        }
        if percent_encode(&text[..boundary]).len() <= target {
            lo = boundary;
        } else {
            hi = boundary - 1;
        }
    }
    let mut truncated = text[..lo].to_string();
    truncated.push_str(notice);
    truncated
}

fn build_github_feedback_url_from_parts(title: &str, label: Option<&str>, body: &str) -> String {
    let mut base_params = vec![format!("title={}", percent_encode(title))];
    if let Some(lbl) = label {
        base_params.push(format!("labels={}", percent_encode(lbl)));
    }
    let header = format!("{GITHUB_NEW_ISSUE_BASE}?{}&body=", base_params.join("&"));
    let budget = MAX_GITHUB_URL_LEN.saturating_sub(header.len());
    let fitted = fit_text_to_encoded_budget(body, budget);
    format!("{header}{}", percent_encode(&fitted))
}

fn scrub_sensitive_tokens(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for word in raw.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        let lower = word.to_ascii_lowercase();
        if lower.starts_with("sk-")
            || lower.starts_with("ghp_")
            || lower.starts_with("gho_")
            || lower.starts_with("github_pat_")
            || lower.starts_with("bearer")
            || lower.contains("api_key=")
            || lower.contains("token=")
        {
            out.push_str("[REDACTED]");
        } else {
            out.push_str(word);
        }
    }
    out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + input.len() / 4);
    for byte in input.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_encoded_github_feedback_url_with_labels_and_diagnostics() {
        let payload = build_github_feedback_payload(
            "bug",
            "Word overlay offset",
            "Underline shifted in Word.",
            "1. Open Word\n2. Type a typo",
            Some("app_version: 0.1.0\nos: windows (x86_64)"),
        );
        let url = payload.url;
        assert!(url.starts_with("https://github.com/pri-te-sh/elocutio/issues/new?"));
        assert!(url.contains("labels=bug"));
        assert!(url.contains("title=%5BBug%5D%20Word%20overlay%20offset"));
        assert!(url.contains("App%20Diagnostics%20%28redacted%29"));
        assert!(url.len() <= MAX_GITHUB_URL_LEN);
    }

    #[test]
    fn caps_long_feedback_urls_below_browser_limit() {
        let huge_desc = "Long line of text with spaces & symbols!\n".repeat(400);
        let url = build_github_feedback_payload("feature", "Add feature", &huge_desc, "", None).url;
        assert!(url.len() <= MAX_GITHUB_URL_LEN);
        assert!(url.contains("labels=enhancement"));
    }

    #[test]
    fn truncating_long_diagnostics_preserves_closing_fence_and_details() {
        let huge_diag = "2026-12-02T00:00:00Z INFO overlay poll ok\n".repeat(400);
        let payload = build_github_feedback_payload(
            "bug",
            "Long log test",
            "Short description.",
            "",
            Some(&huge_diag),
        );
        assert!(payload.url.len() <= MAX_GITHUB_URL_LEN);
        assert!(payload.markdown_body.contains("```\n\n</details>"));
        assert!(payload.url.contains("%3C%2Fdetails%3E"));
    }

    #[test]
    fn diagnostics_exclude_secrets_and_scrub_tokens() {
        let mut config = Config::new();
        config.mutable_dictionary.append_word_str(
            "SuperSecretCustomWord",
            harper_core::DictWordMetadata::default(),
        );
        let diag = collect_redacted_diagnostics(&config);
        assert!(diag.contains("app_version:"));
        assert!(diag.contains("learn_from_edits:"));
        assert!(!diag.contains("SuperSecretCustomWord"));

        let scrubbed = scrub_sensitive_tokens("Auth failed: Bearer sk-abc123456789 token=xyz987");
        assert!(!scrubbed.contains("sk-abc123456789"));
        assert!(!scrubbed.contains("token=xyz987"));
        assert!(scrubbed.contains("[REDACTED]"));
    }
}
