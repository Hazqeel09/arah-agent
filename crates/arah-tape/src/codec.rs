//! Dual canonical serialization codecs:
//! 1. ARAH canonical JSON (`{"$f": <ieee754-hex>}` exact float tagging + sorted keys + SHA-256).
//! 2. Insertion-ordered JSON with exact [`DecimalNumber`] (preserving `-0.0` and `2 != 2.0`)
//!    and cycle-checked [`TermDocument`] (`schema_version = "arah-tape-term-v1"`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use arah_types::{ArahError, Result};

use crate::uid::sha256_hex;

/// Formats an IEEE-754 `f64` identically to Python's `float.hex()`.
///
/// Examples:
/// - `0.0` -> `"0x0.0p+0"`
/// - `-0.0` -> `"-0x0.0p+0"`
/// - `1.5` -> `"0x1.8000000000000p+0"`
/// - `f64::INFINITY` -> `"inf"`
/// - `f64::NEG_INFINITY` -> `"-inf"`
/// - `f64::NAN` -> `"nan"`
pub fn format_py_float_hex(val: f64) -> String {
    if val.is_nan() {
        return "nan".to_string();
    }
    if val.is_infinite() {
        return if val.is_sign_negative() {
            "-inf".to_string()
        } else {
            "inf".to_string()
        };
    }
    let bits = val.to_bits();
    let sign = if (bits >> 63) != 0 { "-" } else { "" };
    let exp_bits = ((bits >> 52) & 0x7ff) as i32;
    let frac_bits = bits & 0x000f_ffff_ffff_ffff;

    if exp_bits == 0 {
        if frac_bits == 0 {
            return format!("{sign}0x0.0p+0");
        }
        // Subnormal: Python formats as 0x0.<13-hex-digits>p-1022
        return format!("{sign}0x0.{frac_bits:013x}p-1022");
    }

    let exp = exp_bits - 1023;
    let exp_sign = if exp >= 0 { "+" } else { "" };
    format!("{sign}0x1.{frac_bits:013x}p{exp_sign}{exp}")
}

fn canonicalize_json_value(v: &serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::String(_) => {
            v.clone()
        }
        serde_json::Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                serde_json::Value::Number(n.clone())
            } else if let Some(f) = n.as_f64() {
                let mut m = serde_json::Map::new();
                m.insert(
                    "$f".to_string(),
                    serde_json::Value::String(format_py_float_hex(f)),
                );
                serde_json::Value::Object(m)
            } else {
                v.clone()
            }
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonicalize_json_value).collect())
        }
        serde_json::Value::Object(map) => {
            let mut sorted = BTreeMap::new();
            for (k, val) in map {
                sorted.insert(k.clone(), canonicalize_json_value(val));
            }
            let mut out = serde_json::Map::new();
            for (k, val) in sorted {
                out.insert(k, val);
            }
            serde_json::Value::Object(out)
        }
    }
}

/// Deterministic ARAH canonical JSON encoding (sorted keys, exact IEEE-754 float tags).
pub fn arah_canonical_dumps(value: &serde_json::Value) -> Result<String> {
    let canonical = canonicalize_json_value(value);
    Ok(serde_json::to_string(&canonical)?)
}

/// SHA-256 hex digest of the ARAH canonical JSON representation.
pub fn arah_canonical_sha256(value: &serde_json::Value) -> Result<String> {
    let text = arah_canonical_dumps(value)?;
    Ok(sha256_hex(text.as_bytes()))
}

/// Exact decimal number preserving sign (`-0.0`) and integer-vs-float lexeme (`2` vs `2.0`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DecimalNumber {
    pub raw: String,
    pub negative: bool,
    pub is_float: bool,
}

impl DecimalNumber {
    pub fn parse(raw: &str) -> Result<Self> {
        let s = raw.trim();
        if s.is_empty() {
            return Err(ArahError::Tape("empty decimal number".to_string()));
        }
        let negative = s.starts_with('-');
        let unsigned = s.strip_prefix('-').unwrap_or(s);
        let is_float = unsigned.contains('.') || unsigned.contains('e') || unsigned.contains('E');
        if is_float {
            let _: f64 = s
                .parse()
                .map_err(|_| ArahError::Tape(format!("invalid float literal '{raw}'")))?;
        } else {
            let _: i128 = s
                .parse()
                .map_err(|_| ArahError::Tape(format!("invalid integer literal '{raw}'")))?;
        }
        Ok(Self {
            raw: s.to_string(),
            negative,
            is_float,
        })
    }

    pub fn from_i64(n: i64) -> Self {
        Self {
            raw: n.to_string(),
            negative: n < 0,
            is_float: false,
        }
    }

    pub fn from_f64(f: f64) -> Result<Self> {
        if !f.is_finite() {
            return Err(ArahError::Tape(format!(
                "Ordered JSON DecimalNumber does not accept non-finite float {f}"
            )));
        }
        let negative = f.is_sign_negative();
        let raw = if f == 0.0 {
            if negative {
                "-0.0".to_string()
            } else {
                "0.0".to_string()
            }
        } else {
            let mut s = format!("{f}");
            if !s.contains('.') && !s.contains('e') && !s.contains('E') {
                s.push_str(".0");
            }
            s
        };
        Ok(Self {
            raw,
            negative,
            is_float: true,
        })
    }
}

/// Order-preserving JSON value that distinguishes `2` from `2.0` and `-0.0` from `0.0`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum OrderedValue {
    Null,
    Bool(bool),
    Number(DecimalNumber),
    String(String),
    Array(Vec<OrderedValue>),
    Object(Vec<(String, OrderedValue)>),
}

impl OrderedValue {
    pub fn to_ordered_json(&self) -> String {
        match self {
            OrderedValue::Null => "null".to_string(),
            OrderedValue::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            OrderedValue::Number(d) => d.raw.clone(),
            OrderedValue::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()),
            OrderedValue::Array(items) => {
                let inner: Vec<String> = items.iter().map(Self::to_ordered_json).collect();
                format!("[{}]", inner.join(","))
            }
            OrderedValue::Object(entries) => {
                let inner: Vec<String> = entries
                    .iter()
                    .map(|(k, v)| {
                        let ks = serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into());
                        format!("{ks}:{}", v.to_ordered_json())
                    })
                    .collect();
                format!("{{{}}}", inner.join(","))
            }
        }
    }

    pub fn parse_ordered_json(input: &str) -> Result<Self> {
        let mut p = OrderedParser::new(input);
        let val = p.parse_value()?;
        p.skip_ws();
        if p.pos != p.bytes.len() {
            return Err(ArahError::Tape(format!(
                "trailing characters at byte {}",
                p.pos
            )));
        }
        Ok(val)
    }

    pub fn as_ref_uid(&self) -> Option<&str> {
        if let OrderedValue::Object(entries) = self
            && entries.len() == 1
            && entries[0].0 == "__ref__"
            && let OrderedValue::String(uid) = &entries[0].1
        {
            return Some(uid.as_str());
        }
        None
    }

    pub fn ref_node(uid: impl Into<String>) -> Self {
        OrderedValue::Object(vec![(
            "__ref__".to_string(),
            OrderedValue::String(uid.into()),
        )])
    }
}

struct OrderedParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> OrderedParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<OrderedValue> {
        self.skip_ws();
        match self.peek() {
            Some(b'n') => self.parse_literal("null", OrderedValue::Null),
            Some(b't') => self.parse_literal("true", OrderedValue::Bool(true)),
            Some(b'f') => self.parse_literal("false", OrderedValue::Bool(false)),
            Some(b'"') => Ok(OrderedValue::String(self.parse_string()?)),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_object(),
            Some(b'-') | Some(b'0'..=b'9') => Ok(OrderedValue::Number(self.parse_number()?)),
            Some(c) => Err(ArahError::Tape(format!(
                "unexpected byte '{}' at {}",
                c as char, self.pos
            ))),
            None => Err(ArahError::Tape("unexpected end of JSON".to_string())),
        }
    }

    fn parse_literal(&mut self, lit: &str, value: OrderedValue) -> Result<OrderedValue> {
        if self.src[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(value)
        } else {
            Err(ArahError::Tape(format!(
                "expected '{lit}' at byte {}",
                self.pos
            )))
        }
    }

    fn parse_string(&mut self) -> Result<String> {
        let start = self.pos;
        if self.peek() != Some(b'"') {
            return Err(ArahError::Tape(format!("expected '\"' at {}", self.pos)));
        }
        self.pos += 1;
        let mut escaped = false;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if escaped {
                escaped = false;
                continue;
            }
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                let slice = &self.src[start..self.pos];
                return serde_json::from_str::<String>(slice)
                    .map_err(|e| ArahError::Tape(format!("invalid JSON string: {e}")));
            }
        }
        Err(ArahError::Tape("unterminated JSON string".to_string()))
    }

    fn parse_number(&mut self) -> Result<DecimalNumber> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while let Some(b) = self.peek() {
            if b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-') {
                if matches!(b, b'+' | b'-') {
                    let prev = self.bytes.get(self.pos.saturating_sub(1)).copied();
                    if !matches!(prev, Some(b'e' | b'E')) {
                        break;
                    }
                }
                self.pos += 1;
            } else {
                break;
            }
        }
        DecimalNumber::parse(&self.src[start..self.pos])
    }

    fn parse_array(&mut self) -> Result<OrderedValue> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(OrderedValue::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(OrderedValue::Array(items));
                }
                _ => {
                    return Err(ArahError::Tape(format!(
                        "expected ',' or ']' in array at {}",
                        self.pos
                    )));
                }
            }
        }
    }

    fn parse_object(&mut self) -> Result<OrderedValue> {
        self.pos += 1; // '{'
        let mut entries = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(OrderedValue::Object(entries));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(ArahError::Tape(format!(
                    "expected ':' after key '{key}' at {}",
                    self.pos
                )));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            entries.push((key, val));
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(OrderedValue::Object(entries));
                }
                _ => {
                    return Err(ArahError::Tape(format!(
                        "expected ',' or '}}' in object at {}",
                        self.pos
                    )));
                }
            }
        }
    }
}

pub const TERM_DOCUMENT_SCHEMA_VERSION: &str = "arah-tape-term-v1";

/// Structured DAG-compressed taped term document with explicit `uid_repository`
/// and cycle-checked `{"__ref__": uid}` dereferencing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TermDocument {
    pub schema_version: String,
    pub root: OrderedValue,
    pub uid_repository: BTreeMap<String, OrderedValue>,
}

impl TermDocument {
    pub fn new(root: OrderedValue) -> Self {
        Self {
            schema_version: TERM_DOCUMENT_SCHEMA_VERSION.to_string(),
            root,
            uid_repository: BTreeMap::new(),
        }
    }

    /// Compresses repeated compound subterms (objects/arrays appearing >= 2 times)
    /// into `uid_repository` replaced by `{"__ref__": uid}`.
    pub fn compress_shared_subterms(&mut self) {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        count_compounds(&self.root, &mut counts);
        let mut assigned: BTreeMap<String, String> = BTreeMap::new();
        let mut next_id = self.uid_repository.len();
        let mut repo = self.uid_repository.clone();
        self.root = rewrite_shared(&self.root, &counts, &mut assigned, &mut next_id, &mut repo);
        self.uid_repository = repo;
    }

    /// Recursively expands all `{"__ref__": uid}` nodes with strict cycle detection.
    pub fn decompress(&self) -> Result<OrderedValue> {
        let mut visiting = BTreeSet::new();
        self.expand(&self.root, &mut visiting)
    }

    fn expand(&self, node: &OrderedValue, visiting: &mut BTreeSet<String>) -> Result<OrderedValue> {
        if let Some(uid) = node.as_ref_uid() {
            if !visiting.insert(uid.to_string()) {
                return Err(ArahError::Tape(format!(
                    "cycle detected in TermDocument uid_repository at '{uid}'"
                )));
            }
            let target = self
                .uid_repository
                .get(uid)
                .ok_or_else(|| ArahError::Tape(format!("dangling __ref__ '{uid}'")))?;
            let expanded = self.expand(target, visiting)?;
            visiting.remove(uid);
            return Ok(expanded);
        }
        match node {
            OrderedValue::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(self.expand(item, visiting)?);
                }
                Ok(OrderedValue::Array(out))
            }
            OrderedValue::Object(entries) => {
                let mut out = Vec::with_capacity(entries.len());
                for (k, v) in entries {
                    out.push((k.clone(), self.expand(v, visiting)?));
                }
                Ok(OrderedValue::Object(out))
            }
            other => Ok(other.clone()),
        }
    }

    pub fn to_ordered_json(&self) -> String {
        let repo_entries: Vec<(String, OrderedValue)> = self
            .uid_repository
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let doc = OrderedValue::Object(vec![
            (
                "schema_version".to_string(),
                OrderedValue::String(self.schema_version.clone()),
            ),
            (
                "uid_repository".to_string(),
                OrderedValue::Object(repo_entries),
            ),
            ("root".to_string(), self.root.clone()),
        ]);
        doc.to_ordered_json()
    }

    pub fn from_ordered_json(raw: &str) -> Result<Self> {
        let val = OrderedValue::parse_ordered_json(raw)?;
        let OrderedValue::Object(entries) = val else {
            return Err(ArahError::Tape("TermDocument must be a JSON object".into()));
        };
        let mut schema_version = None;
        let mut root = None;
        let mut uid_repository = BTreeMap::new();
        for (k, v) in entries {
            match k.as_str() {
                "schema_version" => {
                    if let OrderedValue::String(s) = v {
                        schema_version = Some(s);
                    }
                }
                "root" => root = Some(v),
                "uid_repository" => {
                    if let OrderedValue::Object(rep) = v {
                        for (rk, rv) in rep {
                            uid_repository.insert(rk, rv);
                        }
                    } else {
                        return Err(ArahError::Tape("uid_repository must be an object".into()));
                    }
                }
                _ => {}
            }
        }
        let schema_version = schema_version
            .ok_or_else(|| ArahError::Tape("TermDocument missing schema_version".into()))?;
        if schema_version != TERM_DOCUMENT_SCHEMA_VERSION {
            return Err(ArahError::Tape(format!(
                "unsupported TermDocument schema_version '{schema_version}'"
            )));
        }
        let root = root.ok_or_else(|| ArahError::Tape("TermDocument missing root".into()))?;
        Ok(Self {
            schema_version,
            root,
            uid_repository,
        })
    }
}

fn count_compounds(node: &OrderedValue, counts: &mut BTreeMap<String, usize>) {
    match node {
        OrderedValue::Array(items) => {
            if !items.is_empty() {
                *counts.entry(node.to_ordered_json()).or_insert(0) += 1;
            }
            for item in items {
                count_compounds(item, counts);
            }
        }
        OrderedValue::Object(entries) => {
            if !entries.is_empty() && node.as_ref_uid().is_none() {
                *counts.entry(node.to_ordered_json()).or_insert(0) += 1;
            }
            for (_, v) in entries {
                count_compounds(v, counts);
            }
        }
        _ => {}
    }
}

fn rewrite_shared(
    node: &OrderedValue,
    counts: &BTreeMap<String, usize>,
    assigned: &mut BTreeMap<String, String>,
    next_id: &mut usize,
    repo: &mut BTreeMap<String, OrderedValue>,
) -> OrderedValue {
    let is_compound = matches!(node, OrderedValue::Array(v) if !v.is_empty())
        || matches!(node, OrderedValue::Object(v) if !v.is_empty() && node.as_ref_uid().is_none());
    if is_compound {
        let key = node.to_ordered_json();
        if counts.get(&key).copied().unwrap_or(0) >= 2 {
            if let Some(uid) = assigned.get(&key) {
                return OrderedValue::ref_node(uid.clone());
            }
            *next_id += 1;
            let uid = format!("term:{:04}", *next_id);
            assigned.insert(key, uid.clone());
            let rewritten_inner = match node {
                OrderedValue::Array(items) => OrderedValue::Array(
                    items
                        .iter()
                        .map(|i| rewrite_shared(i, counts, assigned, next_id, repo))
                        .collect(),
                ),
                OrderedValue::Object(entries) => OrderedValue::Object(
                    entries
                        .iter()
                        .map(|(k, v)| {
                            (
                                k.clone(),
                                rewrite_shared(v, counts, assigned, next_id, repo),
                            )
                        })
                        .collect(),
                ),
                _ => node.clone(),
            };
            repo.insert(uid.clone(), rewritten_inner);
            return OrderedValue::ref_node(uid);
        }
    }
    match node {
        OrderedValue::Array(items) => OrderedValue::Array(
            items
                .iter()
                .map(|i| rewrite_shared(i, counts, assigned, next_id, repo))
                .collect(),
        ),
        OrderedValue::Object(entries) => OrderedValue::Object(
            entries
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        rewrite_shared(v, counts, assigned, next_id, repo),
                    )
                })
                .collect(),
        ),
        other => other.clone(),
    }
}
