use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq)]
pub enum TomlValue {
    String(String),
    Bool(bool),
    Int(i64),
    Array(Vec<TomlValue>),
    Table(BTreeMap<String, TomlValue>),
}

impl TomlValue {
    pub fn as_table(&self) -> Option<&BTreeMap<String, TomlValue>> {
        match self {
            TomlValue::Table(t) => Some(t),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            TomlValue::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            TomlValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            TomlValue::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[TomlValue]> {
        match self {
            TomlValue::Array(a) => Some(a),
            _ => None,
        }
    }
}

/// Parses the clean TOML subset used by `nfu.toml`:
/// tables `[a.b."c"]`, dotted keys, strings (basic/literal), booleans, integers,
/// single/multi-line arrays, inline tables `{ k = v }`, and `#` comments.
pub fn parse(input: &str) -> Result<BTreeMap<String, TomlValue>, String> {
    let mut root: BTreeMap<String, TomlValue> = BTreeMap::new();
    let mut current_table: Vec<String> = Vec::new();
    let lines: Vec<&str> = input.lines().collect();
    let mut idx = 0usize;

    while idx < lines.len() {
        let line_no = idx + 1;
        let stripped = strip_comment(lines[idx]).trim();
        if stripped.is_empty() {
            idx += 1;
            continue;
        }

        if stripped.starts_with('[') {
            if !stripped.ends_with(']') || stripped.starts_with("[[") {
                return Err(format!(
                    "TOML parse error on line {}: invalid table header '{}'",
                    line_no, stripped
                ));
            }
            let inner = &stripped[1..stripped.len() - 1];
            let path = parse_key_path(inner)
                .map_err(|e| format!("TOML parse error on line {}: {}", line_no, e))?;
            ensure_table_path(&mut root, &path)
                .map_err(|e| format!("TOML parse error on line {}: {}", line_no, e))?;
            current_table = path;
            idx += 1;
            continue;
        }

        let (key_part, val_part) = split_key_value(stripped)
            .ok_or_else(|| format!("TOML parse error on line {}: expected 'key = value'", line_no))?;
        let key_path = parse_key_path(key_part.trim())
            .map_err(|e| format!("TOML parse error on line {}: {}", line_no, e))?;

        let mut val_buf = val_part.trim().to_string();
        while needs_continuation(&val_buf) {
            idx += 1;
            if idx >= lines.len() {
                return Err(format!(
                    "TOML parse error on line {}: unterminated array or inline table",
                    line_no
                ));
            }
            let next_part = strip_comment(lines[idx]).trim();
            if !next_part.is_empty() {
                val_buf.push(' ');
                val_buf.push_str(next_part);
            }
        }

        let value = parse_value(val_buf.trim())
            .map_err(|e| format!("TOML parse error on line {}: {}", line_no, e))?;

        let mut full_path = current_table.clone();
        full_path.extend(key_path);
        insert_value(&mut root, &full_path, value)
            .map_err(|e| format!("TOML parse error on line {}: {}", line_no, e))?;
        idx += 1;
    }

    Ok(root)
}

fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut escape = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escape {
            escape = false;
            continue;
        }
        if in_double {
            if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' => return &line[..i],
                _ => {}
            }
        }
    }
    line
}

fn split_key_value(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut escape = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escape {
            escape = false;
            continue;
        }
        if in_double {
            if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'=' => return Some((&s[..i], &s[i + 1..])),
                _ => {}
            }
        }
    }
    None
}

fn needs_continuation(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut escape = false;
    let mut brackets: i32 = 0;
    let mut braces: i32 = 0;
    for &b in bytes {
        if escape {
            escape = false;
            continue;
        }
        if in_double {
            if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'[' => brackets += 1,
                b']' => brackets -= 1,
                b'{' => braces += 1,
                b'}' => braces -= 1,
                _ => {}
            }
        }
    }
    brackets > 0 || braces > 0
}

fn parse_key_path(raw: &str) -> Result<Vec<String>, String> {
    let mut parts = Vec::new();
    let bytes = raw.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let seg = if bytes[pos] == b'"' {
            let (s, next) = parse_basic_string_at(raw, pos)?;
            pos = next;
            s
        } else if bytes[pos] == b'\'' {
            let (s, next) = parse_literal_string_at(raw, pos)?;
            pos = next;
            s
        } else {
            let start = pos;
            while pos < bytes.len()
                && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_' || bytes[pos] == b'-')
            {
                pos += 1;
            }
            if pos == start {
                return Err(format!("invalid key character in '{}'", raw));
            }
            raw[start..pos].to_string()
        };
        parts.push(seg);
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos < bytes.len() {
            if bytes[pos] == b'.' {
                pos += 1;
            } else {
                return Err(format!("unexpected character in key '{}'", raw));
            }
        }
    }
    if parts.is_empty() {
        return Err("empty key".to_string());
    }
    Ok(parts)
}

fn parse_value(raw: &str) -> Result<TomlValue, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("empty value".to_string());
    }
    if s == "true" {
        return Ok(TomlValue::Bool(true));
    }
    if s == "false" {
        return Ok(TomlValue::Bool(false));
    }
    if s.starts_with('"') {
        let (str_val, next) = parse_basic_string_at(s, 0)?;
        if !s[next..].trim().is_empty() {
            return Err(format!("unexpected trailing tokens after string in '{}'", s));
        }
        return Ok(TomlValue::String(str_val));
    }
    if s.starts_with('\'') {
        let (str_val, next) = parse_literal_string_at(s, 0)?;
        if !s[next..].trim().is_empty() {
            return Err(format!("unexpected trailing tokens after string in '{}'", s));
        }
        return Ok(TomlValue::String(str_val));
    }
    if s.starts_with('[') {
        if !s.ends_with(']') {
            return Err("unterminated array".to_string());
        }
        let inner = s[1..s.len() - 1].trim();
        if inner.is_empty() {
            return Ok(TomlValue::Array(Vec::new()));
        }
        let items = split_top_level(inner, b',')?;
        let mut out = Vec::new();
        for item in items {
            let trimmed = item.trim();
            if trimmed.is_empty() {
                continue;
            }
            out.push(parse_value(trimmed)?);
        }
        return Ok(TomlValue::Array(out));
    }
    if s.starts_with('{') {
        if !s.ends_with('}') {
            return Err("unterminated inline table".to_string());
        }
        let inner = s[1..s.len() - 1].trim();
        let mut map = BTreeMap::new();
        if inner.is_empty() {
            return Ok(TomlValue::Table(map));
        }
        for pair in split_top_level(inner, b',')? {
            let trimmed = pair.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (k, v) = split_key_value(trimmed)
                .ok_or_else(|| format!("invalid inline table entry '{}'", trimmed))?;
            let key_path = parse_key_path(k.trim())?;
            let val = parse_value(v.trim())?;
            insert_value(&mut map, &key_path, val)?;
        }
        return Ok(TomlValue::Table(map));
    }
    let clean_int = s.replace('_', "");
    if let Ok(n) = clean_int.parse::<i64>() {
        return Ok(TomlValue::Int(n));
    }
    Err(format!("unsupported TOML value '{}'", s))
}

fn split_top_level(s: &str, sep: u8) -> Result<Vec<&str>, String> {
    let bytes = s.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    let mut escape = false;
    let mut depth = 0i32;

    for (i, &b) in bytes.iter().enumerate() {
        if escape {
            escape = false;
            continue;
        }
        if in_double {
            if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'[' | b'{' => depth += 1,
                b']' | b'}' => depth -= 1,
                c if c == sep && depth == 0 => {
                    parts.push(&s[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
    }
    if in_double || in_single || depth != 0 {
        return Err(format!("unbalanced delimiters in '{}'", s));
    }
    parts.push(&s[start..]);
    Ok(parts)
}

fn parse_basic_string_at(s: &str, start: usize) -> Result<(String, usize), String> {
    let bytes = s.as_bytes();
    let mut pos = start + 1;
    let mut out = String::new();
    while pos < bytes.len() {
        match bytes[pos] {
            b'"' => return Ok((out, pos + 1)),
            b'\\' => {
                pos += 1;
                if pos >= bytes.len() {
                    return Err("unterminated escape sequence".to_string());
                }
                match bytes[pos] {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    other => return Err(format!("unsupported escape '\\{}'", other as char)),
                }
                pos += 1;
            }
            _ => {
                let ch = s[pos..]
                    .chars()
                    .next()
                    .ok_or_else(|| "invalid UTF-8".to_string())?;
                out.push(ch);
                pos += ch.len_utf8();
            }
        }
    }
    Err("unterminated double-quoted string".to_string())
}

fn parse_literal_string_at(s: &str, start: usize) -> Result<(String, usize), String> {
    if let Some(rel_end) = s[start + 1..].find('\'') {
        let end = start + 1 + rel_end;
        Ok((s[start + 1..end].to_string(), end + 1))
    } else {
        Err("unterminated single-quoted string".to_string())
    }
}

fn ensure_table_path(root: &mut BTreeMap<String, TomlValue>, path: &[String]) -> Result<(), String> {
    let mut cur = root;
    for seg in path {
        let entry = cur
            .entry(seg.clone())
            .or_insert_with(|| TomlValue::Table(BTreeMap::new()));
        match entry {
            TomlValue::Table(next) => cur = next,
            _ => return Err(format!("'{}' is already defined as a non-table value", seg)),
        }
    }
    Ok(())
}

fn insert_value(
    root: &mut BTreeMap<String, TomlValue>,
    path: &[String],
    value: TomlValue,
) -> Result<(), String> {
    if path.is_empty() {
        return Err("empty key path".to_string());
    }
    let mut cur = root;
    for seg in &path[..path.len() - 1] {
        let entry = cur
            .entry(seg.clone())
            .or_insert_with(|| TomlValue::Table(BTreeMap::new()));
        match entry {
            TomlValue::Table(next) => cur = next,
            _ => return Err(format!("'{}' is not a table", seg)),
        }
    }
    let last = &path[path.len() - 1];
    if cur.contains_key(last) {
        return Err(format!("duplicate key '{}'", last));
    }
    cur.insert(last.clone(), value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nfu_toml_structure() {
        let src = r#"
version = 1
lock_file = "nfu.lock"

[inputs]
primary = "nixpkgs"
stable = "nixpkgs-stable"

[targets."erik@lambda"]
type = "home-manager"
attr = "homeConfigurations.\"erik@lambda\""
checks = true

[packages]
mode = "explicit"
include = [
  "qutebrowser",
  "codex",
]

[packages.policy.codex]
allow_local_build = true
"#;
        let parsed = parse(src).expect("valid toml");
        assert_eq!(parsed.get("version").and_then(|v| v.as_i64()), Some(1));
        let targets = parsed.get("targets").and_then(|v| v.as_table()).unwrap();
        assert!(targets.contains_key("erik@lambda"));
        let pkgs = parsed.get("packages").and_then(|v| v.as_table()).unwrap();
        assert_eq!(
            pkgs.get("include").and_then(|v| v.as_array()).map(|a| a.len()),
            Some(2)
        );
    }
}
