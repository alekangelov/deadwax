//! Lyrics: an .lrc file next to the song, or words stored inside it.
use lofty::{file::TaggedFileExt, probe::Probe, tag::ItemKey};
use std::path::Path;

/// Lines in order. Times are there only when every line knows when it is sung.
#[derive(Default, Debug, PartialEq)]
pub struct Words {
    pub lines: Vec<(f64, String)>,
    pub timed: bool,
}

pub fn of(song: &Path) -> Words {
    let beside = ["lrc", "LRC", "txt"].iter().find_map(|e| std::fs::read(song.with_extension(e)).ok().filter(|b| b.len() < 400_000));
    if let Some(b) = beside {
        return read(&String::from_utf8_lossy(&b));
    }
    let Some(file) = Probe::open(song).ok().and_then(|p| p.guess_file_type().ok()).and_then(|p| p.read().ok()) else { return Words::default() };
    let inside = file.tags().iter().find_map(|t| t.get_string(ItemKey::Lyrics).or_else(|| t.get_string(ItemKey::UnsyncLyrics)));
    inside.map(read).unwrap_or_default()
}

/// "[mm:ss.xx] words", possibly several times in front of one line.
pub fn read(text: &str) -> Words {
    let text = text.trim_start_matches('\u{feff}');
    let (mut timed, mut plain, mut shift) = (Vec::new(), Vec::new(), 0.0);
    for line in text.lines() {
        let mut rest = line.trim();
        let mut at = Vec::new();
        let mut note = false;
        while let Some((tag, after)) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
            if let Some(t) = time(tag) {
                at.push(t);
            } else if let Some((name, v)) = tag.split_once(':').filter(|(n, _)| n.len() < 9 && n.chars().all(|c| c.is_ascii_alphabetic() || c == '#')) {
                note = true;
                if name.eq_ignore_ascii_case("offset") {
                    shift = v.trim().parse::<f64>().unwrap_or(0.0) / 1000.0;
                }
            } else {
                break;
            }
            rest = after.trim_start();
        }
        // Some files also time each word: <00:12.30>.
        let mut words = String::new();
        for (i, part) in rest.split('<').enumerate() {
            match part.split_once('>') {
                Some((t, after)) if i > 0 && time(t).is_some() => words.push_str(after),
                _ if i > 0 => {
                    words.push('<');
                    words.push_str(part);
                }
                _ => words.push_str(part),
            }
        }
        let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
        if at.is_empty() && !note {
            plain.push((0.0, words));
        } else {
            timed.extend(at.into_iter().map(|t| (t, words.clone())));
        }
    }
    if timed.is_empty() {
        while plain.last().is_some_and(|l| l.1.is_empty()) {
            plain.pop();
        }
        plain.dedup_by(|a, b| a.1.is_empty() && b.1.is_empty());
        return Words { lines: plain, timed: false };
    }
    timed.iter_mut().for_each(|l| l.0 = (l.0 - shift).max(0.0));
    timed.sort_by(|a, b| a.0.total_cmp(&b.0));
    timed.dedup_by(|a, b| a.1.is_empty() && b.1.is_empty());
    Words { lines: timed, timed: true }
}

fn time(s: &str) -> Option<f64> {
    let mut all = 0.0;
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    for p in parts {
        all = all * 60.0 + p.trim().parse::<f64>().ok().filter(|v| *v >= 0.0)?;
    }
    Some(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_lines() {
        let w = read("\u{feff}[ar:Someone]\n[offset:500]\n[00:12.50][01:02.5]Again and again\n[00:20]<00:20.1>word <00:20.9>by word\n[00:30.00]\n");
        assert!(w.timed);
        let want = [(12.0, "Again and again"), (19.5, "word by word"), (29.5, ""), (62.0, "Again and again")];
        assert_eq!(w.lines, want.map(|(t, s)| (t, s.to_string())));
    }

    #[test]
    fn plain_lines() {
        let w = read("One <3 line\n\n\n[Chorus]\nTwo\n\n");
        assert!(!w.timed);
        assert_eq!(w.lines.iter().map(|l| l.1.as_str()).collect::<Vec<_>>(), ["One <3 line", "", "[Chorus]", "Two"]);
        assert_eq!(read(""), Words::default());
    }
}
