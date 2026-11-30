//! Schema patterns, written for JavaScript's RegExp with the `u` flag, compiled
//! to mean the same in the regex crate. Both read code points, so `^.$` takes an
//! emoji in each. Without the rewrites, its `\s`, `\d`, `\w` and `\b` read
//! Unicode, its `.` takes `\r`, U+2028 and U+2029, and it refuses `\u`, `\c`,
//! `[^]` and `[]`. What the `u` flag rejects, such as an escaped letter without
//! a meaning or a lone brace, does not compile here either, so it fails every
//! value as it does in JavaScript. The regex crate has no back references or
//! lookaround, so a pattern with one fails closed.

use regex::Regex;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

const SPACES: &str =
    r"\t\n\x0B\f\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";
const NOT_SPACES: &str = r"\x00-\x08\x0E-\x1F\x21-\x{9F}\x{A1}-\x{167F}\x{1681}-\x{1FFF}\x{200B}-\x{2027}\x{202A}-\x{202E}\x{2030}-\x{205E}\x{2060}-\x{2FFF}\x{3001}-\x{FEFE}\x{FF00}-\x{10FFFF}";
const NOT_DIGITS: &str = r"\x00-\x2F\x3A-\x{10FFFF}";
const NOT_WORD: &str = r"\x00-\x2F\x3A-\x40\x5B-\x5E\x60\x7B-\x{10FFFF}";
const CACHE_LIMIT: usize = 4096;

fn cache() -> &'static Mutex<HashMap<String, Option<Regex>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<Regex>>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The pattern compiled, or None when the regex crate cannot compile it.
pub(crate) fn compile(source: &str) -> Option<Regex> {
    if let Some(cached) = cache()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(source)
    {
        return cached.clone();
    }
    let compiled = translate(source).and_then(|pattern| Regex::new(&pattern).ok());
    let mut cache = cache().lock().unwrap_or_else(|error| error.into_inner());
    if cache.len() < CACHE_LIMIT {
        cache.insert(source.to_string(), compiled.clone());
    }
    compiled
}

fn quantifier_end(chars: &[char], start: usize) -> Option<usize> {
    let mut index = start + 1;
    while index < chars.len() && chars[index].is_ascii_digit() {
        index += 1;
    }
    if index == start + 1 || index >= chars.len() {
        return None;
    }
    if chars[index] == '}' {
        return Some(index);
    }
    if chars[index] != ',' {
        return None;
    }
    index += 1;
    while index < chars.len() && chars[index].is_ascii_digit() {
        index += 1;
    }
    (index < chars.len() && chars[index] == '}').then_some(index)
}

fn hex(chars: &[char], start: usize, count: usize) -> Option<u32> {
    let digits: String = chars.get(start..start + count)?.iter().collect();
    (digits.len() == count && digits.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| u32::from_str_radix(&digits, 16).ok())
        .flatten()
}

/// Characters the `u` flag lets an escape name as themselves, besides `-` in a class.
const SYNTAX: &str = r"^$\.*+?()[]{}|/";

/// What a class's last item is, which a dash can make the low end of a range.
#[derive(Clone, Copy, PartialEq)]
enum Atom {
    None,
    Character,
    ClassEscape,
}

/// The items of a class, which refuse a range bounded by a class such as `\d`, as `u` does.
struct ClassItems {
    last: Atom,
    range_pending: bool,
}

impl ClassItems {
    fn new() -> Self {
        Self {
            last: Atom::None,
            range_pending: false,
        }
    }

    fn item(&mut self, atom: Atom) -> Option<()> {
        if self.range_pending {
            if atom == Atom::ClassEscape || self.last == Atom::ClassEscape {
                return None;
            }
            self.last = Atom::None;
            self.range_pending = false;
        } else {
            self.last = atom;
        }
        Some(())
    }
}

/// JavaScript's pattern in the regex crate's syntax, or None for one the `u` flag rejects or that cannot mean the same.
pub(crate) fn translate(source: &str) -> Option<String> {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::new();
    let mut in_class = false;
    let mut items = ClassItems::new();
    let mut index = 0;
    while index < chars.len() {
        let current = chars[index];
        if current == '\\' {
            let code = *chars.get(index + 1)?;
            index += 2;
            if in_class {
                items.item(if "dDwWsS".contains(code) {
                    Atom::ClassEscape
                } else {
                    Atom::Character
                })?;
            }
            match code {
                'd' => out.push_str(if in_class { "0-9" } else { "[0-9]" }),
                'D' => out.push_str(&if in_class {
                    NOT_DIGITS.to_string()
                } else {
                    "[^0-9]".to_string()
                }),
                'w' => out.push_str(if in_class {
                    "A-Za-z0-9_"
                } else {
                    "[A-Za-z0-9_]"
                }),
                'W' => out.push_str(&if in_class {
                    NOT_WORD.to_string()
                } else {
                    "[^A-Za-z0-9_]".to_string()
                }),
                's' => out.push_str(&if in_class {
                    SPACES.to_string()
                } else {
                    format!("[{SPACES}]")
                }),
                'S' => out.push_str(&if in_class {
                    NOT_SPACES.to_string()
                } else {
                    format!("[^{SPACES}]")
                }),
                'v' => out.push_str(r"\x0B"),
                'b' => out.push_str(if in_class { r"\x08" } else { r"(?-u:\b)" }),
                'B' if in_class => return None,
                'B' => out.push_str(r"(?-u:\B)"),
                'n' | 'r' | 't' | 'f' => {
                    out.push('\\');
                    out.push(code);
                }
                'u' => {
                    let mut value = match hex(&chars, index, 4) {
                        Some(value) => {
                            index += 4;
                            value
                        }
                        None if chars.get(index) == Some(&'{') => {
                            // A code point, as `u` writes one beyond U+FFFF.
                            let finish = chars[index..].iter().position(|c| *c == '}')? + index;
                            let value = hex(&chars, index + 1, finish - index - 1)
                                .filter(|_| finish > index + 1)?;
                            index = finish + 1;
                            value
                        }
                        None => return None,
                    };
                    if (0xD800..=0xDBFF).contains(&value)
                        && chars.get(index) == Some(&'\\')
                        && chars.get(index + 1) == Some(&'u')
                    {
                        // A surrogate pair is one character, as JavaScript reads the two units together.
                        if let Some(low) =
                            hex(&chars, index + 2, 4).filter(|low| (0xDC00..=0xDFFF).contains(low))
                        {
                            value = 0x10000 + ((value - 0xD800) << 10) + (low - 0xDC00);
                            index += 6;
                        }
                    }
                    // A lone surrogate is no character in Rust's strings, so the pattern cannot mean what it says.
                    char::from_u32(value)?;
                    out.push_str(&format!(r"\x{{{value:X}}}"));
                }
                'x' => {
                    let value = hex(&chars, index, 2)?;
                    index += 2;
                    out.push_str(&format!(r"\x{{{value:X}}}"));
                }
                'c' => {
                    let letter = chars
                        .get(index)
                        .filter(|letter| letter.is_ascii_alphabetic())?;
                    index += 1;
                    out.push_str(&format!(r"\x{{{:X}}}", (*letter as u32) % 32));
                }
                '0' if chars.get(index).is_some_and(|next| next.is_ascii_digit()) => return None,
                '0' => out.push_str(r"\x00"),
                // A back reference, which the regex crate does not have.
                '1'..='9' => return None,
                _ if SYNTAX.contains(code) || (in_class && code == '-') => {
                    out.push('\\');
                    out.push(code);
                }
                // `u` rejects an escape without a meaning, such as `\a` or `\-` outside a class.
                _ => return None,
            }
            continue;
        }
        if in_class {
            if current == ']' {
                in_class = false;
                out.push(']');
                index += 1;
                continue;
            }
            if current == '-'
                && items.last != Atom::None
                && !items.range_pending
                && chars.get(index + 1).is_some_and(|next| *next != ']')
            {
                items.range_pending = true;
            } else {
                items.item(Atom::Character)?;
            }
            match current {
                // The regex crate nests classes on [ and sets them on &&, -- and ~~, where JavaScript reads the characters.
                '[' | '&' | '~' => {
                    out.push('\\');
                    out.push(current);
                }
                '-' if index > 0 && chars[index - 1] == '-' => out.push_str(r"\-"),
                _ => out.push(current),
            }
            index += 1;
            continue;
        }
        match current {
            '[' => {
                if chars.get(index + 1) == Some(&'^') && chars.get(index + 2) == Some(&']') {
                    // Any character, as JavaScript reads an empty negated class.
                    out.push_str(r"[\x00-\x{10FFFF}]");
                    index += 3;
                    continue;
                }
                if chars.get(index + 1) == Some(&']') {
                    // Nothing, as JavaScript reads an empty class.
                    out.push_str(r"[^\x00-\x{10FFFF}]");
                    index += 2;
                    continue;
                }
                in_class = true;
                items = ClassItems::new();
                out.push('[');
                if chars.get(index + 1) == Some(&'^') {
                    out.push('^');
                    index += 1;
                }
            }
            '.' => out.push_str(r"[^\n\r\x{2028}\x{2029}]"),
            '{' => {
                let finish = quantifier_end(&chars, index)?;
                out.extend(&chars[index..=finish]);
                index = finish;
            }
            '}' | ']' => return None,
            _ => out.push(current),
        }
        index += 1;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_read_as_javascript_reads_them() {
        for (pattern, text, expected) in [
            ("^[A-Z]{2}$", "DE", Some(true)),
            ("^[A-Z]{2}$", "DE\n", Some(false)),
            ("^[A-Z]{2}$", "x\nDE", Some(false)),
            (r"^a\sb$", "a\u{A0}b", Some(true)),
            (r"^a\sb$", "a\u{FEFF}b", Some(true)),
            (r"^a\sb$", "a\u{85}b", Some(false)),
            ("^a{$", "a{", None),
            ("^a{,2}$", "a{,2}", None),
            ("^a.b$", "a\u{85}b", Some(true)),
            ("^a.b$", "a\rb", Some(false)),
            (r"^\h$", "h", None),
            (r"^\-$", "-", None),
            (r"^[a\-]$", "-", Some(true)),
            (r"^[\d-z]$", "-", None),
            (r"^[a-z-\d]$", "-", Some(true)),
            (r"^\u{1F600}$", "\u{1F600}", Some(true)),
            ("^.$", "\u{1F600}", Some(true)),
            (r"^[[:alpha:]]+$", "a]", None),
            (r"^[a&&b]$", "&", Some(true)),
            (r"^[+--]$", ",", Some(true)),
            (r"^\uD83D\uDE00$", "\u{1F600}", Some(true)),
            ("^[^]$", "x", Some(true)),
            ("^[]$", "", Some(false)),
            (r"^\d+$", "١٢", Some(false)),
            (r"^\w+$", "é", Some(false)),
            (r"^\p{L}$", "p{L}", None),
            (r"^\cJ$", "\n", Some(true)),
            (r"^\x41$", "A", Some(true)),
            (r"^\/$", "/", Some(true)),
            (r"\bé", "aé", Some(true)),
            (r"^(a)\1$", "aa", None),
            ("(?<=a)b", "ab", None),
            ("(", "x", None),
            (r"^\uD800$", "x", None),
        ] {
            let compiled = compile(pattern);
            assert_eq!(
                compiled.map(|regex| regex.is_match(text)),
                expected,
                "{pattern} against {text:?}"
            );
        }
    }
}
