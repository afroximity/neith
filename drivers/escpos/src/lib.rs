//! ESC/POS driver for simple receipt and thermal printers.
//!
//! Command vocabulary ported from printatronics `prtx-formats/src/escpos.rs`
//! (MIT, same owner): init, alignment, bold, feed, cut; plus `ESC t` code-page
//! selection. Text is folded to the configured code page; anything unmappable
//! becomes `?`. The preview is decoded from the exact bytes sent.
use anyhow::{ensure, Result};
use neith_contracts::{DeliveryRequest, Driver, RenderedPayload};

#[rustfmt::skip]
mod codepages;

pub const MEDIA_TYPE: &str = "application/vnd.escpos";
const HEADER: &str = "NEITH / OBSERVATION";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codepage {
    Cp437,
    Cp857,
    /// Windows-1254 (Turkish), offered by many printers as "WPC1254".
    Cp1254,
}
impl Codepage {
    fn table(self) -> &'static [char; 128] {
        match self {
            Self::Cp437 => &codepages::CP437,
            Self::Cp857 => &codepages::CP857,
            Self::Cp1254 => &codepages::CP1254,
        }
    }
    /// Epson-standard `ESC t` index. Clones differ; override per printer.
    pub fn default_index(self) -> u8 {
        match self {
            Self::Cp437 => 0,
            Self::Cp857 => 13,
            Self::Cp1254 => 48,
        }
    }
    fn encode(self, c: char) -> Option<u8> {
        if (' '..='~').contains(&c) {
            return Some(c as u8);
        }
        self.table()
            .iter()
            .position(|&t| t == c && t != '\0')
            .map(|i| 0x80 + i as u8)
    }
    /// Code-page byte, else the Turkish letter without its mark, else `?`.
    fn encode_or_fallback(self, c: char) -> u8 {
        let plain = match c {
            'ğ' => 'g',
            'Ğ' => 'G',
            'ş' => 's',
            'Ş' => 'S',
            'ı' => 'i',
            'İ' => 'I',
            'ç' => 'c',
            'Ç' => 'C',
            'ö' => 'o',
            'Ö' => 'O',
            'ü' => 'u',
            'Ü' => 'U',
            _ => '?',
        };
        self.encode(c).unwrap_or(plain as u8)
    }
    fn decode(self, b: u8) -> char {
        if b < 0x80 {
            b as char
        } else {
            self.table()[usize::from(b - 0x80)]
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cut {
    Full,
    Partial,
    None,
}

#[derive(Debug, Clone)]
pub struct EscPos {
    pub columns: usize,
    pub codepage: Codepage,
    pub codepage_index: u8,
    pub feed_lines: u8,
    pub cut: Cut,
}
impl EscPos {
    /// Font A columns: 48 on 80 mm (576 dots), 32 on 58 mm (384 dots).
    pub fn paper_columns(paper: &str) -> Option<usize> {
        match paper {
            "80mm" => Some(48),
            "58mm" => Some(32),
            _ => None,
        }
    }
    pub fn new(columns: usize, codepage: Codepage) -> Self {
        Self {
            columns,
            codepage,
            codepage_index: codepage.default_index(),
            feed_lines: 4,
            cut: Cut::Partial,
        }
    }
}

/// Typographic characters that have plain equivalents; applied before code-page lookup.
fn fold(c: char, out: &mut String) {
    match c {
        '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{2032}' => out.push('\''),
        '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{2033}' => out.push('"'),
        '\u{2010}'..='\u{2015}' | '\u{2212}' => out.push('-'),
        '\u{2026}' => out.push_str("..."),
        '\u{2022}' => out.push('*'),
        '\u{00a0}' | '\u{2007}' | '\u{202f}' => out.push(' '),
        '\u{20ac}' => out.push_str("EUR"),
        '\u{20ba}' => out.push_str("TL"),
        '\u{2122}' => out.push_str("TM"),
        c => out.push(c),
    }
}

/// Greedy word wrap on spaces; words longer than a line are hard-broken.
fn wrap(text: &str, columns: usize) -> Vec<Vec<char>> {
    let mut lines = Vec::new();
    for paragraph in text.lines() {
        let mut line: Vec<char> = Vec::new();
        for word in paragraph.split(' ').filter(|w| !w.is_empty()) {
            let mut word: Vec<char> = word.chars().collect();
            if !line.is_empty() && line.len() + 1 + word.len() <= columns {
                line.push(' ');
                line.append(&mut word);
                continue;
            }
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            while word.len() > columns {
                lines.push(word.drain(..columns).collect());
            }
            line = word;
        }
        lines.push(line);
    }
    lines
}

impl Driver for EscPos {
    fn kind(&self) -> &'static str {
        "escpos"
    }
    fn render(&self, request: &DeliveryRequest) -> Result<RenderedPayload> {
        ensure!((16..=80).contains(&self.columns), "columns must be 16..=80");
        let text = &request.intent.text;
        ensure!(text.len() <= 2048, "intent too large");
        ensure!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "unsafe control character"
        );
        let mut folded = String::with_capacity(text.len());
        text.chars().for_each(|c| fold(c, &mut folded));

        let mut body = vec![0x1b, b'@', 0x1b, b't', self.codepage_index];
        let mut preview = String::new();
        let line = |body: &mut Vec<u8>, preview: &mut String, chars: &[char]| {
            for &c in chars {
                let b = self.codepage.encode_or_fallback(c);
                body.push(b);
                preview.push(self.codepage.decode(b));
            }
            body.push(b'\n');
            preview.push('\n');
        };
        body.extend_from_slice(&[0x1b, b'a', 1, 0x1b, b'E', 1]);
        for header in wrap(HEADER, self.columns) {
            // The preview shows centering as padding; the printer centers by command.
            preview.extend(std::iter::repeat_n(' ', (self.columns - header.len()) / 2));
            line(&mut body, &mut preview, &header);
        }
        body.extend_from_slice(&[0x1b, b'E', 0, 0x1b, b'a', 0]);
        let rule = vec!['-'; self.columns];
        line(&mut body, &mut preview, &rule);
        for l in wrap(&folded, self.columns) {
            line(&mut body, &mut preview, &l);
        }
        line(&mut body, &mut preview, &rule);
        body.extend_from_slice(&[0x1b, b'd', self.feed_lines]);
        match self.cut {
            Cut::Full => body.extend_from_slice(&[0x1d, b'V', 0]),
            Cut::Partial => body.extend_from_slice(&[0x1d, b'V', 1]),
            Cut::None => {}
        }
        Ok(RenderedPayload {
            media_type: MEDIA_TYPE.into(),
            preview,
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use neith_contracts::{MessageIntent, Privacy};

    fn request(text: &str) -> DeliveryRequest {
        let id = "ce011e12-3fe1-46a2-9684-2fbc72684b81".parse().unwrap();
        DeliveryRequest {
            delivery_id: id,
            event_id: id,
            created_at: "2026-09-22T09:00:00Z".parse().unwrap(),
            intent: MessageIntent {
                text: text.into(),
                privacy: Privacy::Public,
                segments: None,
            },
        }
    }
    /// Lines after the header's rule.
    fn body_lines(p: &RenderedPayload) -> Vec<&str> {
        p.preview
            .lines()
            .skip_while(|l| !l.starts_with('-'))
            .skip(1)
            .collect()
    }

    #[test]
    fn wraps_on_words_at_exact_width_and_breaks_long_words() {
        let d = EscPos::new(16, Codepage::Cp437);
        let p = d
            .render(&request(
                "exactly sixteen!\nab cd\n\nsupercalifragilisticexpialidocious x",
            ))
            .unwrap();
        assert_eq!(
            body_lines(&p),
            [
                "exactly sixteen!",
                "ab cd",
                "",
                "supercalifragili",
                "sticexpialidocio",
                "us x",
                "----------------"
            ]
        );
        assert!(p.preview.lines().all(|l| l.chars().count() <= 16));
        assert!(p.preview.starts_with("    NEITH /\n  OBSERVATION\n"));
    }

    #[test]
    fn turkish_maps_through_cp857_and_preview_matches_bytes() {
        let d = EscPos::new(32, Codepage::Cp857);
        let p = d.render(&request("Günaydın, çiçekler ŞİŞ ğ")).unwrap();
        assert!(p.preview.contains("Günaydın, çiçekler ŞİŞ ğ"));
        // ESC @, then ESC t 13 selects the code page before any text.
        assert_eq!(&p.body[..5], &[0x1b, b'@', 0x1b, b't', 13]);
        let expected: Vec<u8> = [b'G', 0x81, b'n', b'a', b'y', b'd', 0x8d, b'n'].into();
        assert!(p.body.windows(expected.len()).any(|w| w == expected));
    }

    #[test]
    fn unmappable_characters_are_folded_or_replaced_visibly() {
        let p = EscPos::new(32, Codepage::Cp437)
            .render(&request("“Şık” — 5€ … 漢"))
            .unwrap();
        assert_eq!(body_lines(&p)[0], "\"Sik\" - 5EUR ... ?");
        let p = EscPos::new(32, Codepage::Cp857)
            .render(&request("“Şık” — 5€ … 漢"))
            .unwrap();
        assert_eq!(body_lines(&p)[0], "\"Şık\" - 5EUR ... ?");
    }

    #[test]
    fn cp1254_covers_turkish() {
        let p = EscPos::new(32, Codepage::Cp1254)
            .render(&request("ğüşıöç ĞÜŞİÖÇ"))
            .unwrap();
        assert_eq!(body_lines(&p)[0], "ğüşıöç ĞÜŞİÖÇ");
        let expected = [0xf0, 0xfc, 0xfe, 0xfd, 0xf6, 0xe7];
        assert!(p.body.windows(6).any(|w| w == expected));
    }

    #[test]
    fn rejects_control_characters_and_oversize() {
        let d = EscPos::new(48, Codepage::Cp857);
        assert!(d.render(&request("cut\u{1b}now")).is_err());
        assert!(d.render(&request("tab\there")).is_err());
        assert!(d.render(&request(&"a".repeat(2049))).is_err());
        assert!(EscPos::new(8, Codepage::Cp857)
            .render(&request("x"))
            .is_err());
    }

    #[test]
    fn feed_and_cut_trailer() {
        let mut d = EscPos::new(32, Codepage::Cp437);
        let p = d.render(&request("x")).unwrap();
        assert!(p.body.ends_with(&[0x1b, b'd', 4, 0x1d, b'V', 1]));
        d.cut = Cut::None;
        d.feed_lines = 2;
        assert!(d
            .render(&request("x"))
            .unwrap()
            .body
            .ends_with(&[0x1b, b'd', 2]));
        assert_eq!(EscPos::paper_columns("58mm"), Some(32));
        assert_eq!(EscPos::paper_columns("80mm"), Some(48));
        assert_eq!(EscPos::paper_columns("A4"), None);
    }
}
