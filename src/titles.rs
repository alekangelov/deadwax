//! Breaks a record title into lines and picks the size at which it fills an open card.
use ttf_parser::Face;

pub struct Titles {
    wide: Face<'static>,
    narrow: Face<'static>,
    text: Face<'static>,
}

pub struct Lay {
    pub lines: Vec<String>,
    /// Font size as a share of the card's inner width.
    pub k: f32,
    /// Length of the spine's title in pixels, and of title and side text together.
    pub title: f32,
    pub spine: f32,
}

fn em(f: &Face, s: &str, spacing: f32) -> f32 {
    let u = f.units_per_em() as f32;
    s.chars().map(|c| f.glyph_index(c).and_then(|g| f.glyph_hor_advance(g)).map_or(1.0, |a| a as f32 / u) + spacing).sum()
}

impl Titles {
    pub fn new() -> Self {
        let f = |b: &'static [u8]| Face::parse(b, 0).expect("built-in font");
        Titles {
            wide: f(include_bytes!("../ui/fonts/rs-wide.ttf")),
            narrow: f(include_bytes!("../ui/fonts/rs-narrow.ttf")),
            text: f(include_bytes!("../ui/fonts/rs-text-600.ttf")),
        }
    }

    pub fn lay(&self, title: &str, side: &str) -> Lay {
        let up = title.to_uppercase();
        let words: Vec<&str> = up.split_whitespace().take(24).collect();
        let cap = if title.chars().count() > 14 { 0.105 } else { 0.145 };
        let mut best = (0.0, vec![up.clone()]);
        for n in 1..=words.len().clamp(1, 4) {
            let (lines, m) = self.split(&words, n);
            let k = f32::min(cap, 0.98 / m.max(0.1));
            if best.0 == 0.0 || k > best.0 * 1.12 {
                best = (k, lines);
            }
            if best.0 >= cap * 0.9 {
                break;
            }
        }
        let title = em(&self.narrow, &up, 0.0) * 40.0;
        Lay { lines: best.1, k: best.0, title, spine: title + 16.0 + em(&self.text, side, 0.0) * 13.0 }
    }

    /// Splits into `n` lines so the longest is as short as possible.
    fn split(&self, words: &[&str], n: usize) -> (Vec<String>, f32) {
        let whole = words.join(" ");
        if n <= 1 || words.len() < 2 {
            let w = em(&self.wide, &whole, -0.035);
            return (vec![whole], w);
        }
        let mut best: Option<(Vec<String>, f32)> = None;
        for i in 1..=words.len() - (n - 1).min(words.len() - 1) {
            let head = words[..i].join(" ");
            let (tail, m) = self.split(&words[i..], n - 1);
            let m = m.max(em(&self.wide, &head, -0.035));
            if best.as_ref().is_none_or(|b| m < b.1) {
                best = Some((std::iter::once(head).chain(tail).collect(), m));
            }
        }
        best.unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn titles_break_like_the_design() {
        let t = Titles::new();
        assert_eq!(t.lay("Mercury Habit", "").lines, ["MERCURY", "HABIT"]);
        assert_eq!(t.lay("Totality", "").lines, ["TOTALITY"]);
        let long = t.lay("The Extremely Long Name Of A Record That Never Seems To End", "");
        assert!(long.lines.len() <= 4 && long.k > 0.0);
        assert_eq!(t.lay("", "").lines.len(), 1);
    }
}
