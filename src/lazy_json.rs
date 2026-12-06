//! An index into compact, canonical JSON. The regular Value parser handles every
//! input outside the conservative fast path, including malformed JSON.

use std::{io::Write, ops::Range};

use bytes::Bytes;
use serde_json::Value;

#[derive(Clone)]
pub struct LazyBody {
    raw: Bytes,
    fields: Vec<(String, FieldSlot)>,
    raw_safe: bool,
}

#[derive(Clone)]
enum FieldSlot {
    Raw { range: Range<usize>, array_len: Option<usize> },
    Parsed(Value),
}

impl LazyBody {
    pub fn parse(raw: Bytes) -> serde_json::Result<Self> {
        if let Some(parsed) = Self::try_fast(raw.clone()) {
            return Ok(parsed);
        }
        let Value::Object(object) = serde_json::from_slice(&raw)? else {
            return Err(serde::de::Error::custom("request body must be a JSON object"));
        };
        let fields = object.into_iter().map(|(key, value)| (key, FieldSlot::Parsed(value))).collect();
        Ok(Self { raw, fields, raw_safe: false })
    }

    pub fn try_fast(raw: Bytes) -> Option<Self> {
        let (fields, spaces) = index(std::str::from_utf8(&raw).ok()?)?;
        let raw = if spaces.is_empty() {
            raw
        } else {
            let removed: usize = spaces.iter().map(Range::len).sum();
            let mut compact = Vec::with_capacity(raw.len() - removed);
            let mut cursor = 0;
            for space in spaces {
                compact.extend_from_slice(&raw[cursor..space.start]);
                cursor = space.end;
            }
            compact.extend_from_slice(&raw[cursor..]);
            compact.into()
        };
        Some(Self { raw, fields, raw_safe: true })
    }

    /// The caller can search raw slices for literal field names and re-emit them
    /// exactly as serde_json would serialize their Value representation.
    pub fn raw_safe(&self) -> bool {
        self.raw_safe
    }

    pub fn raw_len(&self) -> usize {
        self.raw.len()
    }

    pub fn raw_bytes(&self) -> Bytes {
        self.raw.clone()
    }

    pub fn raw(&self, key: &str) -> Option<&str> {
        match self.fields.iter().find(|(k, _)| k == key)?.1 {
            FieldSlot::Raw { ref range, .. } => {
                Some(std::str::from_utf8(&self.raw[range.clone()]).expect("validated JSON"))
            }
            FieldSlot::Parsed(_) => None,
        }
    }

    pub fn raw_fields(&self) -> impl Iterator<Item = (&str, &str)> {
        self.fields.iter().filter_map(|(key, slot)| {
            let FieldSlot::Raw { range, .. } = slot else { return None };
            Some((key.as_str(), std::str::from_utf8(&self.raw[range.clone()]).expect("validated JSON")))
        })
    }

    pub fn raw_array(&self, key: &str) -> Option<(Bytes, usize)> {
        match self.fields.iter().find(|(k, _)| k == key)?.1 {
            FieldSlot::Raw { ref range, array_len: Some(len) } => Some((self.retained_slice(range), len)),
            _ => None,
        }
    }

    pub fn raw_string(&self, key: &str) -> Option<Bytes> {
        match self.fields.iter().find(|(k, _)| k == key)?.1 {
            FieldSlot::Raw { ref range, .. } if self.raw[range.start] == b'"' => Some(self.retained_slice(range)),
            _ => None,
        }
    }

    fn retained_slice(&self, range: &Range<usize>) -> Bytes {
        if self.raw.len() - range.len() > 4096 {
            // History can outlive the request. Don't retain a large unrelated field
            // just because the reply references a small slice in the same allocation.
            Bytes::copy_from_slice(&self.raw[range.clone()])
        } else {
            self.raw.slice(range.clone())
        }
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        self.fields.iter().find(|(k, _)| k == key).map(|(_, slot)| self.value(slot))
    }

    pub fn project(&self, mut include: impl FnMut(&str) -> bool) -> Value {
        Value::Object(self.fields.iter().filter(|(k, _)| include(k)).map(|(k, v)| (k.clone(), self.value(v))).collect())
    }

    /// Keep the positions of deferred keys while running existing provider preparation.
    pub fn with_deferred(&self, deferred: &[&str]) -> Value {
        Value::Object(
            self.fields
                .iter()
                .map(|(k, v)| {
                    let value = if deferred.contains(&k.as_str()) { Value::Null } else { self.value(v) };
                    (k.clone(), value)
                })
                .collect(),
        )
    }

    pub fn serialize_prepared(&self, prepared: &Value, deferred: &[&str]) -> Bytes {
        let map = prepared.as_object().expect("native preparation returns an object");
        encode(
            map.iter().map(|(k, v)| (k.as_str(), deferred.contains(&k.as_str()).then(|| self.raw(k)).flatten(), v)),
            self.raw.len(),
        )
    }

    pub fn into_value(self) -> Value {
        Value::Object(
            self.fields
                .into_iter()
                .map(|(key, slot)| {
                    let value = match slot {
                        FieldSlot::Raw { range, .. } => {
                            serde_json::from_slice(&self.raw[range]).expect("validated JSON")
                        }
                        FieldSlot::Parsed(value) => value,
                    };
                    (key, value)
                })
                .collect(),
        )
    }

    fn value(&self, slot: &FieldSlot) -> Value {
        match slot {
            FieldSlot::Raw { range, .. } => serde_json::from_slice(&self.raw[range.clone()]).expect("validated JSON"),
            FieldSlot::Parsed(value) => value.clone(),
        }
    }

    pub fn insert(&mut self, key: &str, value: Value) {
        if let Some((_, slot)) = self.fields.iter_mut().find(|(name, _)| name == key) {
            *slot = FieldSlot::Parsed(value);
        } else {
            self.fields.push((key.to_owned(), FieldSlot::Parsed(value)));
        }
    }

    #[cfg(test)]
    pub fn remove(&mut self, key: &str) {
        if let Some(index) = self.fields.iter().position(|(name, _)| name == key) {
            self.fields.swap_remove(index);
        }
    }

    /// Exact compact length, including any updated or removed routing fields.
    pub fn compact_len(&self) -> usize {
        2 + self.fields.len().saturating_sub(1)
            + self
                .fields
                .iter()
                .map(|(key, value)| {
                    json_len(key)
                        + 1
                        + match value {
                            FieldSlot::Raw { range, .. } => range.len(),
                            FieldSlot::Parsed(value) => json_len(value),
                        }
                })
                .sum::<usize>()
    }

    #[cfg(test)]
    fn serialize_to_bytes(&self) -> Bytes {
        encode(
            self.fields.iter().map(|(k, v)| match v {
                FieldSlot::Raw { range, .. } => {
                    (k.as_str(), Some(std::str::from_utf8(&self.raw[range.clone()]).unwrap()), &Value::Null)
                }
                FieldSlot::Parsed(value) => (k.as_str(), None, value),
            }),
            self.raw.len(),
        )
    }
}

fn encode<'a>(fields: impl Iterator<Item = (&'a str, Option<&'a str>, &'a Value)>, original_len: usize) -> Bytes {
    let mut out = Vec::with_capacity(original_len.saturating_add(256));
    out.push(b'{');
    for (i, (key, raw, value)) in fields.enumerate() {
        if i != 0 {
            out.push(b',');
        }
        serde_json::to_writer(&mut out, key).expect("a JSON key serializes to memory");
        out.push(b':');
        if let Some(raw) = raw {
            out.extend_from_slice(raw.as_bytes());
        } else {
            serde_json::to_writer(&mut out, value).expect("a JSON value serializes to memory");
        }
    }
    out.push(b'}');
    out.into()
}

fn json_len(value: &(impl serde::Serialize + ?Sized)) -> usize {
    #[derive(Default)]
    struct Counter(usize);
    impl Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter::default();
    serde_json::to_writer(&mut counter, value).expect("counting JSON cannot fail");
    counter.0
}

type Index = (Vec<(String, FieldSlot)>, Vec<Range<usize>>);

fn index(text: &str) -> Option<Index> {
    let mut scan = Scanner::new(text);
    scan.space()?;
    scan.eat(b'{')?;
    scan.space()?;
    let mut fields: Vec<(String, FieldSlot)> = Vec::new();
    if scan.peek() != Some(b'}') {
        loop {
            let key = scan.key()?;
            let start = scan.compact_pos();
            let array_len = scan.value(1)?;
            let slot = FieldSlot::Raw { range: start..scan.compact_pos(), array_len };
            if let Some((_, old)) = fields.iter_mut().find(|(k, _)| k == key) {
                *old = slot;
            } else {
                if fields.len() == 64 {
                    return None;
                }
                fields.push((key.to_owned(), slot));
            }
            scan.space()?;
            if scan.eat(b',').is_none() {
                break;
            }
            scan.space()?;
        }
    }
    scan.eat(b'}')?;
    scan.space()?;
    (scan.pos == text.len()).then_some((fields, scan.spaces))
}

struct Scanner<'a> {
    text: &'a str,
    pos: usize,
    skipped: usize,
    spaces: Vec<Range<usize>>,
}

impl<'a> Scanner<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, pos: 0, skipped: 0, spaces: Vec::new() }
    }

    fn compact_pos(&self) -> usize {
        self.pos - self.skipped
    }

    fn space(&mut self) -> Option<()> {
        let start = self.pos;
        while matches!(self.peek(), Some(b' ' | b'\r' | b'\t' | b'\n')) {
            self.pos += 1;
        }
        if self.pos != start {
            if self.spaces.len() == 4096 {
                return None;
            }
            self.spaces.push(start..self.pos);
            self.skipped += self.pos - start;
        }
        Some(())
    }

    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.pos).copied()
    }

    fn eat(&mut self, byte: u8) -> Option<()> {
        (self.peek()? == byte).then(|| self.pos += 1)
    }

    fn literal(&mut self, text: &str) -> Option<()> {
        self.text.as_bytes().get(self.pos..)?.starts_with(text.as_bytes()).then(|| self.pos += text.len())
    }

    fn key(&mut self) -> Option<&'a str> {
        self.eat(b'"')?;
        let start = self.pos;
        let quote = string_special(&self.text.as_bytes()[start..])? + start;
        self.pos = quote;
        self.eat(b'"')?;
        let key = &self.text[start..quote];
        if matches!(key, "$serde_json::private::RawValue" | "$serde_json::private::Number") {
            return None;
        }
        self.space()?;
        self.eat(b':')?;
        self.space()?;
        Some(key)
    }

    fn value(&mut self, depth: usize) -> Option<Option<usize>> {
        // Leave the boundary cases to serde_json's own recursion counter.
        if depth >= 127 {
            return None;
        }
        match self.peek()? {
            b'"' => self.string()?,
            b'{' => self.object(depth)?,
            b'[' => return self.array(depth).map(Some),
            b't' => self.literal("true")?,
            b'f' => self.literal("false")?,
            b'n' => self.literal("null")?,
            b'-' | b'0'..=b'9' => self.number()?,
            _ => return None,
        }
        Some(None)
    }

    fn string(&mut self) -> Option<()> {
        self.eat(b'"')?;
        loop {
            self.pos += string_special(&self.text.as_bytes()[self.pos..])?;
            match self.peek()? {
                b'"' => return self.eat(b'"'),
                b'\\' => {
                    self.pos += 1;
                    // These are the short escapes emitted by serde_json. Other
                    // escapes may change the wire bytes or hide literal markers.
                    if !matches!(self.peek()?, b'"' | b'\\' | b'b' | b'f' | b'n' | b'r' | b't') {
                        return None;
                    }
                    self.pos += 1;
                }
                _ => return None,
            }
        }
    }

    fn number(&mut self) -> Option<()> {
        let token_start = self.pos;
        let negative = self.eat(b'-').is_some();
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        let digits = self.pos - start;
        if (1..=18).contains(&digits)
            && (self.text.as_bytes()[start] != b'0' || (digits == 1 && !negative))
            && !matches!(self.peek(), Some(b'.' | b'e' | b'E'))
        {
            return Some(());
        }
        while matches!(self.peek(), Some(b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')) {
            self.pos += 1;
        }
        let token = &self.text[token_start..self.pos];
        let number: serde_json::Number = serde_json::from_str(token).ok()?;
        let mut encoded = [0; 32];
        let mut writer = &mut encoded[..];
        serde_json::to_writer(&mut writer, &number).ok()?;
        let remaining = writer.len();
        (encoded[..encoded.len() - remaining] == *token.as_bytes()).then_some(())
    }

    fn array(&mut self, depth: usize) -> Option<usize> {
        self.eat(b'[')?;
        self.space()?;
        if self.eat(b']').is_some() {
            return Some(0);
        }
        let mut len = 0;
        loop {
            self.value(depth + 1)?;
            len += 1;
            self.space()?;
            if self.eat(b',').is_none() {
                break;
            }
            self.space()?;
        }
        self.eat(b']')?;
        Some(len)
    }

    fn object(&mut self, depth: usize) -> Option<()> {
        self.eat(b'{')?;
        self.space()?;
        if self.eat(b'}').is_some() {
            return Some(());
        }
        // Most wire objects have only a few fields. Bound the scratch space and
        // let serde_json handle larger objects and duplicate keys.
        let mut keys = [""; 12];
        let mut len = 0;
        loop {
            let key = self.key()?;
            if keys[..len].contains(&key) {
                return None;
            }
            *keys.get_mut(len)? = key;
            len += 1;
            self.value(depth + 1)?;
            self.space()?;
            if self.eat(b',').is_none() {
                break;
            }
            self.space()?;
        }
        self.eat(b'}')
    }
}

/// Find a quote, backslash or unescaped control byte. Ordinary string content,
/// including already-validated UTF-8, can be skipped eight bytes at a time.
fn string_special(bytes: &[u8]) -> Option<usize> {
    const LOW: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let has_zero = |word: u64| word.wrapping_sub(LOW) & !word & HIGH != 0;
    let (words, tail) = bytes.as_chunks::<8>();
    for (i, word) in words.iter().enumerate() {
        let n = u64::from_ne_bytes(*word);
        if has_zero(n ^ (LOW * u64::from(b'"'))) || has_zero(n ^ (LOW * u64::from(b'\\'))) || has_zero(n & (LOW * 0xe0))
        {
            return word.iter().position(|&b| b < 0x20 || matches!(b, b'"' | b'\\')).map(|j| i * 8 + j);
        }
    }
    tail.iter().position(|&b| b < 0x20 || matches!(b, b'"' | b'\\')).map(|i| words.len() * 8 + i)
}

/// Direct children of a validated canonical JSON object.
pub fn object_fields(text: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut scan = Scanner::new(text);
    let _ = scan.eat(b'{');
    let object = text.starts_with('{');
    std::iter::from_fn(move || {
        if !object {
            return None;
        }
        let key = scan.key()?;
        let start = scan.pos;
        scan.value(1)?;
        let value = &text[start..scan.pos];
        let _ = scan.eat(b',');
        Some((key, value))
    })
}

/// Direct children of a validated canonical JSON array.
pub fn array_items(text: &str) -> impl Iterator<Item = &str> {
    let mut scan = Scanner::new(text);
    let _ = scan.eat(b'[');
    let array = text.starts_with('[');
    std::iter::from_fn(move || {
        if !array {
            return None;
        }
        let start = scan.pos;
        scan.value(1)?;
        let value = &text[start..scan.pos];
        let _ = scan.eat(b',');
        Some(value)
    })
}

pub fn object_field<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    object_fields(text).find_map(|(key, value)| (key == name).then_some(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    fn agrees(wire: &[u8]) {
        let baseline = serde_json::from_slice::<Value>(wire);
        let lazy = LazyBody::parse(Bytes::copy_from_slice(wire));
        match baseline {
            Ok(value) if value.is_object() => {
                let lazy = lazy.expect("serde_json accepted an object");
                let compact = serde_json::to_vec(&value).unwrap();
                assert_eq!(lazy.compact_len(), compact.len());
                assert_eq!(lazy.serialize_to_bytes(), compact);
                assert_eq!(lazy.into_value(), value);
            }
            Ok(_) => assert!(lazy.is_err(), "non-object"),
            Err(error) => assert_eq!(lazy.err().expect("invalid JSON").to_string(), error.to_string()),
        }
    }

    #[test]
    fn exact_validation_and_reencoding_follow_value() {
        for text in [
            r#"{"key":"\u2014","ascii":"\u006d","slash":"\/"}"#,
            r#"{"x":"\uD800"}"#,
            r#"{"x":"\uDC00"}"#,
            r#"{"x":"\uD83E\uDD80"}"#,
            r#"{"x":1e400}"#,
            r#"{"x":-0}"#,
            r#"{"x":0.5,"y":18446744073709551615,"z":1e-06}"#,
            r#"{"x":1,"y":false,"x":2}"#,
            r#"{"x":{"one":0,"two":1,"one":3}}"#,
            r#"{"x":{"$serde_json::private::RawValue":"{\"other\":2}"}}"#,
            r#"{"$serde_json::private::RawValue":"1"}"#,
            r#"{"x":"nul\u0000","y":"escape\\\n\t","long":"0123456789 café 🦀"}"#,
            r#"{"x":{},}"#,
            r#"{"x":[1,]}"#,
            r#"{"x":0001}"#,
            r#"{"x":1 2}"#,
            r#"{"x":true} {"y":false}"#,
            r#"[]"#,
            "\r\n { \"model\" : \"claude\", \"messages\" : [ { \"content\" : \" a b \\n c \" } ] } \t",
        ] {
            agrees(text.as_bytes());
        }
        agrees(b"{\"x\":\"\xff\"}");
        for depth in 123..=132 {
            let text = format!("{{\"nested\":{}0{}}}", "[".repeat(depth), "]".repeat(depth));
            agrees(text.as_bytes());
        }
    }

    #[test]
    fn raw_slots_and_edits_keep_index_map_order() {
        let mut lazy = LazyBody::parse(Bytes::from_static(br#"{"a":[1,2],"b":true,"c":3,"a":[4,5]}"#)).unwrap();
        assert!(lazy.raw_safe());
        assert_eq!(lazy.raw("a"), Some("[4,5]"));
        let (raw, len) = lazy.raw_array("a").unwrap();
        assert_eq!((raw, len), (Bytes::from_static(b"[4,5]"), 2));
        lazy.insert("b", json!("edited"));
        lazy.insert("d", json!({"nested":"text"}));
        lazy.remove("b");
        assert_eq!(lazy.serialize_to_bytes(), br#"{"a":[4,5],"d":{"nested":"text"},"c":3}"#.as_slice());
        assert_eq!(lazy.compact_len(), lazy.serialize_to_bytes().len());
    }

    #[test]
    fn only_canonical_strings_are_exposed_to_literal_scans() {
        let body = LazyBody::parse(Bytes::from_static(
            br#"{"messages":[{"content":[{"type":"thinking","signature":"real-signature"}]}]}"#,
        ))
        .unwrap();
        assert!(body.raw_safe());
        assert!(!body.raw("messages").unwrap().contains("cpx-"));
        let body = LazyBody::parse(Bytes::from_static(
            br#"{"messages":[{"content":[{"type":"thinking","signature":"c\u0070x-foreign"}]}]}"#,
        ))
        .unwrap();
        assert!(!body.raw_safe());
        assert_eq!(body.into_value()["messages"][0]["content"][0]["signature"], "cpx-foreign");
    }

    fn values() -> impl Strategy<Value = Value> {
        prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            any::<i64>().prop_map(Value::from),
            any::<f64>().prop_map(Value::from),
            any::<String>().prop_map(Value::String),
        ]
        .prop_recursive(4, 48, 5, |value| {
            prop_oneof![
                proptest::collection::vec(value.clone(), 0..5).prop_map(Value::Array),
                proptest::collection::vec((any::<String>(), value), 0..5)
                    .prop_map(|pairs| Value::Object(pairs.into_iter().collect())),
            ]
        })
    }

    proptest! {
        #[test]
        fn compact_and_pretty_objects_match_serde_json(fields in proptest::collection::vec((any::<String>(), values()), 0..9)) {
            let value = Value::Object(fields.into_iter().collect());
            agrees(&serde_json::to_vec(&value).unwrap());
            agrees(&serde_json::to_vec_pretty(&value).unwrap());
        }

        #[test]
        fn mutations_of_json_have_the_same_errors_or_value(
            value in values(),
            index in any::<usize>(),
            byte in any::<u8>(),
        ) {
            let mut wire = serde_json::to_vec(&json!({"p": value, "n": [null, true]})).unwrap();
            let index = index % wire.len();
            wire[index] = byte;
            agrees(&wire);
        }
    }
}
