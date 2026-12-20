use anyhow::{bail, Result};
use core_graphics::event::{CGEventFlags, CGKeyCode};

/// Parsed key combination ready to post as macOS `CGEvent`s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyCombo {
    pub keycode: CGKeyCode,
    pub flags: CGEventFlags,
}

/// Parse a key combo string such as `"return"`, `"cmd+l"`, or `"cmd+shift+t"`.
///
/// Unknown key names return an error naming the unrecognized token.
pub fn parse_key_combo(combo: &str) -> Result<KeyCombo> {
    let trimmed = combo.trim();
    if trimmed.is_empty() {
        bail!("empty key combo");
    }

    let mut flags = CGEventFlags::CGEventFlagNull;
    let mut keycode: Option<CGKeyCode> = None;

    for raw_part in trimmed.split('+') {
        let part = raw_part.trim();
        if part.is_empty() {
            bail!("invalid key combo `{combo}`: empty key segment");
        }
        let lower = part.to_ascii_lowercase();
        match lower.as_str() {
            "cmd" | "command" | "meta" | "super" => flags |= CGEventFlags::CGEventFlagCommand,
            "shift" => flags |= CGEventFlags::CGEventFlagShift,
            "opt" | "option" | "alt" => flags |= CGEventFlags::CGEventFlagAlternate,
            "ctrl" | "control" => flags |= CGEventFlags::CGEventFlagControl,
            "fn" => flags |= CGEventFlags::CGEventFlagSecondaryFn,
            "plus" => {
                if keycode.is_some() {
                    bail!("multiple non-modifier keys in combo `{combo}` (extra key: `{part}`)");
                }
                flags |= CGEventFlags::CGEventFlagShift;
                keycode = Some(0x18); // '=' key + Shift
            }
            _ => {
                let code = lookup_keycode(&lower)
                    .ok_or_else(|| anyhow::anyhow!("unknown key `{part}` in combo `{combo}`"))?;
                if keycode.is_some() {
                    bail!("multiple non-modifier keys in combo `{combo}` (extra key: `{part}`)");
                }
                keycode = Some(code);
            }
        }
    }

    let keycode = keycode.ok_or_else(|| {
        anyhow::anyhow!("key combo `{combo}` contains only modifiers and no primary key")
    })?;

    Ok(KeyCombo { keycode, flags })
}

/// Look up a macOS ANSI virtual keycode (`CGKeyCode`) by lowercase key name.
fn lookup_keycode(name: &str) -> Option<CGKeyCode> {
    let code: CGKeyCode = match name {
        // Control & whitespace keys
        "return" | "enter" => 0x24,
        "escape" | "esc" => 0x35,
        "tab" => 0x30,
        "space" => 0x31,
        "delete" | "backspace" => 0x33,
        "forward_delete" | "forwarddelete" | "del" => 0x75,

        // Navigation
        "up" => 0x7E,
        "down" => 0x7D,
        "left" => 0x7B,
        "right" => 0x7C,
        "home" => 0x73,
        "end" => 0x77,
        "pageup" | "page_up" => 0x74,
        "pagedown" | "page_down" => 0x79,

        // Function keys
        "f1" => 0x7A,
        "f2" => 0x78,
        "f3" => 0x63,
        "f4" => 0x76,
        "f5" => 0x60,
        "f6" => 0x61,
        "f7" => 0x62,
        "f8" => 0x64,
        "f9" => 0x65,
        "f10" => 0x6D,
        "f11" => 0x67,
        "f12" => 0x6F,

        // Letters (US ANSI layout)
        "a" => 0x00,
        "s" => 0x01,
        "d" => 0x02,
        "f" => 0x03,
        "h" => 0x04,
        "g" => 0x05,
        "z" => 0x06,
        "x" => 0x07,
        "c" => 0x08,
        "v" => 0x09,
        "b" => 0x0B,
        "q" => 0x0C,
        "w" => 0x0D,
        "e" => 0x0E,
        "r" => 0x0F,
        "y" => 0x10,
        "t" => 0x11,
        "o" => 0x1F,
        "u" => 0x20,
        "i" => 0x22,
        "p" => 0x23,
        "l" => 0x25,
        "j" => 0x26,
        "k" => 0x28,
        "n" => 0x2D,
        "m" => 0x2E,

        // Digits
        "1" => 0x12,
        "2" => 0x13,
        "3" => 0x14,
        "4" => 0x15,
        "6" => 0x16,
        "5" => 0x17,
        "9" => 0x19,
        "7" => 0x1A,
        "8" => 0x1C,
        "0" => 0x1D,

        // Common punctuation (US ANSI layout)
        "-" | "minus" => 0x1B,
        "=" | "equal" | "equals" => 0x18,
        "[" | "leftbracket" | "lbracket" => 0x21,
        "]" | "rightbracket" | "rbracket" => 0x1E,
        "\\" | "backslash" => 0x2A,
        ";" | "semicolon" => 0x29,
        "'" | "quote" | "apostrophe" => 0x27,
        "," | "comma" => 0x2B,
        "." | "period" | "dot" => 0x2F,
        "/" | "slash" => 0x2C,
        "`" | "grave" | "backtick" => 0x32,

        _ => return None,
    };
    Some(code)
}

/// Map a character to its US ANSI macOS virtual keycode and whether Shift is required.
///
/// Returns `None` for characters without a direct US ANSI key mapping (e.g. accented
/// characters, emoji, or non-Latin scripts).
pub fn char_to_key(c: char) -> Option<(CGKeyCode, bool)> {
    let (base, shift): (&str, bool) = match c {
        'a'..='z'
        | '0'..='9'
        | '-'
        | '='
        | '['
        | ']'
        | '\\'
        | ';'
        | '\''
        | ','
        | '.'
        | '/'
        | '`' => {
            let mut buf = [0u8; 4];
            let key = c.encode_utf8(&mut buf);
            return Some((lookup_keycode(key)?, false));
        }
        'A'..='Z' => {
            let mut buf = [0u8; 4];
            let key = c.to_ascii_lowercase().encode_utf8(&mut buf);
            return Some((lookup_keycode(key)?, true));
        }
        ' ' => ("space", false),
        '\n' => ("return", false),
        '\t' => ("tab", false),
        '~' => ("`", true),
        '!' => ("1", true),
        '@' => ("2", true),
        '#' => ("3", true),
        '$' => ("4", true),
        '%' => ("5", true),
        '^' => ("6", true),
        '&' => ("7", true),
        '*' => ("8", true),
        '(' => ("9", true),
        ')' => ("0", true),
        '_' => ("-", true),
        '+' => ("=", true),
        '{' => ("[", true),
        '}' => ("]", true),
        '|' => ("\\", true),
        ':' => (";", true),
        '"' => ("'", true),
        '<' => (",", true),
        '>' => (".", true),
        '?' => ("/", true),
        _ => return None,
    };
    Some((lookup_keycode(base)?, shift))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_keys() {
        let ret = parse_key_combo("return").unwrap();
        assert_eq!(ret.keycode, 0x24);
        assert_eq!(ret.flags, CGEventFlags::CGEventFlagNull);

        assert_eq!(parse_key_combo("enter").unwrap().keycode, 0x24);
        assert_eq!(parse_key_combo("esc").unwrap().keycode, 0x35);
        assert_eq!(parse_key_combo("escape").unwrap().keycode, 0x35);
        assert_eq!(parse_key_combo("tab").unwrap().keycode, 0x30);
        assert_eq!(parse_key_combo("space").unwrap().keycode, 0x31);
        assert_eq!(parse_key_combo("delete").unwrap().keycode, 0x33);
        assert_eq!(parse_key_combo("backspace").unwrap().keycode, 0x33);
        assert_eq!(parse_key_combo("forward_delete").unwrap().keycode, 0x75);
        assert_eq!(parse_key_combo("up").unwrap().keycode, 0x7E);
        assert_eq!(parse_key_combo("down").unwrap().keycode, 0x7D);
        assert_eq!(parse_key_combo("left").unwrap().keycode, 0x7B);
        assert_eq!(parse_key_combo("right").unwrap().keycode, 0x7C);
        assert_eq!(parse_key_combo("home").unwrap().keycode, 0x73);
        assert_eq!(parse_key_combo("end").unwrap().keycode, 0x77);
        assert_eq!(parse_key_combo("pageup").unwrap().keycode, 0x74);
        assert_eq!(parse_key_combo("pagedown").unwrap().keycode, 0x79);
        assert_eq!(parse_key_combo("f1").unwrap().keycode, 0x7A);
        assert_eq!(parse_key_combo("f12").unwrap().keycode, 0x6F);
    }

    #[test]
    fn parses_modifier_combos_and_aliases() {
        let combo = parse_key_combo("cmd+shift+t").unwrap();
        assert_eq!(combo.keycode, 0x11);
        assert_eq!(
            combo.flags,
            CGEventFlags::CGEventFlagCommand | CGEventFlags::CGEventFlagShift
        );

        let combo2 = parse_key_combo("Command + Option + Ctrl + Fn + K").unwrap();
        assert_eq!(combo2.keycode, 0x28);
        assert_eq!(
            combo2.flags,
            CGEventFlags::CGEventFlagCommand
                | CGEventFlags::CGEventFlagAlternate
                | CGEventFlags::CGEventFlagControl
                | CGEventFlags::CGEventFlagSecondaryFn
        );

        let alt = parse_key_combo("alt+space").unwrap();
        assert_eq!(alt.keycode, 0x31);
        assert_eq!(alt.flags, CGEventFlags::CGEventFlagAlternate);

        let meta = parse_key_combo("meta+c").unwrap();
        assert_eq!(meta.keycode, 0x08);
        assert_eq!(meta.flags, CGEventFlags::CGEventFlagCommand);

        let sup = parse_key_combo("super+v").unwrap();
        assert_eq!(sup.keycode, 0x09);
        assert_eq!(sup.flags, CGEventFlags::CGEventFlagCommand);
    }

    #[test]
    fn parses_letters_digits_and_punctuation() {
        for ch in 'a'..='z' {
            assert!(parse_key_combo(&ch.to_string()).is_ok(), "missing {ch}");
        }
        for ch in '0'..='9' {
            assert!(parse_key_combo(&ch.to_string()).is_ok(), "missing {ch}");
        }
        for p in [
            "-", "=", "[", "]", "\\", ";", "'", ",", ".", "/", "`", "plus",
        ] {
            assert!(parse_key_combo(p).is_ok(), "missing {p}");
        }
    }

    #[test]
    fn rejects_unknown_and_malformed_combos() {
        let err = parse_key_combo("cmd+hyperkey").unwrap_err().to_string();
        assert!(
            err.contains("hyperkey"),
            "error should name unknown key: {err}"
        );

        assert!(parse_key_combo("").is_err());
        assert!(parse_key_combo("cmd+shift").is_err());
        assert!(parse_key_combo("a+b").is_err());
        assert!(parse_key_combo("cmd+").is_err());
    }

    #[test]
    fn maps_us_ansi_chars_to_keys() {
        assert_eq!(char_to_key('a'), Some((0x00, false)));
        assert_eq!(char_to_key('A'), Some((0x00, true)));
        assert_eq!(char_to_key('7'), Some((0x1A, false)));
        assert_eq!(char_to_key('*'), Some((0x1C, true)));
        assert_eq!(char_to_key('\n'), Some((0x24, false)));
        assert_eq!(char_to_key('\t'), Some((0x30, false)));
        assert_eq!(char_to_key(' '), Some((0x31, false)));
        assert_eq!(char_to_key('é'), None);
        assert_eq!(char_to_key('🚀'), None);

        for ch in 'a'..='z' {
            let (code, shift) = char_to_key(ch).expect("lowercase letter mapped");
            assert!(!shift, "{ch} should not require shift");
            assert_eq!(char_to_key(ch.to_ascii_uppercase()), Some((code, true)));
        }
        for (ch, expected) in [
            ('0', (0x1D, false)),
            ('1', (0x12, false)),
            ('2', (0x13, false)),
            ('3', (0x14, false)),
            ('4', (0x15, false)),
            ('5', (0x17, false)),
            ('6', (0x16, false)),
            ('7', (0x1A, false)),
            ('8', (0x1C, false)),
            ('9', (0x19, false)),
        ] {
            assert_eq!(char_to_key(ch), Some(expected), "digit {ch}");
        }

        let symbols: [(char, (CGKeyCode, bool)); 32] = [
            ('`', (0x32, false)),
            ('~', (0x32, true)),
            ('!', (0x12, true)),
            ('@', (0x13, true)),
            ('#', (0x14, true)),
            ('$', (0x15, true)),
            ('%', (0x17, true)),
            ('^', (0x16, true)),
            ('&', (0x1A, true)),
            ('*', (0x1C, true)),
            ('(', (0x19, true)),
            (')', (0x1D, true)),
            ('-', (0x1B, false)),
            ('_', (0x1B, true)),
            ('=', (0x18, false)),
            ('+', (0x18, true)),
            ('[', (0x21, false)),
            ('{', (0x21, true)),
            (']', (0x1E, false)),
            ('}', (0x1E, true)),
            ('\\', (0x2A, false)),
            ('|', (0x2A, true)),
            (';', (0x29, false)),
            (':', (0x29, true)),
            ('\'', (0x27, false)),
            ('"', (0x27, true)),
            (',', (0x2B, false)),
            ('<', (0x2B, true)),
            ('.', (0x2F, false)),
            ('>', (0x2F, true)),
            ('/', (0x2C, false)),
            ('?', (0x2C, true)),
        ];
        for (ch, expected) in symbols {
            assert_eq!(char_to_key(ch), Some(expected), "symbol {ch}");
        }
    }
}
