//! Just enough JSON to read the input of a hook and to write its answer,
//! since this crate uses only `std`.

use std::iter::Peekable;
use std::str::Chars;

#[derive(Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

/// Nesting deeper than this is refused rather than followed.
const MAX_DEPTH: usize = 64;

impl Json {
    pub fn parse(text: &str) -> Result<Json, String> {
        let mut chars = text.chars().peekable();
        let value = value(&mut chars, 0)?;
        skip_space(&mut chars);
        match chars.next() {
            None => Ok(value),
            Some(c) => Err(format!("unexpected `{c}` after the value")),
        }
    }

    /// The member of an object with this key.
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(members) => members.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::String(text) => Some(text),
            _ => None,
        }
    }
}

/// `text` as a JSON string, quotes included.
pub fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

type Input<'a> = Peekable<Chars<'a>>;

fn skip_space(chars: &mut Input) {
    while chars.next_if(|c| matches!(c, ' ' | '\t' | '\n' | '\r')).is_some() {}
}

fn expect(chars: &mut Input, word: &str) -> Result<(), String> {
    for wanted in word.chars() {
        if chars.next() != Some(wanted) {
            return Err(format!("expected `{word}`"));
        }
    }
    Ok(())
}

fn value(chars: &mut Input, depth: usize) -> Result<Json, String> {
    if depth > MAX_DEPTH {
        return Err("nested too deeply".to_string());
    }
    skip_space(chars);
    match chars.peek().copied() {
        None => Err("unexpected end".to_string()),
        Some('n') => expect(chars, "null").map(|()| Json::Null),
        Some('t') => expect(chars, "true").map(|()| Json::Bool(true)),
        Some('f') => expect(chars, "false").map(|()| Json::Bool(false)),
        Some('"') => string(chars).map(Json::String),
        Some('[') => {
            chars.next();
            let mut items = Vec::new();
            skip_space(chars);
            if chars.next_if_eq(&']').is_some() {
                return Ok(Json::Array(items));
            }
            loop {
                items.push(value(chars, depth + 1)?);
                skip_space(chars);
                match chars.next() {
                    Some(',') => {}
                    Some(']') => return Ok(Json::Array(items)),
                    _ => return Err("expected `,` or `]`".to_string()),
                }
            }
        }
        Some('{') => {
            chars.next();
            let mut members = Vec::new();
            skip_space(chars);
            if chars.next_if_eq(&'}').is_some() {
                return Ok(Json::Object(members));
            }
            loop {
                skip_space(chars);
                let key = string(chars)?;
                skip_space(chars);
                if chars.next() != Some(':') {
                    return Err("expected `:`".to_string());
                }
                members.push((key, value(chars, depth + 1)?));
                skip_space(chars);
                match chars.next() {
                    Some(',') => {}
                    Some('}') => return Ok(Json::Object(members)),
                    _ => return Err("expected `,` or `}`".to_string()),
                }
            }
        }
        Some(c) if c == '-' || c.is_ascii_digit() => {
            let mut text = String::new();
            while let Some(c) =
                chars.next_if(|c| matches!(c, '-' | '+' | '.' | 'e' | 'E') || c.is_ascii_digit())
            {
                text.push(c);
            }
            text.parse().map(Json::Number).map_err(|_| format!("`{text}` is not a number"))
        }
        Some(c) => Err(format!("unexpected `{c}`")),
    }
}

fn hex4(chars: &mut Input) -> Result<u32, String> {
    let mut code = 0;
    for _ in 0..4 {
        let digit = chars.next().and_then(|c| c.to_digit(16)).ok_or("bad \\u escape")?;
        code = code * 16 + digit;
    }
    Ok(code)
}

fn string(chars: &mut Input) -> Result<String, String> {
    if chars.next() != Some('"') {
        return Err("expected a string".to_string());
    }
    let mut out = String::new();
    loop {
        match chars.next() {
            None => return Err("unterminated string".to_string()),
            Some('"') => return Ok(out),
            Some('\\') => match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('/') => out.push('/'),
                Some('b') => out.push('\u{8}'),
                Some('f') => out.push('\u{c}'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('u') => {
                    let mut code = hex4(chars)?;
                    // A pair of surrogates is one character.
                    if (0xD800..0xDC00).contains(&code) {
                        if chars.next() != Some('\\') || chars.next() != Some('u') {
                            return Err("unpaired surrogate".to_string());
                        }
                        let low = hex4(chars)?;
                        if !(0xDC00..0xE000).contains(&low) {
                            return Err("unpaired surrogate".to_string());
                        }
                        code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                    }
                    out.push(char::from_u32(code).ok_or("bad \\u escape")?);
                }
                _ => return Err("bad escape".to_string()),
            },
            Some(c) if (c as u32) < 0x20 => return Err("control character in a string".to_string()),
            Some(c) => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_command_of_a_hook_input() {
        let input = r#"{
            "session_id": "abc", "hook_event_name": "PreToolUse", "tool_name": "Bash",
            "cwd": "C:\\Users\\dev\\repo",
            "tool_input": { "command": "git commit -m \"a\nb\" && echo \u00e9\ud83d\ude00", "timeout": 120000, "run_in_background": false },
            "extra": [1, -2.5e3, null, true, {}, []]
        }"#;
        let json = Json::parse(input).unwrap();
        assert_eq!(json.get("tool_name").and_then(Json::as_str), Some("Bash"));
        assert_eq!(json.get("cwd").and_then(Json::as_str), Some("C:\\Users\\dev\\repo"));
        let command =
            json.get("tool_input").and_then(|input| input.get("command")).and_then(Json::as_str);
        assert_eq!(command, Some("git commit -m \"a\nb\" && echo \u{e9}\u{1f600}"));
        assert_eq!(json.get("missing"), None);
        assert_eq!(json.get("extra").and_then(|e| e.get("x")), None);
    }

    #[test]
    fn refuses_what_is_not_json() {
        for bad in
            ["", "{", "{\"a\":}", "[1,]", "\"open", "{\"a\":1} x", "nul", "\"\\ud83d\"", "{'a':1}"]
        {
            assert!(Json::parse(bad).is_err(), "{bad}");
        }
        let deep = "[".repeat(200) + &"]".repeat(200);
        assert!(Json::parse(&deep).is_err());
    }

    #[test]
    fn a_quoted_string_reads_back_as_itself() {
        for text in ["plain", "a \"quoted\" \\ path", "line\nbreak\ttab\r", "\u{1}\u{1f}", "é😀"]
        {
            assert_eq!(Json::parse(&quote(text)).unwrap(), Json::String(text.to_string()));
        }
    }
}
