use std::fmt;
use std::ops::BitOr;

use serde::{Deserialize, Serialize};

/// Modifier key bitset for keybinds.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
pub struct Modifiers {
    pub ctrl: bool,
    pub super_key: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Modifiers {
    pub const NONE: Self = Self {
        ctrl: false,
        super_key: false,
        alt: false,
        shift: false,
    };
    pub const CTRL: Self = Self {
        ctrl: true,
        super_key: false,
        alt: false,
        shift: false,
    };
    pub const SUPER: Self = Self {
        ctrl: false,
        super_key: true,
        alt: false,
        shift: false,
    };
    pub const ALT: Self = Self {
        ctrl: false,
        super_key: false,
        alt: true,
        shift: false,
    };
    pub const SHIFT: Self = Self {
        ctrl: false,
        super_key: false,
        alt: false,
        shift: true,
    };

    /// Returns `true` if no modifiers are set.
    pub const fn is_empty(&self) -> bool {
        !self.ctrl && !self.super_key && !self.alt && !self.shift
    }

    /// Returns the union of two modifier sets.
    pub const fn union(self, other: Self) -> Self {
        Self {
            ctrl: self.ctrl || other.ctrl,
            super_key: self.super_key || other.super_key,
            alt: self.alt || other.alt,
            shift: self.shift || other.shift,
        }
    }

    /// Returns `true` if `self` has every modifier present in `other`.
    pub const fn contains(self, other: Self) -> bool {
        (!other.ctrl || self.ctrl)
            && (!other.super_key || self.super_key)
            && (!other.alt || self.alt)
            && (!other.shift || self.shift)
    }
}

impl BitOr for Modifiers {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        self.union(rhs)
    }
}

impl fmt::Display for Modifiers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::with_capacity(4);
        if self.ctrl {
            parts.push("C");
        }
        if self.super_key {
            parts.push("W");
        }
        if self.alt {
            parts.push("A");
        }
        if self.shift {
            parts.push("S");
        }
        f.write_str(&parts.join("-"))
    }
}

/// Phase on which a keybind fires.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TriggerPhase {
    #[default]
    Press,
    Release,
}

/// Parsed and validated key combination (`modifiers` + canonical `keysym`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct KeyCombo {
    pub modifiers: Modifiers,
    pub keysym: String,
}

impl fmt::Display for KeyCombo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.modifiers.is_empty() {
            f.write_str(&self.keysym)
        } else {
            write!(f, "{}-{}", self.modifiers, self.keysym)
        }
    }
}

impl KeyCombo {
    /// Parse a key combination in either dash style (`W-C-S-p`, `C-W-A-comma`)
    /// or plus style (`ctrl+super+alt+a`).
    pub fn parse(input: &str) -> Result<Self, String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err("key combination must not be empty".to_string());
        }

        let has_plus = trimmed.contains('+');
        let has_dash = trimmed.contains('-');
        if has_plus && has_dash {
            return Err(format!(
                "cannot mix `+` and `-` separators in `{trimmed}` (use e.g. `W-C-p` or `super+ctrl+p`)"
            ));
        }

        let tokens: Vec<&str> = if has_plus {
            trimmed.split('+').collect()
        } else if has_dash {
            trimmed.split('-').collect()
        } else {
            vec![trimmed]
        };

        if tokens.iter().any(|tok| tok.trim().is_empty()) {
            return Err(format!("empty segment in key combination `{trimmed}`"));
        }

        let (mod_tokens, key_token) = tokens.split_at(tokens.len() - 1);
        let keysym_raw = key_token[0].trim();

        let mut modifiers = Modifiers::NONE;
        for raw_mod in mod_tokens {
            let token = raw_mod.trim();
            match token.to_ascii_lowercase().as_str() {
                "c" | "ctrl" | "control" => {
                    if modifiers.ctrl {
                        return Err(format!("duplicate `ctrl` modifier in `{trimmed}`"));
                    }
                    modifiers.ctrl = true;
                }
                "w" | "m" | "super" | "mod4" | "logo" | "win" | "meta" => {
                    if modifiers.super_key {
                        return Err(format!("duplicate `super` modifier in `{trimmed}`"));
                    }
                    modifiers.super_key = true;
                }
                "a" | "alt" | "mod1" => {
                    if modifiers.alt {
                        return Err(format!("duplicate `alt` modifier in `{trimmed}`"));
                    }
                    modifiers.alt = true;
                }
                "s" | "shift" => {
                    if modifiers.shift {
                        return Err(format!("duplicate `shift` modifier in `{trimmed}`"));
                    }
                    modifiers.shift = true;
                }
                _ => {
                    return Err(format!(
                        "unknown modifier `{token}` (expected ctrl/C, super/W/M, alt/A, shift/S)"
                    ));
                }
            }
        }

        let keysym = validate_keysym(keysym_raw)?;
        Ok(Self { modifiers, keysym })
    }
}

const NAMED_KEYSYMS: &[&str] = &[
    // Navigation & editing
    "Return",
    "Tab",
    "ISO_Left_Tab",
    "Escape",
    "BackSpace",
    "Delete",
    "Insert",
    "Home",
    "End",
    "Page_Up",
    "Page_Down",
    "Prior",
    "Next",
    "Left",
    "Right",
    "Up",
    "Down",
    "Begin",
    "Clear",
    "Linefeed",
    // Special / control
    "space",
    "Print",
    "Sys_Req",
    "Pause",
    "Break",
    "Menu",
    "Help",
    "Execute",
    "Select",
    "Find",
    "Undo",
    "Redo",
    "Cancel",
    "Multi_key",
    "Mode_switch",
    // Modifier keysyms (for tap/release bindings)
    "Super_L",
    "Super_R",
    "Control_L",
    "Control_R",
    "Alt_L",
    "Alt_R",
    "Shift_L",
    "Shift_R",
    "Meta_L",
    "Meta_R",
    "Hyper_L",
    "Hyper_R",
    "Caps_Lock",
    "Shift_Lock",
    "Num_Lock",
    "Scroll_Lock",
    "ISO_Level3_Shift",
    "ISO_Level5_Shift",
    // Punctuation & symbols
    "comma",
    "period",
    "semicolon",
    "colon",
    "apostrophe",
    "quotedbl",
    "slash",
    "backslash",
    "minus",
    "underscore",
    "equal",
    "plus",
    "bracketleft",
    "bracketright",
    "braceleft",
    "braceright",
    "parenleft",
    "parenright",
    "less",
    "greater",
    "grave",
    "asciitilde",
    "exclam",
    "at",
    "numbersign",
    "dollar",
    "percent",
    "asciicircum",
    "ampersand",
    "asterisk",
    "question",
    "bar",
    "section",
    "degree",
    "plusminus",
    "sterling",
    "yen",
    "EuroSign",
];

const KP_KEYSYMS: &[&str] = &[
    "KP_0",
    "KP_1",
    "KP_2",
    "KP_3",
    "KP_4",
    "KP_5",
    "KP_6",
    "KP_7",
    "KP_8",
    "KP_9",
    "KP_Enter",
    "KP_Space",
    "KP_Tab",
    "KP_Add",
    "KP_Subtract",
    "KP_Multiply",
    "KP_Divide",
    "KP_Decimal",
    "KP_Equal",
    "KP_Separator",
    "KP_Home",
    "KP_Left",
    "KP_Up",
    "KP_Right",
    "KP_Down",
    "KP_Prior",
    "KP_Page_Up",
    "KP_Next",
    "KP_Page_Down",
    "KP_End",
    "KP_Begin",
    "KP_Insert",
    "KP_Delete",
    "KP_F1",
    "KP_F2",
    "KP_F3",
    "KP_F4",
];

fn validate_keysym(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err("keysym must not be empty".to_string());
    }

    if raw.chars().any(char::is_whitespace) {
        return Err(format!("keysym `{raw}` must not contain whitespace"));
    }

    // Single ASCII alphanumeric character (`a`..`z`, `A`..`Z`, `0`..`9`), preserving case.
    if raw.len() == 1 {
        let ch = raw.as_bytes()[0];
        if ch.is_ascii_alphanumeric() {
            return Ok(raw.to_string());
        }
        return Err(format!(
            "unsupported single-character keysym `{raw}` (use XKB names like `comma`, `period`, `semicolon`, `apostrophe`, `slash`)"
        ));
    }

    // Function keys F1..=F35.
    if let Some(rest) = raw.strip_prefix('F').or_else(|| raw.strip_prefix('f')) {
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(num) = rest.parse::<u8>() {
                if (1..=35).contains(&num) {
                    return Ok(format!("F{num}"));
                }
            }
            return Err(format!(
                "function key `{raw}` out of supported range `F1`..=`F35`"
            ));
        }
    }

    // XF86 media / hardware keysyms.
    if raw.len() > 4 && raw[..4].eq_ignore_ascii_case("XF86") {
        let suffix = &raw[4..];
        let mut chars = suffix.chars();
        if let Some(first) = chars.next() {
            if first.is_ascii_alphabetic() && chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Ok(format!("XF86{suffix}"));
            }
        }
        return Err(format!("invalid XF86 keysym `{raw}`"));
    }

    // XKB Unicode keysym (`U` + 4..=6 hex digits).
    if let Some(hex) = raw.strip_prefix('U').or_else(|| raw.strip_prefix('u')) {
        if (4..=6).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(format!("U{}", hex.to_ascii_uppercase()));
        }
    }

    // Keypad keysyms (`KP_*`).
    for &canonical in KP_KEYSYMS {
        if raw.eq_ignore_ascii_case(canonical) {
            return Ok(canonical.to_string());
        }
    }

    // Curated standard XKB named keysyms (normalized to canonical casing).
    for &canonical in NAMED_KEYSYMS {
        if raw.eq_ignore_ascii_case(canonical) {
            return Ok(canonical.to_string());
        }
    }

    Err(format!("unknown or invalid keysym `{raw}`"))
}
