use alacritty_terminal::vte::ansi::{NamedColor, Rgb};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewerColors {
    pub ansi: [Rgb; 16],
    pub foreground: Rgb,
    pub background: Rgb,
    pub cursor: Rgb,
}

pub(crate) const fn rgb(v: u32) -> Rgb {
    Rgb {
        r: (v >> 16) as u8,
        g: (v >> 8) as u8,
        b: v as u8,
    }
}

impl ViewerColors {
    pub const DARK: Self = Self {
        ansi: [
            rgb(0x22241f),
            rgb(0xef5a4c),
            rgb(0xa3c76d),
            rgb(0xe3b341),
            rgb(0x6fa3d6),
            rgb(0xc98bd1),
            rgb(0x62c2b5),
            rgb(0xd9d3c3),
            rgb(0x5d5a51),
            rgb(0xff7a66),
            rgb(0xbfe08a),
            rgb(0xf4cd68),
            rgb(0x93bff0),
            rgb(0xe0a9e6),
            rgb(0x86ddd0),
            rgb(0xf6f1e4),
        ],
        foreground: rgb(0xe6e0cf),
        background: rgb(0x0c0d0c),
        cursor: rgb(0xff5a1f),
    };

    pub fn from_hex(
        foreground: &str,
        background: &str,
        cursor: &str,
        ansi: &[String],
    ) -> Result<Self, String> {
        let parse = |what: &str, text: &str| {
            parse_hex_color(text).ok_or_else(|| format!("{what}: {text:?} is not #rrggbb"))
        };
        if ansi.len() != 16 {
            return Err(format!("ansi: expected 16 colours, got {}", ansi.len()));
        }
        let mut colors = [Rgb::default(); 16];
        for (i, text) in ansi.iter().enumerate() {
            colors[i] = parse(&format!("ansi[{i}]"), text)?;
        }
        Ok(Self {
            ansi: colors,
            foreground: parse("foreground", foreground)?,
            background: parse("background", background)?,
            cursor: parse("cursor", cursor)?,
        })
    }

    pub(crate) fn color(&self, index: usize) -> Rgb {
        match index {
            0..16 => self.ansi[index],
            16..232 => {
                let level = |n: usize| [0u8, 95, 135, 175, 215, 255][n % 6];
                let i = index - 16;
                Rgb {
                    r: level(i / 36),
                    g: level(i / 6),
                    b: level(i),
                }
            }
            232..256 => {
                let v = u8::try_from(8 + (index - 232) * 10).unwrap_or(u8::MAX);
                Rgb { r: v, g: v, b: v }
            }
            _ if index == NamedColor::Background as usize => self.background,
            _ if index == NamedColor::Cursor as usize => self.cursor,
            _ => self.foreground,
        }
    }
}

impl Default for ViewerColors {
    fn default() -> Self {
        Self::DARK
    }
}

fn parse_hex_color(text: &str) -> Option<Rgb> {
    let hex = text.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(hex, 16).ok()?;
    Some(rgb(v))
}
