//! Key and mouse encoding matching `GhosttyKey` and xterm/Kitty terminal modes.

const MOD_SHIFT: u16 = 1;
const MOD_CTRL: u16 = 2;
const MOD_ALT: u16 = 4;
const MOD_SUPER: u16 = 8;

const CHAR_KEYS: &[(i32, char)] = &[
    (1, '`'),
    (2, '\\'),
    (3, '['),
    (4, ']'),
    (5, ','),
    (16, '='),
    (46, '-'),
    (47, '.'),
    (48, '\''),
    (49, ';'),
    (50, '/'),
    (63, ' '),
];
const FUNC_CSI_KEYS: &[(i32, u16)] = &[
    (68, 3),
    (72, 2),
    (73, 6),
    (74, 5),
    (125, 15),
    (126, 17),
    (127, 18),
    (128, 19),
    (129, 20),
    (130, 21),
    (131, 23),
    (132, 24),
];
const CSI_FINAL_KEYS: &[(i32, char)] = &[
    (69, 'F'),
    (71, 'H'),
    (75, 'B'),
    (76, 'D'),
    (77, 'C'),
    (78, 'A'),
];
const FN14_KEYS: &[(i32, char)] = &[(121, 'P'), (122, 'Q'), (123, 'R'), (124, 'S')];

const fn csi_modifier(mods: u16) -> u16 {
    1 + (mods & MOD_SHIFT) + ((mods & MOD_ALT) >> 1) + ((mods & MOD_CTRL) << 1) + (mods & MOD_SUPER)
}

enum KeyKind {
    Char(u32),
    FunctionalCsi(u16),
    CsiFinal(char),
    Escape,
    Return,
    Backspace,
    Tab,
    Function1To4(char),
}

fn classify_key(key: i32, unshifted: u32) -> Option<KeyKind> {
    if let Some(&(_, ch)) = CHAR_KEYS.iter().find(|&&(k, _)| k == key) {
        return Some(KeyKind::Char(u32::from(ch)));
    }
    if let Some(&(_, n)) = FUNC_CSI_KEYS.iter().find(|&&(k, _)| k == key) {
        return Some(KeyKind::FunctionalCsi(n));
    }
    if let Some(&(_, f)) = CSI_FINAL_KEYS.iter().find(|&&(k, _)| k == key) {
        return Some(KeyKind::CsiFinal(f));
    }
    if let Some(&(_, f)) = FN14_KEYS.iter().find(|&&(k, _)| k == key) {
        return Some(KeyKind::Function1To4(f));
    }
    Some(match key {
        6..=15 => KeyKind::Char(u32::from(b'0') + u32::try_from(key - 6).ok()?),
        20..=45 => KeyKind::Char(u32::from(b'a') + u32::try_from(key - 20).ok()?),
        53 => KeyKind::Backspace,
        58 => KeyKind::Return,
        64 => KeyKind::Tab,
        120 => KeyKind::Escape,
        _ if unshifted >= 32 => KeyKind::Char(unshifted),
        _ => return None,
    })
}

fn csi_seq(num: u32, mods: u16, tail: char) -> Vec<u8> {
    if mods == 0 {
        format!("\x1b[{num}{tail}").into_bytes()
    } else {
        format!("\x1b[{num};{}{tail}", csi_modifier(mods)).into_bytes()
    }
}

fn ctrl_byte(cp: u32) -> Option<u8> {
    match cp {
        0x20 => Some(0x00),
        0x40..=0x5f => u8::try_from(cp - 0x40).ok(),
        0x61..=0x7a => u8::try_from(cp - 0x60).ok(),
        _ => None,
    }
}

fn encode_legacy_char(cp: u32, mods: u16, text: &str) -> Vec<u8> {
    if mods & MOD_SUPER != 0 {
        return csi_seq(cp, mods, 'u');
    }
    let mut out = if mods & MOD_ALT != 0 {
        vec![0x1b]
    } else {
        Vec::new()
    };
    if mods & MOD_CTRL != 0 {
        let Some(byte) = ctrl_byte(cp) else {
            return csi_seq(cp, mods, 'u');
        };
        out.push(byte);
    } else if !text.is_empty() {
        out.extend_from_slice(text.as_bytes());
    } else if let Some(ch) = char::from_u32(cp) {
        let ch = if mods & MOD_SHIFT != 0 {
            ch.to_ascii_uppercase()
        } else {
            ch
        };
        let mut buf = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
    }
    out
}

pub(crate) fn encode_key(
    key: i32,
    mods: u16,
    text: &str,
    unshifted: u32,
    app_cursor: bool,
    kitty_flags: u8,
) -> Vec<u8> {
    let Some(kind) = classify_key(key, unshifted) else {
        return Vec::new();
    };
    let (disambiguate, report_all) = (kitty_flags & 1 != 0, kitty_flags & 8 != 0);
    let alt = mods & MOD_ALT != 0;
    match kind {
        KeyKind::FunctionalCsi(num) => csi_seq(u32::from(num), mods, '~'),
        KeyKind::CsiFinal(f) if mods != 0 => csi_seq(1, mods, f),
        KeyKind::CsiFinal(f) => {
            format!("\x1b{}{f}", if app_cursor { 'O' } else { '[' }).into_bytes()
        }
        KeyKind::Function1To4(f) if mods != 0 => csi_seq(1, mods, f),
        KeyKind::Function1To4(f) => format!("\x1bO{f}").into_bytes(),
        KeyKind::Escape if disambiguate || report_all || mods != 0 => csi_seq(27, mods, 'u'),
        KeyKind::Escape => vec![0x1b],
        KeyKind::Return if report_all || mods != 0 => {
            if !disambiguate && mods == MOD_ALT {
                vec![0x1b, b'\r']
            } else {
                csi_seq(13, mods, 'u')
            }
        }
        KeyKind::Return => vec![b'\r'],
        KeyKind::Backspace if report_all || (disambiguate && mods & !MOD_SHIFT != 0) => {
            csi_seq(127, mods, 'u')
        }
        KeyKind::Backspace => {
            let b = if mods & MOD_CTRL != 0 { 0x08 } else { 0x7f };
            if alt { vec![0x1b, b] } else { vec![b] }
        }
        KeyKind::Tab if report_all || (disambiguate && mods & !MOD_SHIFT != 0) => {
            csi_seq(9, mods, 'u')
        }
        KeyKind::Tab if mods & MOD_SHIFT != 0 => b"\x1b[Z".to_vec(),
        KeyKind::Tab => vec![b'\t'],
        KeyKind::Char(cp) => {
            let code = if unshifted != 0 { unshifted } else { cp };
            if report_all || (disambiguate && (mods & (MOD_CTRL | MOD_ALT | MOD_SUPER)) != 0) {
                csi_seq(code, mods, 'u')
            } else {
                encode_legacy_char(code, mods, text)
            }
        }
    }
}

pub(crate) fn encode_wheel(
    up: bool,
    cols: u16,
    rows: u16,
    mouse_active: bool,
    sgr_1006: bool,
) -> Vec<u8> {
    if !mouse_active {
        return Vec::new();
    }
    let (col, row, btn) = (
        (cols / 2).saturating_add(1),
        (rows / 2).saturating_add(1),
        if up { 64u16 } else { 65 },
    );
    if sgr_1006 {
        return format!("\x1b[<{btn};{col};{row}M").into_bytes();
    }
    let b = |v: u16| u8::try_from(v.min(223) + 32).unwrap_or(255);
    vec![0x1b, b'[', b'M', b(btn), b(col), b(row)]
}
