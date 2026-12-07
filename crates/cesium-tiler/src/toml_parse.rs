//! Minimal zero-dependency TOML scalar parsing and escaping helpers used by
//! `TinConfig::parse_toml` and `TinConfig::render_didactic_toml`.

use anyhow::{anyhow, Result};

/// Escape backslashes and double quotes for a TOML basic string.
pub(crate) fn escape_toml(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Strip a trailing `# ...` TOML comment outside double-quoted strings.
pub(crate) fn strip_toml_comment(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &line[..i],
            _ => {}
        }
    }
    line
}

/// Unquote and unescape a TOML string value (`"..."`, `'...'`, or bare token).
pub(crate) fn parse_toml_string(val: &str) -> Result<String> {
    let s = val.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        Ok(out)
    } else if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        Ok(s[1..s.len() - 1].to_string())
    } else {
        Ok(s.to_string())
    }
}

/// Parse an optional TOML string where `""` or whitespace maps to `None`.
pub(crate) fn parse_toml_opt_string(val: &str) -> Result<Option<String>> {
    let s = parse_toml_string(val)?;
    if s.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(s))
    }
}

/// Parse a TOML boolean (`true` / `false`, case-insensitive).
pub(crate) fn parse_toml_bool(val: &str) -> Result<bool> {
    match val.trim().to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(anyhow!("Invalid boolean '{other}'")),
    }
}

/// Parse a `usize` scalar from a TOML value.
pub(crate) fn parse_toml_usize(val: &str) -> Result<usize> {
    val.trim()
        .parse::<usize>()
        .map_err(|e| anyhow!("Invalid integer '{val}': {e}"))
}

/// Parse an optional `usize` where `""`, empty, or `0` maps to `None`.
pub(crate) fn parse_toml_opt_usize(val: &str) -> Result<Option<usize>> {
    let t = val.trim();
    if t == "\"\"" || t.is_empty() {
        return Ok(None);
    }
    let v = parse_toml_usize(t)?;
    Ok(if v == 0 { None } else { Some(v) })
}

/// Parse a `u64` scalar from a TOML value.
pub(crate) fn parse_toml_u64(val: &str) -> Result<u64> {
    val.trim()
        .parse::<u64>()
        .map_err(|e| anyhow!("Invalid u64 '{val}': {e}"))
}

/// Parse a `u16` scalar from a TOML value.
pub(crate) fn parse_toml_u16(val: &str) -> Result<u16> {
    val.trim()
        .parse::<u16>()
        .map_err(|e| anyhow!("Invalid u16 '{val}': {e}"))
}

/// Parse a `u8` scalar from a TOML value.
pub(crate) fn parse_toml_u8(val: &str) -> Result<u8> {
    val.trim()
        .parse::<u8>()
        .map_err(|e| anyhow!("Invalid u8 '{val}': {e}"))
}

/// Parse an optional `u8` where `""`, empty, or `0` maps to `None`.
pub(crate) fn parse_toml_opt_u8(val: &str) -> Result<Option<u8>> {
    let t = val.trim();
    if t == "\"\"" || t.is_empty() {
        return Ok(None);
    }
    let v = parse_toml_u8(t)?;
    Ok(if v == 0 { None } else { Some(v) })
}

/// Parse an `f32` scalar from a TOML value.
pub(crate) fn parse_toml_f32(val: &str) -> Result<f32> {
    val.trim()
        .parse::<f32>()
        .map_err(|e| anyhow!("Invalid f32 '{val}': {e}"))
}

/// Parse an optional `f32` where `""` or empty maps to `None`.
pub(crate) fn parse_toml_opt_f32(val: &str) -> Result<Option<f32>> {
    let t = val.trim();
    if t == "\"\"" || t.is_empty() {
        return Ok(None);
    }
    Ok(Some(parse_toml_f32(t)?))
}

/// Parse an `f64` scalar from a TOML value.
pub(crate) fn parse_toml_f64(val: &str) -> Result<f64> {
    val.trim()
        .parse::<f64>()
        .map_err(|e| anyhow!("Invalid f64 '{val}': {e}"))
}
