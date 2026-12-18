//! Pure-Rust ISO-10303-21 STEP lexical scanner and 3D matrix helpers for [`super`].
//!
//! Role in the pipeline: strips STEP block comments, tokenizes `#id = TYPE(...)`
//! statements into typed [`StepVal`] trees, and provides 4x4 affine transform math.

use std::collections::BTreeMap;

/// Parsed argument inside an ISO-10303-21 STEP entity.
#[derive(Debug, Clone)]
pub(super) enum StepVal {
    /// Unset (`$`) or derived (`*`) attribute.
    Null,
    /// Entity reference `#123`.
    Ref(u64),
    /// Numeric scalar (integer or floating point).
    Num(f64),
    /// Single-quoted STEP string literal.
    Str(String),
    /// Enumeration or identifier token (`.AREA.`, `.T.`, etc.).
    Enum,
    /// Parenthesized list `( ... )`.
    List(Vec<StepVal>),
}

/// Parsed `#id = KIND(args...)` STEP entity record.
#[derive(Debug, Clone)]
pub(super) struct StepEntity {
    /// Uppercase IFC entity type name (e.g. `IFCWALLSTANDARDCASE`).
    pub kind: String,
    /// Ordered positional arguments.
    pub args: Vec<StepVal>,
}

/// Row-major 4x4 homogeneous transform matrix used for STEP placement resolution.
pub(super) type Mat4 = [[f64; 4]; 4];

pub(super) fn mat4_identity() -> Mat4 {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

pub(super) fn mat4_mul(a: &Mat4, b: &Mat4) -> Mat4 {
    let mut out = [[0.0; 4]; 4];
    for r in 0..4 {
        for c in 0..4 {
            out[r][c] = (0..4).map(|k| a[r][k] * b[k][c]).sum();
        }
    }
    out
}

pub(super) fn mat4_transform_pt(m: &Mat4, p: [f64; 3]) -> [f64; 3] {
    [
        m[0][0] * p[0] + m[0][1] * p[1] + m[0][2] * p[2] + m[0][3],
        m[1][0] * p[0] + m[1][1] * p[1] + m[1][2] * p[2] + m[1][3],
        m[2][0] * p[0] + m[2][1] * p[1] + m[2][2] * p[2] + m[2][3],
    ]
}

pub(super) fn mat4_transform_vec(m: &Mat4, v: [f64; 3]) -> [f64; 3] {
    normalize3([
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ])
}

pub(super) fn normalize3(v: [f64; 3]) -> [f64; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if l > 1e-12 {
        [v[0] / l, v[1] / l, v[2] / l]
    } else {
        [0.0, 0.0, 1.0]
    }
}

pub(super) fn cross3(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn strip_step_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            in_str = !in_str;
            out.push('\'');
            i += 1;
        } else if !in_str && i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

fn parse_step_args(s: &str) -> Vec<StepVal> {
    let bytes = s.as_bytes();
    let mut i = 0usize;

    fn skip_ws(b: &[u8], i: &mut usize) {
        while *i < b.len() && b[*i].is_ascii_whitespace() {
            *i += 1;
        }
    }

    fn parse_val(b: &[u8], i: &mut usize) -> StepVal {
        skip_ws(b, i);
        if *i >= b.len() {
            return StepVal::Null;
        }
        match b[*i] {
            b'$' | b'*' => {
                *i += 1;
                StepVal::Null
            }
            b'(' => {
                *i += 1;
                let mut items = Vec::new();
                loop {
                    skip_ws(b, i);
                    if *i >= b.len() {
                        break;
                    }
                    if b[*i] == b')' {
                        *i += 1;
                        break;
                    }
                    items.push(parse_val(b, i));
                    skip_ws(b, i);
                    if *i < b.len() && b[*i] == b',' {
                        *i += 1;
                    }
                }
                StepVal::List(items)
            }
            b'\'' => {
                *i += 1;
                let mut text = String::new();
                while *i < b.len() {
                    if b[*i] == b'\'' {
                        if *i + 1 < b.len() && b[*i + 1] == b'\'' {
                            text.push('\'');
                            *i += 2;
                            continue;
                        }
                        *i += 1;
                        break;
                    }
                    text.push(b[*i] as char);
                    *i += 1;
                }
                StepVal::Str(text)
            }
            b'.' => {
                *i += 1;
                while *i < b.len() && b[*i] != b'.' {
                    *i += 1;
                }
                if *i < b.len() {
                    *i += 1;
                }
                StepVal::Enum
            }
            b'#' => {
                *i += 1;
                let start = *i;
                while *i < b.len() && b[*i].is_ascii_digit() {
                    *i += 1;
                }
                let id = std::str::from_utf8(&b[start..*i])
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
                StepVal::Ref(id)
            }
            _ => {
                let start = *i;
                let mut depth = 0i32;
                while *i < b.len() {
                    match b[*i] {
                        b'(' => depth += 1,
                        b')' if depth == 0 => break,
                        b')' => depth -= 1,
                        b',' if depth == 0 => break,
                        _ => {}
                    }
                    *i += 1;
                }
                let tok = String::from_utf8_lossy(&b[start..*i]).trim().to_string();
                if let Ok(num) = tok.parse::<f64>() {
                    StepVal::Num(num)
                } else {
                    StepVal::Enum
                }
            }
        }
    }

    let mut out = Vec::new();
    while i < bytes.len() {
        skip_ws(bytes, &mut i);
        if i >= bytes.len() {
            break;
        }
        out.push(parse_val(bytes, &mut i));
        skip_ws(bytes, &mut i);
        if i < bytes.len() && bytes[i] == b',' {
            i += 1;
        } else {
            break;
        }
    }
    out
}

/// Parse all `#id = KIND(...);` STEP entities from a raw `.ifc` text payload in a single pass.
pub(super) fn parse_step_entities(src: &str) -> BTreeMap<u64, StepEntity> {
    let bytes = src.as_bytes();
    let mut map = BTreeMap::new();
    let mut i = 0usize;
    let mut stmt_start = 0usize;
    let mut in_str = false;
    let mut has_inline_comment = false;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' {
            in_str = !in_str;
            i += 1;
        } else if !in_str && i + 1 < bytes.len() && b == b'/' && bytes[i + 1] == b'*' {
            if i == stmt_start || bytes[stmt_start..i].iter().all(|c| c.is_ascii_whitespace()) {
                // Leading comment before statement: skip without copying.
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                stmt_start = i;
            } else {
                has_inline_comment = true;
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
        } else if b == b';' && !in_str {
            let raw_stmt = &src[stmt_start..i];
            let owned;
            let stmt = if has_inline_comment {
                owned = strip_step_comments(raw_stmt);
                owned.trim()
            } else {
                raw_stmt.trim()
            };
            if let Some(rest) = stmt.strip_prefix('#') {
                if let Some((id_str, rhs)) = rest.split_once('=') {
                    if let Ok(id) = id_str.trim().parse::<u64>() {
                        let rhs = rhs.trim();
                        if let Some(open) = rhs.find('(') {
                            if let Some(close) = rhs.rfind(')') {
                                let kind = rhs[..open].trim().to_ascii_uppercase();
                                let args = parse_step_args(&rhs[open + 1..close]);
                                map.insert(id, StepEntity { kind, args });
                            }
                        }
                    }
                }
            }
            i += 1;
            stmt_start = i;
            has_inline_comment = false;
        } else {
            i += 1;
        }
    }
    map
}

pub(super) fn as_ref(v: Option<&StepVal>) -> Option<u64> {
    match v {
        Some(StepVal::Ref(id)) => Some(*id),
        _ => None,
    }
}

pub(super) fn as_num(v: Option<&StepVal>) -> Option<f64> {
    match v {
        Some(StepVal::Num(x)) => Some(*x),
        _ => None,
    }
}

pub(super) fn as_str(v: Option<&StepVal>) -> String {
    match v {
        Some(StepVal::Str(s)) => s.clone(),
        _ => String::new(),
    }
}

pub(super) fn as_list(v: Option<&StepVal>) -> &[StepVal] {
    match v {
        Some(StepVal::List(items)) => items,
        _ => &[],
    }
}
