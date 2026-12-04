//! Credential redaction and restoration for configuration surfaces exposed over the API.
//!
//! Owns every transformation that hides secrets before configuration leaves the process
//! and every transformation that puts them back when an operator saves an edited copy:
//!
//! - URL userinfo (`rtsp://user:pass@host` -> `rtsp://*:*@host`) and sensitive query
//!   parameters (`?password=...` / `?api_key=...` -> `=***`) via [`scrub_rtsp_credentials`].
//! - Secret-bearing YAML keys (`password:`, `api_key:`, `token:` ...), including block
//!   scalars, flow mappings and multi-line quoted values, via [`scrub_yaml_credentials`].
//! - Secret-bearing JSON object keys and embedded URLs via [`scrub_json_value`].
//! - The inverse direction, matching masked URLs back to their originals by scheme and
//!   authority, via [`restore_scrubbed_url`] and [`restore_scrubbed_json`].

use std::collections::BTreeMap;
use std::ops::Range;

use serde_json::Value;

pub(crate) fn is_url_scrubbed(s: &str) -> bool {
    s.contains("://*:*@") || s.contains("://*@") || s.contains("=***")
}

pub(crate) fn extract_authority_host(host_port_and_more: &str) -> &str {
    if host_port_and_more.starts_with('[')
        && let Some(bracket_end) = host_port_and_more.find(']')
    {
        return &host_port_and_more[..=bracket_end];
    }
    let end = host_port_and_more
        .find(['/', '?', '#', ':', '\\'])
        .unwrap_or(host_port_and_more.len());
    &host_port_and_more[..end]
}

pub(crate) fn extract_authority_host_port(host_port_and_more: &str) -> &str {
    let end = host_port_and_more
        .find(['/', '?', '#', '\\'])
        .unwrap_or(host_port_and_more.len());
    &host_port_and_more[..end]
}

pub(crate) fn find_userinfo_at_index(after_scheme: &str) -> Option<usize> {
    let slash_end = after_scheme.find('/').unwrap_or(after_scheme.len());
    let pre_slash = &after_scheme[..slash_end];
    if let Some(q_or_h) = pre_slash.find(['?', '#']) {
        let before_qh = &pre_slash[..q_or_h];
        if let Some(at_in_auth) = before_qh.rfind('@') {
            let after_at = &before_qh[at_in_auth + 1..];
            if !after_at.is_empty() && !after_at.contains('=') && !after_at.contains(' ') {
                return Some(at_in_auth);
            }
        }
        let has_userinfo_colon = before_qh
            .split_once(':')
            .is_some_and(|(_, p)| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()));
        if !has_userinfo_colon {
            return None;
        }
    }
    let at_idx = pre_slash.rfind('@')?;
    let after_at = &pre_slash[at_idx + 1..];
    let host_end = after_at
        .find(['\\', '?', '#', ' ', '\t', ')', ']', ',', '"', '\''])
        .unwrap_or(after_at.len());
    let host_port_candidate = &after_at[..host_end];
    if host_port_candidate.is_empty() || host_port_candidate.contains('=') {
        return None;
    }
    Some(at_idx)
}

fn is_sensitive_query_param_key(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        "password"
            | "pass"
            | "passwd"
            | "pwd"
            | "token"
            | "access_token"
            | "auth_token"
            | "id_token"
            | "refresh_token"
            | "session_token"
            | "api_key"
            | "apikey"
            | "api-key"
            | "x-api-key"
            | "secret"
            | "client_secret"
            | "webhook_secret"
            | "jwt_secret"
            | "auth"
            | "key"
            | "sig"
            | "signature"
    )
}

fn scrub_url_query_params(url_after_authority: &str) -> String {
    let Some(q_idx) = url_after_authority.find('?') else {
        return url_after_authority.to_string();
    };
    let prefix = &url_after_authority[..q_idx + 1];
    let after_q = &url_after_authority[q_idx + 1..];
    let (query_part, frag_part) = match after_q.find('#') {
        Some(h_idx) => (&after_q[..h_idx], &after_q[h_idx..]),
        None => (after_q, ""),
    };
    let mut scrubbed_pairs = Vec::new();
    for pair in query_part.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if is_sensitive_query_param_key(k) && !v.is_empty() && v != "***" && v != "*" {
                scrubbed_pairs.push(format!("{k}=***"));
            } else if v.contains("://") {
                scrubbed_pairs.push(format!("{k}={}", scrub_single_url_credentials(v)));
            } else {
                scrubbed_pairs.push(pair.to_string());
            }
        } else {
            scrubbed_pairs.push(pair.to_string());
        }
    }
    format!("{prefix}{}{frag_part}", scrubbed_pairs.join("&"))
}

const MAX_URL_RESTORE_DEPTH: usize = 2;

fn extract_query_params_into<'a>(after_scheme: &'a str, out: &mut BTreeMap<String, &'a str>) {
    if let Some(orig_q_idx) = after_scheme.find('?') {
        let orig_after_q = &after_scheme[orig_q_idx + 1..];
        let orig_query = orig_after_q.split('#').next().unwrap_or(orig_after_q);
        for pair in orig_query.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && !v.is_empty()
                && v != "***"
                && v != "*"
            {
                out.entry(k.to_ascii_lowercase()).or_insert(v);
            }
        }
    }
}

fn restore_url_query_params_with_depth(
    scrubbed_rest: &str,
    orig_params: &BTreeMap<String, &str>,
    depth: usize,
) -> String {
    if !is_url_scrubbed(scrubbed_rest) {
        return scrubbed_rest.to_string();
    }
    let Some(q_idx) = scrubbed_rest.find('?') else {
        return scrubbed_rest.to_string();
    };

    let prefix = &scrubbed_rest[..q_idx + 1];
    let after_q = &scrubbed_rest[q_idx + 1..];
    let (query_part, frag_part) = match after_q.find('#') {
        Some(h_idx) => (&after_q[..h_idx], &after_q[h_idx..]),
        None => (after_q, ""),
    };
    let mut restored_pairs = Vec::new();
    for pair in query_part.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if v == "***" {
                if let Some(orig_v) = orig_params.get(&k.to_ascii_lowercase())
                    && *orig_v != "***"
                {
                    restored_pairs.push(format!("{k}={orig_v}"));
                } else {
                    restored_pairs.push(pair.to_string());
                }
            } else if depth < MAX_URL_RESTORE_DEPTH && is_url_scrubbed(v) {
                // Nested URLs are only restored from the same parameter of an original whose
                // outer authority already matched. Offering every original here would let an
                // operator graft another camera's credentials onto an arbitrary outer host
                // (`http://attacker/x?src=rtsp://*:*@camera/main`).
                let nested_candidates: Vec<String> = orig_params
                    .get(&k.to_ascii_lowercase())
                    .map(|orig_v| vec![(*orig_v).to_string()])
                    .unwrap_or_default();
                let restored_v = restore_scrubbed_url_with_depth(v, &nested_candidates, depth + 1);
                restored_pairs.push(format!("{k}={restored_v}"));
            } else {
                restored_pairs.push(pair.to_string());
            }
        } else {
            restored_pairs.push(pair.to_string());
        }
    }
    format!("{prefix}{}{frag_part}", restored_pairs.join("&"))
}

/// Restores credentials into a scrubbed RTSP/HTTP URL (`rtsp://*:*@host/path` or `?password=***`) if a matching original exists.
pub fn restore_scrubbed_url(input: &str, originals: &[String]) -> String {
    restore_scrubbed_url_with_depth(input, originals, 0)
}

fn restore_scrubbed_url_with_depth(input: &str, originals: &[String], depth: usize) -> String {
    if depth > MAX_URL_RESTORE_DEPTH || !is_url_scrubbed(input) {
        return input.to_string();
    }
    // 1. Exact scrubbed match
    for orig in originals {
        if scrub_rtsp_credentials(orig) == input {
            return orig.clone();
        }
    }
    // 2. Match by scheme + host:port (falling back to host) if path or query was edited.
    // Resolve the best matching credentials and combined query parameters across tiers 0..4 first,
    // then invoke restore_url_query_params_with_depth at most once per depth level.
    if let Some(scheme_idx) = input.find("://") {
        let input_scheme = &input[..scheme_idx];
        let after_scheme = &input[scheme_idx + 3..];
        if let Some(at_idx) = find_userinfo_at_index(after_scheme) {
            let input_userinfo = &after_scheme[..at_idx];
            let userinfo_is_masked = input_userinfo == "*:*" || input_userinfo == "*";
            let rest = &after_scheme[at_idx + 1..];
            let target_host_port = extract_authority_host_port(rest);
            let target_host = extract_authority_host(rest);
            let mut best_creds: Option<&str> = if userinfo_is_masked {
                None
            } else {
                Some(input_userinfo)
            };
            let mut orig_params = BTreeMap::new();
            let mut inline_secrets = BTreeMap::new();
            let mut matched_any = false;
            for tier in 0..4 {
                for orig in originals {
                    let Some(orig_scheme_idx) = orig.find("://") else {
                        continue;
                    };
                    let orig_scheme = &orig[..orig_scheme_idx];
                    let orig_after = &orig[orig_scheme_idx + 3..];
                    let Some(orig_at) = find_userinfo_at_index(orig_after) else {
                        continue;
                    };
                    let orig_creds = &orig_after[..orig_at];
                    let orig_host_part = &orig_after[orig_at + 1..];
                    let orig_host_port = extract_authority_host_port(orig_host_part);
                    let orig_host = extract_authority_host(orig_host_part);
                    let scheme_matches = input_scheme.eq_ignore_ascii_case(orig_scheme);
                    let exact_tier = if scheme_matches && orig_host_port == target_host_port {
                        0
                    } else if orig_host_port == target_host_port {
                        1
                    } else if scheme_matches && orig_host == target_host {
                        2
                    } else if orig_host == target_host {
                        3
                    } else {
                        continue;
                    };
                    if exact_tier == tier {
                        matched_any = true;
                        if best_creds.is_none() {
                            best_creds = Some(orig_creds);
                        }
                        extract_query_params_into(orig_after, &mut orig_params);
                        extract_inline_secrets_into(orig, &mut inline_secrets);
                    }
                }
            }
            if matched_any && let Some(effective_creds) = best_creds {
                let restored_rest = restore_url_query_params_with_depth(rest, &orig_params, depth);
                let candidate = restore_inline_key_equals_secrets(
                    &format!(
                        "{}{}@{}",
                        &input[..scheme_idx + 3],
                        effective_creds,
                        restored_rest
                    ),
                    &inline_secrets,
                );
                if candidate != input {
                    return candidate;
                }
            }
        } else if is_url_scrubbed(after_scheme) {
            let target_host_port = extract_authority_host_port(after_scheme);
            let target_host = extract_authority_host(after_scheme);
            let mut orig_params = BTreeMap::new();
            let mut inline_secrets = BTreeMap::new();
            let mut matched_any = false;
            for tier in 0..4 {
                for orig in originals {
                    let Some(orig_scheme_idx) = orig.find("://") else {
                        continue;
                    };
                    let orig_scheme = &orig[..orig_scheme_idx];
                    let orig_after = &orig[orig_scheme_idx + 3..];
                    let orig_host_part = match find_userinfo_at_index(orig_after) {
                        Some(orig_at) => &orig_after[orig_at + 1..],
                        None => orig_after,
                    };
                    let orig_host_port = extract_authority_host_port(orig_host_part);
                    let orig_host = extract_authority_host(orig_host_part);
                    let scheme_matches = input_scheme.eq_ignore_ascii_case(orig_scheme);
                    let exact_tier = if scheme_matches && orig_host_port == target_host_port {
                        0
                    } else if orig_host_port == target_host_port {
                        1
                    } else if scheme_matches && orig_host == target_host {
                        2
                    } else if orig_host == target_host {
                        3
                    } else {
                        continue;
                    };
                    if exact_tier == tier {
                        matched_any = true;
                        extract_query_params_into(orig_after, &mut orig_params);
                        extract_inline_secrets_into(orig, &mut inline_secrets);
                    }
                }
            }
            if matched_any {
                let restored_after =
                    restore_url_query_params_with_depth(after_scheme, &orig_params, depth);
                let candidate = restore_inline_key_equals_secrets(
                    &format!("{}{}", &input[..scheme_idx + 3], restored_after),
                    &inline_secrets,
                );
                if candidate != input {
                    return candidate;
                }
            }
        }
    }
    input.to_string()
}

pub fn restore_scrubbed_json(val: &Value, originals: &[String]) -> Value {
    match val {
        Value::String(s) => Value::String(restore_scrubbed_url(s, originals)),
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|v| restore_scrubbed_json(v, originals))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(k.clone(), restore_scrubbed_json(v, originals));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn scrub_single_url_credentials(input: &str) -> String {
    let Some(scheme_idx) = input.find("://") else {
        return input.to_string();
    };
    let after_scheme = &input[scheme_idx + 3..];
    if let Some(at_idx) = find_userinfo_at_index(after_scheme) {
        let userinfo = &after_scheme[..at_idx];
        let rest_scrubbed = scrub_url_query_params(&after_scheme[at_idx + 1..]);
        if userinfo.contains(':') {
            format!("{}*:*@{}", &input[..scheme_idx + 3], rest_scrubbed)
        } else {
            format!("{}*@{}", &input[..scheme_idx + 3], rest_scrubbed)
        }
    } else {
        format!(
            "{}{}",
            &input[..scheme_idx + 3],
            scrub_url_query_params(after_scheme)
        )
    }
}

fn scrub_all_urls_in_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut cursor = 0usize;
    let bytes = raw.as_bytes();
    while let Some(rel_idx) = raw[cursor..].find("://") {
        let scheme_sep = cursor + rel_idx;
        let mut scheme_start = scheme_sep;
        while scheme_start > cursor {
            let b = bytes[scheme_start - 1];
            if b.is_ascii_alphanumeric() || b == b'+' || b == b'-' || b == b'.' {
                scheme_start -= 1;
            } else {
                break;
            }
        }
        if scheme_start == scheme_sep {
            out.push_str(&raw[cursor..scheme_sep + 3]);
            cursor = scheme_sep + 3;
            continue;
        }
        out.push_str(&raw[cursor..scheme_start]);
        let quote_char = if scheme_start > 0 && matches!(bytes[scheme_start - 1], b'"' | b'\'') {
            Some(bytes[scheme_start - 1] as char)
        } else {
            None
        };
        let after_sep = scheme_sep + 3;
        let line_end = raw[after_sep..]
            .find(['\r', '\n'])
            .map_or(raw.len(), |i| after_sep + i);
        let ws_or_line_end = raw[after_sep..line_end]
            .find(char::is_whitespace)
            .map_or(line_end, |i| after_sep + i);
        let slash_in_token = raw[after_sep..ws_or_line_end]
            .find('/')
            .map_or(ws_or_line_end, |i| after_sep + i);
        let last_at_before_slash = raw[after_sep..slash_in_token]
            .rfind('@')
            .map(|i| after_sep + i);

        let mut url_end = after_sep;
        let slash_pos = raw[after_sep..ws_or_line_end]
            .find('/')
            .unwrap_or(usize::MAX);
        let mut in_ipv6_brackets = false;
        let mut prev_was_ws = false;
        let mut skip_next_quote = false;
        for (offset, ch) in raw[after_sep..].char_indices() {
            let abs_pos = after_sep + offset;
            if ch == '\r' || ch == '\n' {
                break;
            }
            if let Some(q) = quote_char {
                if skip_next_quote {
                    skip_next_quote = false;
                    url_end = abs_pos + ch.len_utf8();
                    continue;
                }
                if q == '"' && ch == '\\' {
                    skip_next_quote = true;
                    url_end = abs_pos + ch.len_utf8();
                    continue;
                }
                if q == '\'' && ch == '\'' && raw[abs_pos + 1..].starts_with('\'') {
                    skip_next_quote = true;
                    url_end = abs_pos + ch.len_utf8();
                    continue;
                }
                if ch == q {
                    break;
                }
                url_end = abs_pos + ch.len_utf8();
                continue;
            }
            if last_at_before_slash.is_some_and(|at_pos| abs_pos < at_pos) {
                if ch.is_whitespace() {
                    break;
                }
                url_end = abs_pos + ch.len_utf8();
                continue;
            }
            if ch == '[' && offset < slash_pos {
                in_ipv6_brackets = true;
                url_end = abs_pos + ch.len_utf8();
                prev_was_ws = false;
                continue;
            }
            if in_ipv6_brackets && ch == ']' {
                in_ipv6_brackets = false;
                url_end = abs_pos + ch.len_utf8();
                prev_was_ws = false;
                continue;
            }
            if ch.is_whitespace()
                || matches!(ch, '"' | '\'' | ',' | ']' | ')')
                || (ch == '#' && prev_was_ws)
            {
                break;
            }
            prev_was_ws = ch.is_whitespace();
            url_end = abs_pos + ch.len_utf8();
        }
        let url_token = &raw[scheme_start..url_end];
        out.push_str(&scrub_single_url_credentials(url_token));
        cursor = url_end;
    }
    out.push_str(&raw[cursor..]);
    out
}

/// Scrubs `user:password@` and sensitive query parameter credentials from RTSP/HTTP URLs before returning them in API responses.
pub fn scrub_rtsp_credentials(input: &str) -> String {
    if !input.contains("://") {
        if input.contains('=') {
            return scrub_inline_key_equals_secrets(input);
        }
        return input.to_string();
    }
    if !input.chars().any(char::is_whitespace) && input.matches("://").count() == 1 {
        return scrub_single_url_credentials(input);
    }
    // Free text (go2rtc `exec:` commands, camera notes) can mix URLs with standalone
    // `token=...` / `password=...` arguments that sit outside any URL query string.
    let urls_scrubbed = scrub_all_urls_in_text(input);
    if urls_scrubbed.contains('=') {
        scrub_inline_key_equals_secrets(&urls_scrubbed)
    } else {
        urls_scrubbed
    }
}

fn is_sensitive_yaml_key_name(key: &str) -> bool {
    matches!(
        key.trim()
            .trim_matches('"')
            .trim_matches('\'')
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "password"
            | "cloud_password"
            | "pass"
            | "passwd"
            | "pwd"
            | "api_key"
            | "apikey"
            | "secret"
            | "client_secret"
            | "token"
            | "access_token"
            | "auth_token"
            | "id_token"
            | "refresh_token"
            | "webhook_secret"
            | "jwt_secret"
    )
}

fn strip_yaml_inline_comment(val: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut prev_ws = true;
    for (idx, ch) in val.char_indices() {
        if escaped {
            escaped = false;
            prev_ws = false;
            continue;
        }
        if in_double && ch == '\\' {
            escaped = true;
            prev_ws = false;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            prev_ws = false;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            prev_ws = false;
            continue;
        }
        if !in_single && !in_double && ch == '#' && prev_ws {
            return val[..idx].trim_end();
        }
        prev_ws = ch.is_whitespace();
    }
    val.trim()
}

fn has_unclosed_yaml_quote(val_no_comment: &str) -> Option<char> {
    let first = val_no_comment.chars().next()?;
    if first != '"' && first != '\'' {
        return None;
    }
    let mut escaped = false;
    let mut skip_single = false;
    let mut closed = false;
    let rest = &val_no_comment[first.len_utf8()..];
    for (idx, ch) in rest.char_indices() {
        if closed {
            break;
        }
        if first == '"' {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == '"' {
                closed = true;
            }
        } else {
            if skip_single {
                skip_single = false;
                continue;
            }
            if ch == '\'' {
                if rest[idx + 1..].starts_with('\'') {
                    skip_single = true;
                } else {
                    closed = true;
                }
            }
        }
    }
    if closed { None } else { Some(first) }
}

fn closes_yaml_quote(line_body: &str, quote: char) -> bool {
    let mut escaped = false;
    let mut skip_single = false;
    for (idx, ch) in line_body.char_indices() {
        if quote == '"' {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == '"' {
                return true;
            }
        } else {
            if skip_single {
                skip_single = false;
                continue;
            }
            if ch == '\'' {
                if line_body[idx + 1..].starts_with('\'') {
                    skip_single = true;
                } else {
                    return true;
                }
            }
        }
    }
    false
}

fn is_yaml_block_scalar_header(val_part: &str) -> bool {
    let mut rest = strip_yaml_inline_comment(val_part);
    loop {
        let trimmed = rest.trim_start();
        if let Some(after_tag_or_anchor) = trimmed.strip_prefix(['!', '&']) {
            let token_end = after_tag_or_anchor
                .find(char::is_whitespace)
                .unwrap_or(after_tag_or_anchor.len());
            rest = &after_tag_or_anchor[token_end..];
        } else {
            rest = trimmed;
            break;
        }
    }
    let Some(first) = rest.chars().next() else {
        return false;
    };
    if first != '|' && first != '>' {
        return false;
    }
    rest[1..]
        .chars()
        .all(|c| c == '-' || c == '+' || c.is_ascii_digit())
}

/// Scrubs credentials from all RTSP/HTTP URLs and `password:` / `api_key:` / secret fields embedded in a raw YAML configuration string.
pub fn scrub_yaml_credentials(raw_yaml: &str) -> String {
    let out = scrub_all_urls_in_text(raw_yaml);

    let mut scrubbed_lines = String::with_capacity(out.len());
    let mut in_multiline_secret_indent: Option<(usize, bool)> = None;
    let mut in_unclosed_secret_quote: Option<char> = None;
    let mut pending_flow_secret_scalar = false;
    for chunk in out.split_inclusive('\n') {
        let (line_body, newline) = if let Some(stripped) = chunk.strip_suffix("\r\n") {
            (stripped, "\r\n")
        } else if let Some(stripped) = chunk.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (chunk, "")
        };
        let trimmed_start = line_body.trim_start();
        let indent = line_body.len() - trimmed_start.len();

        if let Some(q) = in_unclosed_secret_quote {
            if closes_yaml_quote(line_body, q) {
                in_unclosed_secret_quote = None;
            }
            continue;
        }

        if pending_flow_secret_scalar {
            if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
                scrubbed_lines.push_str(chunk);
                continue;
            }
            pending_flow_secret_scalar = false;
            let val_end_rel = find_flow_value_end(trimmed_start);
            let raw_val = strip_yaml_inline_comment(&trimmed_start[..val_end_rel]);
            let unquoted = raw_val.trim_matches('"').trim_matches('\'').trim();
            let is_new_key = raw_val.contains(':')
                && !trimmed_start.starts_with('"')
                && !trimmed_start.starts_with('\'');
            if !is_new_key
                && !unquoted.is_empty()
                && !unquoted.eq_ignore_ascii_case("null")
                && unquoted != "~"
                && unquoted != "***"
                && !unquoted.starts_with('#')
            {
                in_unclosed_secret_quote = has_unclosed_yaml_quote(raw_val);
                let (rest_scrubbed, trailing_pending) =
                    scrub_inline_yaml_secret_keys_with_state(&trimmed_start[val_end_rel..]);
                pending_flow_secret_scalar = trailing_pending;
                scrubbed_lines.push_str(&line_body[..indent]);
                scrubbed_lines.push_str("\"***\"");
                scrubbed_lines.push_str(&rest_scrubbed);
                scrubbed_lines.push_str(newline);
                continue;
            }
        }

        if let Some((base_indent, ref mut mask_emitted)) = in_multiline_secret_indent {
            if trimmed_start.is_empty() {
                if !*mask_emitted {
                    scrubbed_lines.push_str(chunk);
                }
                continue;
            }
            if indent > base_indent {
                if !*mask_emitted {
                    let leading_ws = &line_body[..indent];
                    let val_end_rel = find_flow_value_end(trimmed_start);
                    let raw_val = strip_yaml_inline_comment(&trimmed_start[..val_end_rel]);
                    in_unclosed_secret_quote = has_unclosed_yaml_quote(raw_val);
                    let (rest_scrubbed, trailing_pending) =
                        scrub_inline_yaml_secret_keys_with_state(&trimmed_start[val_end_rel..]);
                    pending_flow_secret_scalar = trailing_pending;
                    scrubbed_lines.push_str(leading_ws);
                    scrubbed_lines.push_str("\"***\"");
                    scrubbed_lines.push_str(&rest_scrubbed);
                    scrubbed_lines.push_str(newline);
                    *mask_emitted = true;
                }
                continue;
            }
            if !*mask_emitted
                && indent == base_indent
                && (trimmed_start.starts_with('"') || trimmed_start.starts_with('\''))
            {
                let val_end_rel = find_flow_value_end(trimmed_start);
                let after_val = trimmed_start[val_end_rel..].trim_start();
                if !after_val.starts_with(':') {
                    let leading_ws = &line_body[..indent];
                    let raw_val = strip_yaml_inline_comment(&trimmed_start[..val_end_rel]);
                    in_unclosed_secret_quote = has_unclosed_yaml_quote(raw_val);
                    let (rest_scrubbed, trailing_pending) =
                        scrub_inline_yaml_secret_keys_with_state(&trimmed_start[val_end_rel..]);
                    pending_flow_secret_scalar = trailing_pending;
                    scrubbed_lines.push_str(leading_ws);
                    scrubbed_lines.push_str("\"***\"");
                    scrubbed_lines.push_str(&rest_scrubbed);
                    scrubbed_lines.push_str(newline);
                    in_multiline_secret_indent = None;
                    continue;
                }
            }
            if trimmed_start.starts_with('#') {
                scrubbed_lines.push_str(chunk);
                continue;
            }
            in_multiline_secret_indent = None;
        }

        if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
            scrubbed_lines.push_str(chunk);
            continue;
        }

        let after_list_marker = if let Some(rest) = trimmed_start.strip_prefix('-')
            && rest.starts_with(char::is_whitespace)
        {
            rest.trim_start()
        } else {
            trimmed_start
        };
        let prefix_len = line_body.len() - after_list_marker.len();
        let leading_prefix = &line_body[..prefix_len];

        let mut replaced = false;
        if !after_list_marker.starts_with('{')
            && let Some((raw_k, after_colon)) = after_list_marker.split_once(':')
            && is_sensitive_yaml_key_name(raw_k)
        {
            let canonical_key = format!("{}:", raw_k.trim_end());
            let val_part = after_colon.trim();
            let val_no_comment = strip_yaml_inline_comment(val_part);
            if is_yaml_block_scalar_header(val_part) {
                in_multiline_secret_indent = Some((indent, true));
                scrubbed_lines.push_str(leading_prefix);
                scrubbed_lines.push_str(&canonical_key);
                scrubbed_lines.push_str(" \"***\"");
                scrubbed_lines.push_str(newline);
                replaced = true;
            } else if val_no_comment.is_empty() {
                // Value may be on the next indented line as a multiline plain scalar
                in_multiline_secret_indent = Some((indent, false));
                scrubbed_lines.push_str(line_body);
                scrubbed_lines.push_str(newline);
                replaced = true;
            } else {
                in_unclosed_secret_quote = has_unclosed_yaml_quote(val_no_comment);
                let unquoted = val_no_comment.trim_matches('"').trim_matches('\'').trim();
                if !unquoted.is_empty()
                    && !unquoted.eq_ignore_ascii_case("null")
                    && unquoted != "~"
                    && !unquoted.starts_with('#')
                {
                    in_multiline_secret_indent = Some((indent, true));
                    scrubbed_lines.push_str(leading_prefix);
                    scrubbed_lines.push_str(&canonical_key);
                    scrubbed_lines.push_str(" \"***\"");
                    scrubbed_lines.push_str(newline);
                    replaced = true;
                }
            }
        }
        if replaced {
            continue;
        }
        let (flow_scrubbed, trailing_pending) = scrub_inline_yaml_secret_keys_with_state(line_body);
        pending_flow_secret_scalar = trailing_pending;
        scrubbed_lines.push_str(&flow_scrubbed);
        scrubbed_lines.push_str(newline);
    }
    scrubbed_lines
}

fn find_flow_value_end(val_trimmed: &str) -> usize {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in val_trimmed.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double && ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if !in_single && !in_double && (ch == ',' || ch == '}') {
            return idx;
        }
    }
    val_trimmed.len()
}

/// Locates every standalone `key=value` pair whose key is sensitive (see
/// [`is_sensitive_query_param_key`]) and returns the key with the byte range of its value.
/// Scrubbing and restoration share this tokenizer so they always agree on what was masked.
fn sensitive_inline_pairs(line: &str) -> Vec<(&str, Range<usize>)> {
    let bytes = line.as_bytes();
    let mut pairs = Vec::new();
    let mut search_from = 0usize;
    while search_from < line.len() {
        let Some(rel_eq) = line[search_from..].find('=') else {
            break;
        };
        let eq_pos = search_from + rel_eq;
        let scan_floor = search_from.max(eq_pos.saturating_sub(64));
        let mut k_start = eq_pos;
        while k_start > scan_floor
            && (bytes[k_start - 1].is_ascii_alphanumeric()
                || bytes[k_start - 1] == b'_'
                || bytes[k_start - 1] == b'-')
        {
            k_start -= 1;
        }
        if k_start == eq_pos
            || (k_start > 0
                && !matches!(
                    bytes[k_start - 1],
                    b'?' | b'&' | b';' | b' ' | b'\t' | b'"' | b'\'' | b',' | b'{' | b'[' | b'('
                ))
        {
            search_from = eq_pos + 1;
            continue;
        }
        let Some(key_name) = line.get(k_start..eq_pos) else {
            search_from = eq_pos + 1;
            continue;
        };
        if !is_sensitive_query_param_key(key_name) {
            search_from = eq_pos + 1;
            continue;
        }
        let val_start = eq_pos + 1;
        let rest = &line[val_start..];
        let val_end = val_start
            + rest
                .find(['&', ';', ' ', '\t', '"', '\'', '#', ',', '}', ']', ')'])
                .unwrap_or(rest.len());
        pairs.push((key_name, val_start..val_end));
        search_from = val_end;
    }
    pairs
}

fn is_masked_or_empty_secret(val: &str) -> bool {
    val.is_empty() || val == "***" || val == "*"
}

fn scrub_inline_key_equals_secrets(line: &str) -> String {
    if !line.contains('=') {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len());
    let mut copy_from = 0usize;
    for (_, range) in sensitive_inline_pairs(line) {
        if !is_masked_or_empty_secret(&line[range.clone()]) {
            out.push_str(&line[copy_from..range.start]);
            out.push_str("***");
            copy_from = range.end;
        }
    }
    if copy_from == 0 {
        return line.to_string();
    }
    out.push_str(&line[copy_from..]);
    out
}

/// Collects the real values of standalone sensitive `key=value` pairs from an original string,
/// keyed by lowercase key. The first occurrence of a key wins, matching query-param restoration.
fn extract_inline_secrets_into<'a>(original: &'a str, out: &mut BTreeMap<String, &'a str>) {
    for (key, range) in sensitive_inline_pairs(original) {
        let val = &original[range];
        if !is_masked_or_empty_secret(val) {
            out.entry(key.to_ascii_lowercase()).or_insert(val);
        }
    }
}

/// Puts real values back into standalone `key=***` pairs (for example `-headers token=***` in a
/// go2rtc `exec:` command) using secrets taken from originals whose authority already matched.
fn restore_inline_key_equals_secrets(scrubbed: &str, secrets: &BTreeMap<String, &str>) -> String {
    if secrets.is_empty() || !scrubbed.contains("=***") {
        return scrubbed.to_string();
    }
    let mut out = String::with_capacity(scrubbed.len());
    let mut copy_from = 0usize;
    for (key, range) in sensitive_inline_pairs(scrubbed) {
        if &scrubbed[range.clone()] == "***"
            && let Some(orig_val) = secrets.get(&key.to_ascii_lowercase())
        {
            out.push_str(&scrubbed[copy_from..range.start]);
            out.push_str(orig_val);
            copy_from = range.end;
        }
    }
    out.push_str(&scrubbed[copy_from..]);
    out
}

fn scrub_inline_yaml_secret_keys_with_state(line: &str) -> (String, bool) {
    if !line.contains(':') && !line.contains('=') {
        return (line.to_string(), false);
    }
    let mut pending_next_line = false;
    let colon_scrubbed = if line.contains(':') {
        let bytes = line.as_bytes();
        let mut out = String::with_capacity(line.len());
        let mut copy_from = 0usize;
        let mut search_from = 0usize;
        while search_from < line.len() {
            let Some(rel_colon) = line[search_from..].find(':') else {
                break;
            };
            let colon_pos = search_from + rel_colon;
            let scan_floor = search_from.max(colon_pos.saturating_sub(64));
            // Walk backwards across optional whitespace and an optional quote + identifier
            let mut k_end = colon_pos;
            while k_end > scan_floor && bytes[k_end - 1].is_ascii_whitespace() {
                k_end -= 1;
            }
            let mut k_start = k_end;
            if k_start > scan_floor && (bytes[k_start - 1] == b'"' || bytes[k_start - 1] == b'\'') {
                let q = bytes[k_start - 1];
                k_start -= 1;
                while k_start > scan_floor && bytes[k_start - 1] != q {
                    k_start -= 1;
                }
                if k_start > scan_floor && bytes[k_start - 1] == q {
                    k_start -= 1;
                } else {
                    search_from = colon_pos + 1;
                    continue;
                }
            } else {
                while k_start > scan_floor
                    && (bytes[k_start - 1].is_ascii_alphanumeric()
                        || bytes[k_start - 1] == b'_'
                        || bytes[k_start - 1] == b'-')
                {
                    k_start -= 1;
                }
            }
            if k_start > 0 {
                let prev = if k_start == copy_from {
                    b'"'
                } else {
                    bytes[k_start - 1]
                };
                if prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'-' || prev == b':' {
                    search_from = colon_pos + 1;
                    continue;
                }
            }
            let Some(candidate_key) = line.get(k_start..k_end) else {
                search_from = colon_pos + 1;
                continue;
            };
            if !is_sensitive_yaml_key_name(candidate_key) {
                search_from = colon_pos + 1;
                continue;
            }
            let val_start = colon_pos + 1;
            let rest = &line[val_start..];
            let ws_len = rest.len() - rest.trim_start().len();
            let val_trimmed = &rest[ws_len..];
            let val_end_rel = find_flow_value_end(val_trimmed);
            let replace_end = val_start + ws_len + val_end_rel;
            let raw_val = strip_yaml_inline_comment(&val_trimmed[..val_end_rel]);
            let unquoted = raw_val.trim_matches('"').trim_matches('\'').trim();
            if unquoted.is_empty() && val_trimmed[val_end_rel..].trim().is_empty() {
                pending_next_line = true;
            } else if !unquoted.is_empty()
                && !unquoted.eq_ignore_ascii_case("null")
                && unquoted != "~"
                && unquoted != "***"
                && !unquoted.starts_with('#')
            {
                out.push_str(&line[copy_from..val_start]);
                out.push_str(" \"***\"");
                copy_from = replace_end;
            }
            search_from = replace_end;
        }
        if copy_from == 0 {
            line.to_string()
        } else {
            out.push_str(&line[copy_from..]);
            out
        }
    } else {
        line.to_string()
    };
    let final_str = if colon_scrubbed.contains('=') {
        scrub_inline_key_equals_secrets(&colon_scrubbed)
    } else {
        colon_scrubbed
    };
    (final_str, pending_next_line)
}

fn is_sensitive_json_key(key: &str) -> bool {
    is_sensitive_yaml_key_name(key)
}

/// Recursively scrubs credentials from any URL strings and sensitive secret fields inside a JSON `Value`.
pub fn scrub_json_value(val: &Value) -> Value {
    match val {
        Value::String(s) => Value::String(scrub_rtsp_credentials(s)),
        Value::Array(arr) => Value::Array(arr.iter().map(scrub_json_value).collect()),
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                let scrubbed_key = scrub_rtsp_credentials(k);
                let scrubbed_val = if is_sensitive_json_key(k) {
                    mask_sensitive_json_value(v)
                } else {
                    scrub_json_value(v)
                };
                out.insert(scrubbed_key, scrubbed_val);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Masks the value stored under a secret-bearing key. Non-empty strings and numbers (numeric
/// PINs/passwords) collapse to `"***"`, and arrays and nested objects mask every leaf, so
/// `{"password": {"value": "x"}}` cannot leak through an unremarkable inner key.
fn mask_sensitive_json_value(val: &Value) -> Value {
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("null")
                || trimmed == "***"
                || trimmed == "*"
            {
                val.clone()
            } else {
                Value::String("***".to_string())
            }
        }
        Value::Number(_) => Value::String("***".to_string()),
        Value::Array(arr) => Value::Array(arr.iter().map(mask_sensitive_json_value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (scrub_rtsp_credentials(k), mask_sensitive_json_value(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;
    use crate::NinjaConfig;

    /// Every distinctive secret used by the fixtures below; none may survive any scrub.
    const SECRETS: [&str; 14] = [
        "rtspS3cretPw",
        "p%40ss%3Aword",
        "httpS3cretPw",
        "apiK3yValue",
        "apiK3yHeader",
        "tok3nValue",
        "s1gnatureValue",
        "nestedRtspPw",
        "onvifS3cretPw",
        "mqttS3cretPw",
        "flowS3cretPw",
        "blockS3cretLine",
        "execTok3n",
        "424242",
    ];

    fn assert_no_secret(haystack: &str) {
        for secret in SECRETS {
            assert!(
                !haystack.contains(secret),
                "secret {secret:?} leaked in:\n{haystack}"
            );
        }
    }

    /// `(original, expected scrubbed form)` pairs covering RTSP userinfo, ONVIF device URLs,
    /// HTTP snapshot query passwords and API-key query parameters.
    fn credential_url_cases() -> Vec<(&'static str, &'static str)> {
        vec![
            (
                "rtsp://admin:rtspS3cretPw@192.0.2.10:554/cam/realmonitor?channel=1&subtype=0",
                "rtsp://*:*@192.0.2.10:554/cam/realmonitor?channel=1&subtype=0",
            ),
            ("rtsp://viewer@192.0.2.11/live", "rtsp://*@192.0.2.11/live"),
            (
                "rtsps://admin:p%40ss%3Aword@[2001:db8::7]:322/stream",
                "rtsps://*:*@[2001:db8::7]:322/stream",
            ),
            (
                "http://onvif:onvifS3cretPw@192.0.2.40:8000/onvif/device_service",
                "http://*:*@192.0.2.40:8000/onvif/device_service",
            ),
            (
                "http://192.0.2.20/cgi-bin/snapshot.cgi?user=admin&Password=httpS3cretPw&channel=1#frag",
                "http://192.0.2.20/cgi-bin/snapshot.cgi?user=admin&Password=***&channel=1#frag",
            ),
            (
                "https://api.example.invalid/v1/events?api_key=apiK3yValue&x-api-key=apiK3yHeader&limit=5",
                "https://api.example.invalid/v1/events?api_key=***&x-api-key=***&limit=5",
            ),
            (
                "http://192.0.2.21/stream?token=tok3nValue&sig=s1gnatureValue",
                "http://192.0.2.21/stream?token=***&sig=***",
            ),
            (
                "http://127.0.0.1:1984/api/stream.mp4?src=rtsp://admin:nestedRtspPw@192.0.2.30/main",
                "http://127.0.0.1:1984/api/stream.mp4?src=rtsp://*:*@192.0.2.30/main",
            ),
            (
                "ffmpeg:rtsp://admin:rtspS3cretPw@192.0.2.12/main#video=copy#audio=aac",
                "ffmpeg:rtsp://*:*@192.0.2.12/main#video=copy#audio=aac",
            ),
        ]
    }

    #[test]
    fn scrubs_rtsp_onvif_and_api_key_credentials_from_urls() {
        for (original, expected) in credential_url_cases() {
            let scrubbed = scrub_rtsp_credentials(original);
            assert_eq!(scrubbed, expected, "scrubbing {original}");
            assert_no_secret(&scrubbed);
        }
    }

    #[test]
    fn leaves_credential_free_values_untouched() {
        for clean in [
            "rtsp://192.0.2.12:554/no-credentials",
            "http://192.0.2.20/snapshot.jpg?channel=1&subtype=0",
            "plain note without secrets",
            "mode=1 quality=high",
            "rtsp://*:*@192.0.2.10:554/already-masked",
            "http://192.0.2.21/stream?token=***",
        ] {
            assert_eq!(scrub_rtsp_credentials(clean), clean);
        }
    }

    #[test]
    fn scrubbing_is_idempotent() {
        let mut corpus: Vec<&str> = credential_url_cases().iter().map(|(o, _)| *o).collect();
        corpus.push("token=tok3nValue mode=1");
        corpus.push("see rtsp://a:rtspS3cretPw@192.0.2.10/x and api_key=apiK3yValue");
        for input in corpus {
            let once = scrub_rtsp_credentials(input);
            assert_eq!(scrub_rtsp_credentials(&once), once, "re-scrubbing {input}");
        }
    }

    #[test]
    fn scrubs_every_url_and_standalone_secret_in_free_text() {
        let text = "exec:ffmpeg -i rtsp://u1:rtspS3cretPw@192.0.2.51/a -headers token=execTok3n \
                    -f rtsp rtsp://u2:httpS3cretPw@192.0.2.52/b";
        let scrubbed = scrub_rtsp_credentials(text);
        assert_no_secret(&scrubbed);
        assert!(scrubbed.contains("rtsp://*:*@192.0.2.51/a"), "{scrubbed}");
        assert!(scrubbed.contains("rtsp://*:*@192.0.2.52/b"), "{scrubbed}");
        assert!(scrubbed.contains("token=***"), "{scrubbed}");

        assert_eq!(
            scrub_rtsp_credentials("token=tok3nValue mode=1"),
            "token=*** mode=1"
        );
    }

    #[test]
    fn restores_every_scrubbed_url_to_its_original() {
        let originals: Vec<String> = credential_url_cases()
            .iter()
            .map(|(o, _)| (*o).to_string())
            .collect();
        for original in &originals {
            let scrubbed = scrub_rtsp_credentials(original);
            assert_eq!(
                restore_scrubbed_url(&scrubbed, &originals),
                *original,
                "round-trip of {original}"
            );
        }
    }

    #[test]
    fn restores_credentials_after_operator_edits_path_or_query() {
        let originals = vec![
            "rtsp://admin:rtspS3cretPw@192.0.2.10:554/main".to_string(),
            "http://192.0.2.20/snap.cgi?user=admin&password=httpS3cretPw&channel=1".to_string(),
            "http://127.0.0.1:1984/api/stream.mp4?src=rtsp://admin:nestedRtspPw@192.0.2.30/main"
                .to_string(),
        ];
        assert_eq!(
            restore_scrubbed_url("rtsp://*:*@192.0.2.10:554/sub", &originals),
            "rtsp://admin:rtspS3cretPw@192.0.2.10:554/sub"
        );
        assert_eq!(
            restore_scrubbed_url(
                "http://192.0.2.20/snap.cgi?user=admin&password=***&channel=2",
                &originals
            ),
            "http://192.0.2.20/snap.cgi?user=admin&password=httpS3cretPw&channel=2"
        );
        assert_eq!(
            restore_scrubbed_url(
                "http://127.0.0.1:1984/api/frame.jpeg?src=rtsp://*:*@192.0.2.30/main",
                &originals
            ),
            "http://127.0.0.1:1984/api/frame.jpeg?src=rtsp://admin:nestedRtspPw@192.0.2.30/main"
        );
    }

    #[test]
    fn restore_never_grafts_credentials_onto_a_different_host_or_new_credentials() {
        let originals = vec!["rtsp://admin:rtspS3cretPw@192.0.2.10:554/main".to_string()];
        let foreign = "rtsp://*:*@198.51.100.9:554/main";
        assert_eq!(restore_scrubbed_url(foreign, &originals), foreign);

        let operator_typed = "rtsp://newuser:newpass@192.0.2.10:554/main";
        assert_eq!(
            restore_scrubbed_url(operator_typed, &originals),
            operator_typed
        );
    }

    #[test]
    fn nested_restore_never_grafts_credentials_onto_a_foreign_outer_host() {
        // The outer host matches a credential-free original, while the nested camera URL only
        // exists in a different original. Restoring would hand the camera password to the
        // outer host, so the nested URL must stay masked.
        let originals = vec![
            "http://relay.example.invalid/".to_string(),
            "rtsp://admin:rtspS3cretPw@192.0.2.10:554/main".to_string(),
        ];
        let probe = "http://relay.example.invalid/x?src=rtsp://*:*@192.0.2.10:554/main";
        let restored = restore_scrubbed_url(probe, &originals);
        assert_no_secret(&restored);
        assert_eq!(restored, probe);
    }

    #[test]
    fn restores_standalone_secrets_after_operator_edits_free_text() {
        let originals = vec![
            "exec:ffmpeg -i rtsp://u:nestedRtspPw@192.0.2.51/a -headers token=execTok3n"
                .to_string(),
        ];
        let edited_without_userinfo_match =
            "exec:ffmpeg -re -i rtsp://*:*@192.0.2.51/a -headers token=***";
        assert_eq!(
            restore_scrubbed_url(edited_without_userinfo_match, &originals),
            "exec:ffmpeg -re -i rtsp://u:nestedRtspPw@192.0.2.51/a -headers token=execTok3n"
        );

        // A secret from an original on another host is never offered.
        let foreign = "exec:ffmpeg -i rtsp://*:*@198.51.100.9/a -headers token=***";
        assert_eq!(restore_scrubbed_url(foreign, &originals), foreign);
    }

    #[test]
    fn restores_scrubbed_urls_nested_in_json() {
        let original = json!({
            "front": ["rtsp://admin:rtspS3cretPw@192.0.2.10:554/cam/realmonitor?channel=1&subtype=0"],
            "snap": {"url": "http://192.0.2.20/cgi-bin/snapshot.cgi?user=admin&Password=httpS3cretPw&channel=1#frag"},
            "fps": 5
        });
        let scrubbed = scrub_json_value(&original);
        assert_no_secret(&scrubbed.to_string());
        let originals: Vec<String> = credential_url_cases()
            .iter()
            .map(|(o, _)| (*o).to_string())
            .collect();
        assert_eq!(restore_scrubbed_json(&scrubbed, &originals), original);
    }

    #[test]
    fn masks_sensitive_json_keys_of_any_scalar_shape() {
        let input = json!({
            "user": "admin",
            "password": "mqttS3cretPw",
            "API_KEY": "apiK3yValue",
            "pin": 1234,
            "pwd": 424242,
            "tokens": "not-sensitive-key",
            "token": ["tok3nValue", "s1gnatureValue"],
            "client_secret": "",
            "secret": null,
            "refresh_token": "***",
            "api_key": {"value": "apiK3yHeader", "rotations": [424242]},
            "nested": {"onvif": {"password": "onvifS3cretPw", "host": "http://onvif:onvifS3cretPw@192.0.2.40/onvif"}}
        });
        let scrubbed = scrub_json_value(&input);
        assert_no_secret(&scrubbed.to_string());
        assert_eq!(scrubbed["user"], "admin");
        assert_eq!(scrubbed["password"], "***");
        assert_eq!(scrubbed["API_KEY"], "***");
        assert_eq!(
            scrubbed["pin"], 1234,
            "non-sensitive numeric keys stay intact"
        );
        assert_eq!(scrubbed["pwd"], "***", "numeric secrets must not leak");
        assert_eq!(scrubbed["tokens"], "not-sensitive-key");
        assert_eq!(scrubbed["token"], json!(["***", "***"]));
        assert_eq!(scrubbed["client_secret"], "", "empty secrets stay empty");
        assert_eq!(scrubbed["secret"], Value::Null, "absent secrets stay null");
        assert_eq!(scrubbed["refresh_token"], "***");
        assert_eq!(
            scrubbed["api_key"],
            json!({"value": "***", "rotations": ["***"]}),
            "every leaf under a sensitive key is masked"
        );
        assert_eq!(scrubbed["nested"]["onvif"]["password"], "***");
        assert_eq!(
            scrubbed["nested"]["onvif"]["host"],
            "http://*:*@192.0.2.40/onvif"
        );
    }

    const SECRET_YAML: &str = r#"mqtt:
  enabled: true
  host: 127.0.0.1
  user: mqtt_admin
  password: mqttS3cretPw # trailing comment
cameras:
  front:
    onvif: {host: 192.0.2.40, port: 8000, user: onvif, password: flowS3cretPw}
    ffmpeg:
      inputs:
        - path: rtsp://admin:rtspS3cretPw@192.0.2.10:554/main
          roles: [record]
genai:
  api_key: "apiK3yValue"
auth:
  oidc:
    client_secret: |
      blockS3cretLine
      blockS3cretLine
    token: 'tok3nValue'
extra:
  - pwd: 424242
  - password: null
  - password: ~
  - password:
  - url: http://192.0.2.20/snap.cgi?user=admin&password=httpS3cretPw
  - cmd: "exec:ffmpeg -i rtsp://u:nestedRtspPw@192.0.2.51/a -headers token=execTok3n"
"#;

    fn yaml_to_json(raw: &str) -> Value {
        let doc: serde_yaml::Value = serde_yaml::from_str(raw).expect("valid YAML");
        serde_json::to_value(doc).expect("YAML document converts to JSON")
    }

    #[test]
    fn scrubbed_yaml_still_parses_and_hides_every_secret() {
        let scrubbed = scrub_yaml_credentials(SECRET_YAML);
        assert_no_secret(&scrubbed);
        let doc = yaml_to_json(&scrubbed);
        assert_eq!(doc["mqtt"]["user"], "mqtt_admin");
        assert_eq!(doc["mqtt"]["password"], "***");
        assert_eq!(doc["cameras"]["front"]["onvif"]["host"], "192.0.2.40");
        assert_eq!(doc["cameras"]["front"]["onvif"]["password"], "***");
        assert_eq!(doc["auth"]["oidc"]["client_secret"], "***");
        assert_eq!(doc["extra"][1]["password"], Value::Null);
        assert_eq!(doc["extra"][2]["password"], Value::Null);
        assert_eq!(doc["extra"][3]["password"], Value::Null);
    }

    #[test]
    fn yaml_text_scrub_matches_structural_json_scrub() {
        // The line-oriented YAML scrubber and the structural JSON scrubber guard the same
        // secrets through different code paths; they must agree on the parsed result.
        let via_yaml_text = yaml_to_json(&scrub_yaml_credentials(SECRET_YAML));
        let via_json_tree = scrub_json_value(&yaml_to_json(SECRET_YAML));
        assert_eq!(via_yaml_text, via_json_tree);
    }

    #[test]
    fn config_yaml_round_trips_credentials_through_the_scrubbed_api_view() {
        let raw = r#"
mqtt:
  enabled: true
  host: 127.0.0.1
  port: 1883
  user: mqtt_admin
  password: mqttS3cretPw
genai:
  enabled: false
  api_key: apiK3yValue
cameras:
  front:
    enabled: true
    webui_url: https://admin:httpS3cretPw@192.0.2.10:8443/
    onvif:
      host: http://onvif:onvifS3cretPw@192.0.2.40:8000/onvif/device_service
      port: 8000
      user: onvif
      password: onvifS3cretPw
    ffmpeg:
      inputs:
        - path: rtsp://admin:rtspS3cretPw@192.0.2.10:554/sub
          roles: [detect]
        - path: rtsp://admin:rtspS3cretPw@192.0.2.10:554/main
          roles: [record]
go2rtc:
  streams:
    front:
      - rtsp://admin:rtspS3cretPw@192.0.2.10:554/main
    snapshot:
      - http://192.0.2.20/snap.cgi?user=admin&password=httpS3cretPw
"#;
        let original = NinjaConfig::from_yaml_str(raw, PathBuf::from("/tmp/config.yml"))
            .expect("fixture config parses");

        let api = serde_json::to_string(&original.to_api_config()).expect("API view serializes");
        assert_no_secret(&api);

        // Operator downloads the scrubbed YAML, saves it back unchanged.
        let scrubbed_yaml = scrub_yaml_credentials(&original.raw_yaml);
        assert_no_secret(&scrubbed_yaml);
        let mut edited =
            NinjaConfig::from_yaml_str(&scrubbed_yaml, PathBuf::from("/tmp/config.yml"))
                .expect("scrubbed YAML stays loadable");
        edited.restore_scrubbed_from_previous(&original);

        let persisted = edited.to_clean_yaml().expect("restored config serializes");
        let reloaded = NinjaConfig::from_yaml_str(&persisted, PathBuf::from("/tmp/config.yml"))
            .expect("persisted YAML reloads");

        assert_eq!(reloaded.mqtt.password, original.mqtt.password);
        assert_eq!(reloaded.genai.api_key.as_deref(), Some("apiK3yValue"));
        let (front, orig_front) = (&reloaded.cameras["front"], &original.cameras["front"]);
        assert_eq!(front.webui_url, orig_front.webui_url);
        assert_eq!(front.onvif.host, orig_front.onvif.host);
        assert_eq!(front.onvif.password, orig_front.onvif.password);
        let paths = |c: &crate::CameraConfig| -> Vec<String> {
            c.ffmpeg.inputs.iter().map(|i| i.path.clone()).collect()
        };
        assert_eq!(paths(front), paths(orig_front));
        assert_eq!(reloaded.go2rtc.streams, original.go2rtc.streams);
    }
}
