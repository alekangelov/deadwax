use super::*;
use crate::player::hear;
use std::{
    net::{TcpListener, TcpStream},
    process::Command,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
};

// ---------------------------------------------------------------- a server that can misbehave

#[derive(Default)]
struct Server {
    files: Mutex<HashMap<String, Arc<Vec<u8>>>>,
    /// Answers whole files only, whatever is asked.
    whole: bool,
    /// Hangs up after this many bytes of every answer. 0 for never.
    drop_after: AtomicUsize,
    /// Answers with this code from now on. 0 for normal.
    code: AtomicUsize,
    /// Accepts and then says nothing.
    mute: AtomicUsize,
    asked: AtomicUsize,
    sent: AtomicU64,
    log: Mutex<Vec<String>>,
}

fn serve(s: Server) -> (Arc<Server>, String) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let s = Arc::new(s);
    let t = s.clone();
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            let s = t.clone();
            std::thread::spawn(move || {
                let _ = talk(&s, c);
            });
        }
    });
    (s, base)
}

fn talk(s: &Server, mut c: TcpStream) -> io::Result<()> {
    let mut r = BufReader::new(c.try_clone()?);
    loop {
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            if r.read_line(&mut head)? == 0 {
                return Ok(());
            }
        }
        s.asked.fetch_add(1, Relaxed);
        s.log.lock().unwrap().push(head.clone());
        while s.mute.load(Relaxed) > 0 {
            std::thread::sleep(Duration::from_millis(20));
        }
        let path = head.split(' ').nth(1).unwrap().to_string();
        let get = |k: &str| head.lines().find_map(|l| l.split_once(": ").filter(|x| x.0.eq_ignore_ascii_case(k))).map(|x| x.1.to_string());
        if let Some(to) = path.strip_prefix("/hop") {
            write!(c, "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n")?;
            continue;
        }
        let code = s.code.load(Relaxed);
        let file = s.files.lock().unwrap().get(path.split('?').next().unwrap()).cloned();
        let Some(b) = file.filter(|_| code == 0) else {
            write!(c, "HTTP/1.1 {} No\r\nContent-Length: 0\r\n\r\n", if code == 0 { 404 } else { code })?;
            continue;
        };
        let etag = format!("\"{}-{}\"", b.len(), b.iter().step_by(997).fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(*b as u32)));
        if get("If-None-Match").is_some_and(|t| t == etag) {
            write!(c, "HTTP/1.1 304 Same\r\n\r\n")?;
            continue;
        }
        let range = get("Range").filter(|_| !s.whole && get("If-Range").is_none_or(|t| t == etag)).map(|r| {
            let (a, z) = r.strip_prefix("bytes=").unwrap().split_once('-').unwrap();
            (a.parse::<usize>().unwrap(), z.parse().map_or(b.len(), |z: usize| (z + 1).min(b.len())))
        });
        let (a, z) = range.unwrap_or((0, b.len()));
        if a >= z {
            write!(c, "HTTP/1.1 416 No\r\nContent-Length: 0\r\n\r\n")?;
            continue;
        }
        let kind = if path.contains(".html") { "text/html" } else { "audio/mpeg" };
        match range {
            Some(_) => write!(c, "HTTP/1.1 206 Part\r\nContent-Range: bytes {a}-{}/{}\r\n", z - 1, b.len())?,
            None => write!(c, "HTTP/1.1 200 OK\r\n")?,
        }
        write!(c, "Content-Type: {kind}\r\nETag: {etag}\r\nContent-Length: {}\r\n\r\n", z - a)?;
        let cut = match s.drop_after.load(Relaxed) {
            0 => usize::MAX,
            n => n,
        };
        for p in b[a..z.min(a.saturating_add(cut))].chunks(16 << 10) {
            c.write_all(p)?;
            s.sent.fetch_add(p.len() as u64, Relaxed);
        }
        if z - a > cut {
            return Ok(());
        }
    }
}

// ---------------------------------------------------------------- files to try on

fn shed() -> PathBuf {
    let d = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/shows-test");
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Runs ffmpeg once per name; the files stay for next time.
fn make(name: &str, args: &[&str]) -> PathBuf {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let f = shed().join(name);
    if !f.exists() {
        let half = shed().join(format!("half-{name}"));
        let ok = Command::new("ffmpeg").args(["-v", "error", "-nostdin", "-y"]).args(args).arg(&half).status().unwrap().success();
        assert!(ok, "ffmpeg {args:?}");
        std::fs::rename(half, &f).unwrap();
    }
    f
}

const LONG: f64 = 5400.0;
/// A tone that climbs half a hertz per second, so any bit of it tells what time it is.
const TONE: &str = "aevalsrc=0.4*sin(2*PI*(300*t+0.25*t*t)):s=44100:d=5400";

fn long(name: &str) -> PathBuf {
    match name {
        "cbr.mp3" => make(name, &["-f", "lavfi", "-i", TONE, "-b:a", "64k"]),
        // No table of contents at the front, as many hosts send it.
        "bare.mp3" => make(name, &["-f", "lavfi", "-i", TONE, "-b:a", "64k", "-write_xing", "0", "-id3v2_version", "0"]),
        "vbr.mp3" => make(name, &["-f", "lavfi", "-i", TONE, "-q:a", "6"]),
        "front.m4a" => make(name, &["-f", "lavfi", "-i", TONE, "-b:a", "64k", "-movflags", "+faststart"]),
        "back.m4a" => make(name, &["-f", "lavfi", "-i", TONE, "-b:a", "64k"]),
        "book.m4b" => {
            let meta = shed().join("book.txt");
            let mut t = ";FFMETADATA1\ntitle=The Long Tone\nartist=A. Reader\ngenre=Audiobook\n".to_string();
            for (i, (a, z)) in [(0, 1200), (1200, 2700), (2700, 5000)].iter().enumerate() {
                t += &format!("[CHAPTER]\nTIMEBASE=1/1\nSTART={a}\nEND={z}\ntitle={}\n", ["Opening", "Größe — 第二章", "The End"][i]);
            }
            std::fs::write(&meta, t).unwrap();
            make(name, &["-i", long("back.m4a").to_str().unwrap(), "-f", "ffmetadata", "-i", meta.to_str().unwrap(), "-map", "0:a", "-map_metadata", "1", "-map_chapters", "1", "-c", "copy", "-f", "ipod"])
        }
        _ => unreachable!(),
    }
}

/// The time a second of the climbing tone was taken from.
fn when(s: &[f32]) -> f64 {
    let s: Vec<f64> = s.chunks_exact(2).skip(4800).take(48000).map(|f| f[0] as f64).collect();
    assert_eq!(s.len(), 48000, "too short");
    let up: Vec<f64> = s.windows(2).enumerate().filter(|(_, w)| w[0] < 0.0 && w[1] >= 0.0).map(|(i, w)| i as f64 - w[0] / (w[1] - w[0])).collect();
    let (a, z) = (up[0], *up.last().unwrap());
    let hz = (up.len() - 1) as f64 / (z - a) * 48000.0;
    (hz - 300.0) * 2.0 - (a + z) / 2.0 / 48000.0 - 0.1
}

/// Private memory of this process, in MB.
fn memory() -> f64 {
    #[repr(C)]
    #[derive(Default)]
    struct Counters([u32; 2], [usize; 9]);
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(p: isize, c: *mut Counters, n: u32) -> i32;
    }
    let mut c = Counters::default();
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, size_of::<Counters>() as u32) };
    c.1[8] as f64 / 1048576.0
}

fn host(s: Server, names: &[&str]) -> (Arc<Server>, String) {
    let (s, base) = serve(s);
    for n in names {
        s.files.lock().unwrap().insert(format!("/{n}"), Arc::new(std::fs::read(long(n)).unwrap()));
    }
    (s, base)
}

// ---------------------------------------------------------------- feeds

const NASTY: &str = r#"

<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE rss [<!ENTITY a "boom"><!ENTITY b "&a;&a;&a;">]>
<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd" xmlns:content="http://purl.org/rss/1.0/modules/content/">
<channel>
  <image><url> https://ex.org/small.jpg </url><title>Not the title</title><link>x</link></image>
  <title><![CDATA[Tom & Jerry&#8217;s <b>Show</b>]]></title>
  <link>https://ex.org</link>
  <atom:link rel="self" href="https://ex.org/feed"/>
  <description>&lt;p&gt;Two &amp;amp; two.&lt;/p&gt;&lt;p&gt;Five &lt; six &amp;eacute;&lt;/p&gt;<br>loose & wild</description>
  <itunes:author>Tom &amp; J&eacute;r&ocirc;me &b; &unknown;</itunes:author>
  <itunes:image href="https://ex.org/big one.jpg?a=1&amp;b=2" />
  <item>
    <title>One</title><itunes:title>Uno</itunes:title>
    <guid isPermaLink="false"> abc-1 </guid>
    <pubDate>Tue, 05 Mar 2024 10:00:00 +0100</pubDate>
    <itunes:duration>1:02:03</itunes:duration>
    <description><![CDATA[<script>evil()</script><style>p{}</style><p>Hello&nbsp;<a href="x">there</a></p><ul><li>a</li><li>b</li></ul>]]></description>
    <content:encoded><![CDATA[never mind]]></content:encoded>
    <enclosure url="https://cdn.ex.org/a b.mp3?x=1&amp;y=2" length="12345" type="audio/mpeg" />
  </item>
  <item><title>Just words</title><guid>abc-2</guid></item>
  <item><title>A paper</title><enclosure url="https://ex.org/a.pdf" type="application/pdf"/></item>
  <item><title>Wrong kind</title><enclosure url="file:///C:/windows/win.ini" type="audio/mpeg"/></item>
  <item><title>Doubled</title><guid>abc-1</guid><enclosure url="https://ex.org/other.mp3" type="audio/mpeg"/></item>
  <ITEM><title>Loud &lt;tags&gt;</title><pubDate>6 march 24 09:30 EST</pubDate><itunes:duration>95</itunes:duration>
    <enclosure url="HTTP://ex.org/loud.MP3" type=""></enclosure></p></ITEM>
  <item><title></title><description>open <i>tag</description><enclosure url='//ex.org/x.m4a' type='audio/x-m4a' length='junk'/><itunes:duration>junk</itunes:duration></item>
</channel></rss>"#;

#[test]
fn nasty_rss() {
    let f = parse(NASTY.as_bytes()).unwrap();
    assert_eq!(f.title, "Tom & Jerry’s Show");
    assert_eq!(f.author, "Tom & Jérôme &b; &unknown;");
    assert_eq!(f.about, "Two & two.\nFive < six é\nloose & wild");
    assert_eq!(f.cover, "https://ex.org/big%20one.jpg?a=1&b=2");
    assert!(f.whole);
    assert_eq!(f.episodes.len(), 3, "{:#?}", f.episodes);
    let e = &f.episodes[0];
    assert_eq!((e.guid.as_str(), e.title.as_str(), e.about.as_str()), ("abc-1", "One", "Hello there\na\nb"));
    assert_eq!((e.date, e.secs, e.size), (1709629200, 3723.0, 12345));
    assert_eq!((e.url.as_str(), e.kind.as_str()), ("https://cdn.ex.org/a%20b.mp3?x=1&y=2", "audio/mpeg"));
    let e = &f.episodes[1];
    // Titles with tags in them are HTML, as far as anyone can tell.
    assert_eq!((e.title.as_str(), e.url.as_str(), e.guid.as_str()), ("Loud", "http://ex.org/loud.MP3", "http://ex.org/loud.MP3"));
    assert_eq!((e.date, e.secs), (1709735400, 95.0));
    let e = &f.episodes[2];
    assert_eq!((e.title.as_str(), e.about.as_str(), e.url.as_str(), e.secs, e.size, e.date), ("Untitled episode", "open tag", "https://ex.org/x.m4a", 0.0, 0, 0));
}

#[test]
fn atom() {
    let f = parse(
        r#"<feed xmlns="http://www.w3.org/2005/Atom"><title type="text">Atom show</title><subtitle>About it</subtitle><logo>https://ex.org/l.png</logo>
        <author><name>Ann</name><email>ann@ex.org</email><uri>https://ann</uri></author><updated>2020-01-01T00:00:00Z</updated>
        <entry><title type="html">First &lt;em&gt;one&lt;/em&gt;</title><id>urn:1</id><updated>2024-03-05T12:00:00+02:00</updated><published>2024-03-05T10:00:00.123Z</published>
        <link rel="alternate" href="https://ex.org/1"/><link rel="enclosure" type="audio/mp4" length="99" href="https://ex.org/1.m4a"/>
        <content type="xhtml"><div xmlns="http://www.w3.org/1999/xhtml"><p>Para one</p><p>Para <b>two</b></p></div></content><author><name>Bob</name></author></entry></feed>"#
            .as_bytes(),
    )
    .unwrap();
    assert_eq!((f.title.as_str(), f.about.as_str(), f.author.as_str(), f.cover.as_str()), ("Atom show", "About it", "Ann", "https://ex.org/l.png"));
    let e = &f.episodes[0];
    assert_eq!((e.title.as_str(), e.guid.as_str(), e.about.as_str()), ("First one", "urn:1", "Para one\nPara two"));
    assert_eq!((e.date, e.size, e.kind.as_str()), (1709632800, 99, "audio/mp4"));
}

#[test]
fn other_alphabets() {
    let old = b"<?xml version=\"1.0\" encoding=\"windows-1252\"?><rss><channel><title>Caf\xe9 \x93Zo\xeb\x94</title></channel></rss>";
    assert_eq!(parse(&old[..]).unwrap().title, "Café “Zoë”");
    for big in [false, true] {
        let b: Vec<u8> = "\u{feff}<rss><channel><title>Привет 🎙</title></channel></rss>".encode_utf16().flat_map(|u| if big { u.to_be_bytes() } else { u.to_le_bytes() }).collect();
        assert_eq!(parse(&b[..]).unwrap().title, "Привет 🎙");
    }
    assert_eq!(parse("\u{feff}<rss><channel><title>BOM</title></channel></rss>".as_bytes()).unwrap().title, "BOM");
    assert_eq!((letter("nbsp"), letter("eacute"), letter("yuml"), letter("#146")), (Some('\u{a0}'), Some('é'), Some('ÿ'), Some('’')));
}

#[test]
fn broken_and_hostile_feeds() {
    for s in ["", "   ", "hello", "<html><body>Sign in</body></html>", "{\"a\":1}", "<<<>>>", "\0\0\0\0"] {
        assert_eq!(parse(s.as_bytes()).unwrap_err(), "That address isn’t a podcast feed.", "{s}");
    }
    let item = |i: usize| format!("<item><title>E{i}</title><guid>{i}</guid><enclosure url='https://ex.org/{i}.mp3' type='audio/mpeg'/></item>");
    // Cut off in the middle of the third.
    let cut = format!("<rss><channel><title>T</title>{}{}<item><title>E3</ti", item(1), item(2));
    let f = parse(cut.as_bytes()).unwrap();
    assert_eq!((f.episodes.len(), f.whole), (2, false));
    let many: String = (0..EPISODES + 500).map(item).collect();
    assert_eq!(parse(format!("<rss><channel>{many}</channel></rss>").as_bytes()).unwrap().episodes.len(), EPISODES);
    // Endless nesting, and one endless title.
    assert!(parse(format!("<rss><channel>{}", "<a>".repeat(1_000_000)).as_bytes()).unwrap().episodes.is_empty());
    let endless = io::Cursor::new(b"<rss><channel><title>").chain(io::repeat(b'x'));
    let f = parse(BufReader::new(endless)).unwrap();
    assert!(!f.whole && f.title.chars().count() <= 301);
}

#[test]
fn dates_and_lengths() {
    for (s, want) in [
        ("Thu, 01 Jan 1970 00:00:10 GMT", 10),
        ("Thu, 29 Feb 2024 23:59:59 +0000", 1709251199),
        ("29 Feb 2024 23:59 -0530", 1709270940),
        ("Fri, 31 Dec 1999 16:00:00 PST", 946684800),
        ("2024-02-29", 1709164800),
        ("2024-02-29 12:00:00", 1709208000),
        ("Mon, 5 August 2024 08:00:00 Z", 1722844800),
        ("yesterday", 0),
        ("", 0),
        ("99 Xyz 2024", 0),
        ("Tue, 05 Mar 2024 99:00:00 GMT", 0),
        ("é-é-é-é-é", 0),
    ] {
        assert_eq!(date(s), want, "{s}");
    }
    for (s, want) in [
        ("3600", 3600.0),
        ("62:03", 3723.0),
        ("01:02:03", 3723.0),
        ("1:02:03.5", 3723.5),
        (" 45 min", 2700.0),
        ("1h 2m 3s", 3723.0),
        ("PT1H2M3S", 3723.0),
        ("1 hour 5 minutes", 3900.0),
        (":30", 30.0),
        ("", 0.0),
        ("-5", 0.0),
        ("1e99", 0.0),
        ("NaN", 0.0),
        ("a:b", 0.0),
    ] {
        assert_eq!(length(s), want, "{s}");
    }
}

#[test]
fn addresses() {
    assert_eq!(web(" feed://ex.org/x y#z ").as_deref(), Some("http://ex.org/x%20y"));
    assert_eq!(web("https://ex.org/é").as_deref(), Some("https://ex.org/%C3%A9"));
    for s in ["file:///c:/x", "javascript:alert(1)", "ftp://ex.org/a", "https://", "https://a b/c", "https://me:pw@ex.org/", "C:\\x.mp3", "youtube:abc", "https://ex.org\r\nHost: x/"] {
        assert_eq!(web(s), None, "{s}");
    }
    assert_eq!(apple("https://podcasts.apple.com/us/podcast/the-daily/id1200361736?i=1000650"), Some(1200361736));
    assert_eq!(apple("https://podcasts.apple.com.evil.org/x/id12"), None);
    let d = directory(r#"{"results":[{"collectionName":"A &amp; B","artistName":"C","feedUrl":"https://ex.org/f","artworkUrl600":"https://ex.org/a.jpg","trackCount":7},{"collectionName":"No feed"}]}"#.as_bytes());
    assert_eq!((d.len(), d[0].title.as_str(), d[0].count), (1, "A & B", 7));
}

// ---------------------------------------------------------------- chapters and books

#[test]
fn chapters_of_a_book_file() {
    let want = vec![(0.0, "Opening".to_string()), (1200.0, "Größe — 第二章".into()), (2700.0, "The End".into())];
    let f = long("book.m4b");
    let t = Instant::now();
    assert_eq!(chapters(&f), want);
    println!("chapters of {} MB in {:?}", f.metadata().unwrap().len() >> 20, t.elapsed());
    // Each kind of list on its own.
    let mut b = std::fs::read(&f).unwrap();
    let m = movie(&mut io::Cursor::new(&b)).unwrap();
    assert_eq!(m.nero, want);
    let track = m.tracks.iter().find(|t| &t.kind == b"text").unwrap();
    assert_eq!(quick(&mut io::Cursor::new(&b), track, m.scale).unwrap(), want);
    let front = b.windows(4).rposition(|w| w == b"moov").unwrap();
    let hide = |b: &mut Vec<u8>, w: &[u8]| {
        let at = front + b[front..].windows(4).position(|x| x == w).unwrap();
        b[at..at + 4].copy_from_slice(b"free");
    };
    hide(&mut b, b"chpl");
    assert_eq!(chapters_in(&mut io::Cursor::new(&b)).unwrap(), want);
    // Junk must not hang or crash it.
    let head = b"\0\0\0\x0cftypM4B ".to_vec();
    let small = [head, b[front - 4..].to_vec()].concat();
    assert_eq!(chapters_in(&mut io::Cursor::new(&small)).unwrap().len(), 3);
    for i in 0..3000 {
        let mut b = small.clone();
        let n = 12 + i * 7919 % (if i % 2 == 0 { 600 } else { b.len() - 12 });
        b[n] ^= (i % 255 + 1) as u8;
        let _ = chapters_in(&mut io::Cursor::new(&b));
    }
    hide(&mut b, b"tref");
    assert_eq!(chapters_in(&mut io::Cursor::new(&b)).unwrap(), vec![]);

    let b = book(&f).unwrap();
    assert_eq!((b.title.as_str(), b.author.as_str(), b.parts.len()), ("The Long Tone", "A. Reader", 1));
    assert!((b.secs - LONG).abs() < 0.2, "{}", b.secs);
    assert_eq!(b.chapters(), want);
}

/// The player itself must cope with a book: the chapters end 400 seconds before the sound does.
#[test]
fn books_play_past_their_last_chapter() {
    let f = long("book.m4b");
    for at in [0.0, 1199.5, 4000.0, 5100.0, 5390.0] {
        let got = when(&hear(&f, at, 1.5, Stop::default()).unwrap());
        println!("book at {at}: off by {:.3} s", got - at);
        assert!((got - at).abs() < 0.05, "asked for {at}, got {got}");
    }
}

#[test]
fn chapters_of_mp3() {
    let meta = shed().join("mp3.txt");
    std::fs::write(&meta, ";FFMETADATA1\ntitle=X\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=5000\nEND=9500\ntitle=Önе\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=9500\nEND=20000\ntitle=Two\n").unwrap();
    for v in ["3", "4"] {
        let f = make(&format!("chap{v}.mp3"), &["-f", "lavfi", "-i", "anullsrc=r=44100:cl=mono:d=20", "-f", "ffmetadata", "-i", meta.to_str().unwrap(), "-map_metadata", "1", "-map_chapters", "1", "-id3v2_version", v]);
        assert_eq!(chapters(&f), vec![(5.0, "Önе".to_string()), (9.5, "Two".into())], "version {v}");
        assert!(!is_book(&f), "twenty seconds are no book");
    }
    // Late first chapter in an MP4 file.
    let f = make("late.m4a", &["-f", "lavfi", "-i", "anullsrc=r=44100:cl=mono:d=20", "-f", "ffmetadata", "-i", meta.to_str().unwrap(), "-map_metadata", "1", "-map_chapters", "1"]);
    let c = chapters(&f);
    println!("late start: {c:?}");
    assert!(c.iter().any(|c| (c.0 - 5.0).abs() < 0.01 && c.1 == "Önе") && c.iter().any(|c| (c.0 - 9.5).abs() < 0.01 && c.1 == "Two"));

    // Written by hand: a tag with zeros put in, a picture inside a chapter before its title, and chapters out of order.
    let frame = |name: &[u8], body: &[u8]| [name, &(body.len() as u32).to_be_bytes()[..], &[0, 0][..], body].concat();
    let wide = |s: &str| [vec![1, 0xff, 0xfe], s.encode_utf16().flat_map(u16::to_le_bytes).collect()].concat();
    let chap = |id: &[u8], ms: u32, sub: &[u8]| frame(b"CHAP", &[id, &[0][..], &ms.to_be_bytes()[..], &(ms + 1).to_be_bytes()[..], &[0xff; 8][..], sub].concat());
    let tag = [
        frame(b"TIT2", &wide("All")),
        chap(b"b", 0xff00, &[frame(b"APIC", &[0xff; 5000]), frame(b"TIT2", &wide("Second"))].concat()),
        chap(b"a", 0, &[]),
        chap(b"c", 90_000, &frame(b"TIT2", b"\0Third\0junk")),
    ]
    .concat();
    let mut out = Vec::new();
    for (i, b) in tag.iter().enumerate() {
        out.push(*b);
        if *b == 0xff && tag.get(i + 1).is_none_or(|n| *n == 0 || *n >= 0xe0) {
            out.push(0);
        }
    }
    let n = out.len() as u32;
    let head = [b"ID3\x03\0\x80".to_vec(), vec![(n >> 21) as u8 & 127, (n >> 14) as u8 & 127, (n >> 7) as u8 & 127, n as u8 & 127]].concat();
    let c = chapters_in(&mut io::Cursor::new([head, out].concat())).unwrap();
    assert_eq!(c, vec![(0.0, "Chapter 1".to_string()), (65.28, "Second".into()), (90.0, "Third".into())]);
}

#[test]
fn folders_that_are_books() {
    let d = shed().join("library");
    let _ = std::fs::remove_dir_all(&d);
    let quiet = |d: u32| format!("anullsrc=r=22050:cl=mono:d={d}");
    let hour = make("half.mp3", &["-f", "lavfi", "-i", &quiet(2000), "-b:a", "8k"]);
    let song = make("song.mp3", &["-f", "lavfi", "-i", &quiet(200), "-b:a", "8k", "-metadata", "genre=Rock"]);
    let read = make("read.mp3", &["-f", "lavfi", "-i", &quiet(200), "-b:a", "8k", "-metadata", "genre=Audiobook", "-metadata", "album=The Read", "-metadata", "artist=R. Eader"]);
    let put = |from: &Path, to: &str| {
        let to = d.join(to);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(from, to).unwrap();
    };
    for i in [1, 2, 10] {
        put(&hour, &format!("Some Novel/Chapter {i}.mp3"));
        put(&song, &format!("Band - Record/{i:02} Song.mp3"));
        put(&hour, &format!("Long Sets/Mix {i}.mp3"));
        put(&read, &format!("Tagged/{i}.mp3"));
        put(&song, &format!("Audiobooks/Quiet One/{i}.mp3"));
        put(&song, &format!("Audiobooks/Two Discs/CD{i}/track.mp3"));
    }
    put(&song, "Audiobooks/Loose.mp3");
    put(&song, "Short/Part 1.mp3");
    put(&song, "Short/Part 2.mp3");
    for (name, want) in [
        ("Some Novel", true),
        ("Tagged", true),
        ("Audiobooks/Quiet One", true),
        ("Audiobooks/Two Discs", true),
        ("Audiobooks/Loose.mp3", true),
        ("Audiobooks", false),
        ("Band - Record", false),
        ("Band - Record/01 Song.mp3", false),
        ("Long Sets", false),
        ("Short", false),
    ] {
        assert_eq!(is_book(&d.join(name)), want, "{name}");
    }
    let b = book(&d.join("Some Novel")).unwrap();
    let names: Vec<_> = b.parts.iter().map(|p| p.title.as_str()).collect();
    assert_eq!(names, ["Chapter 1", "Chapter 2", "Chapter 10"]);
    assert_eq!(b.part(4100.0).map(|p| (p.0, p.1.round())), Some((2, 100.0)));
    assert_eq!(b.chapters().len(), 3);
    let t = book(&d.join("Tagged")).unwrap();
    assert_eq!((t.title.as_str(), t.author.as_str()), ("The Read", "R. Eader"));
    let mut all: Vec<_> = find_books(&d, &Stop::default()).iter().map(|b| b.path.strip_prefix(&d).unwrap().to_string_lossy().replace('\\', "/")).collect();
    all.sort();
    // Loose.mp3 is too small to be opened when looking through whole folders.
    assert_eq!(all, ["Audiobooks/Quiet One", "Audiobooks/Two Discs", "Some Novel", "Tagged"]);
}

// ---------------------------------------------------------------- streaming

#[test]
fn seeking_far_into_an_episode() {
    let (s, base) = host(Server::default(), &["cbr.mp3", "bare.mp3", "vbr.mp3", "front.m4a", "back.m4a", "book.m4b"]);
    for (name, off) in [("cbr.mp3", 0.1), ("bare.mp3", 0.1), ("vbr.mp3", 45.0), ("front.m4a", 0.05), ("back.m4a", 0.05), ("book.m4b", 0.05)] {
        for at in [0.0, 600.0, 3600.0, 5380.0] {
            let (n, b) = (s.asked.load(Relaxed), s.sent.load(Relaxed));
            let t = Instant::now();
            let sound = hear(Path::new(&format!("{base}/hop/{name}")), at, 1.5, Stop::default()).unwrap_or_else(|e| panic!("{name} at {at}: {e}"));
            let took = t.elapsed();
            let got = when(&sound);
            println!("{name} at {at}: off by {:.3} s, {took:?}, {} requests, {} KB sent", got - at, s.asked.load(Relaxed) - n, (s.sent.load(Relaxed) - b) >> 10);
            assert!((got - at).abs() < off, "{name} at {at}: got {got}");
            assert!(took < Duration::from_secs(2));
            assert!(s.sent.load(Relaxed) - b < 6 << 20, "read too much");
        }
    }
    let t = Instant::now();
    let c = chapters_web(&format!("{base}/hop/book.m4b"), Stop::default());
    println!("chapters of a streamed book in {:?}", t.elapsed());
    assert_eq!(c, chapters(&long("book.m4b")));
    // Every request says as little as possible.
    for l in s.log.lock().unwrap().iter() {
        assert!(l.to_lowercase().contains("user-agent: deadwax/0.1\r\n"), "{l}");
    }
}

/// With a changing bit rate, places already heard are found again exactly, even after a restart.
#[test]
fn changing_bit_rates_are_learned() {
    let (_, base) = host(Server::default(), &["vbr.mp3"]);
    let url = format!("{base}/vbr.mp3");
    let from = |at: f64| when(&hear(Path::new(&url), at, 1.5, Stop::default()).unwrap());
    println!("never heard: 700 is really {:.2}", from(700.0));
    HEARD.lock().unwrap().retain(|h| h.0 != url);
    let mut n = 0;
    let mut a = open(&url, 0.0, Stop::default()).unwrap();
    let mut b = vec![0; 64 << 10];
    while heard(&url, 1e9).is_none() && n < 800 && heard(&url, 720.0).is_none_or(|h| h.0 < 712.0) {
        n += 1;
        a.source.read_exact(&mut b).unwrap();
    }
    for at in [30.0, 333.3, 700.0] {
        let got = from(at);
        println!("heard before: {at} is really {got:.2}");
        assert!((got - at).abs() < 0.5);
    }
    println!("fifteen seconds on: {:.2}", from(727.0) - 712.0);
    let (d, db) = library("vbr");
    let one = Entry { guid: "1".into(), url: url.clone(), ..Default::default() };
    let show = keep(&db, &Feed { address: base.clone(), episodes: vec![one], ..Default::default() }).unwrap().0;
    let e = episodes(&db, show, 0, 1).unwrap().remove(0);
    save_position(&db, &Item::Episode(e.id), 555.0, LONG).unwrap();
    HEARD.lock().unwrap().retain(|h| h.0 != url);
    assert_eq!(position(&db, &Item::Episode(e.id)).unwrap(), (555.0, false));
    let got = from(555.0);
    println!("after a restart: 555 is really {got:.2}");
    assert!((got - 555.0).abs() < 1.0);
    HEARD.lock().unwrap().retain(|h| h.0 != url);
    let e = episode(&db, e.id).unwrap().unwrap();
    let got = when(&hear(&place(&d, &e), e.at, 1.5, Stop::default()).unwrap());
    assert!((got - 555.0).abs() < 1.0);
}

#[test]
fn a_whole_episode_in_little_memory() {
    let (s, base) = host(Server::default(), &["cbr.mp3"]);
    let whole = std::fs::read(long("cbr.mp3")).unwrap();
    let mut a = open(&format!("{base}/hop/cbr.mp3"), 0.0, Stop::default()).unwrap();
    let first = tag_size(&whole).unwrap() as usize;
    let (mut b, mut n, mut most, before) = (vec![0; 32 << 10], first, 0, memory());
    loop {
        let k = a.source.read(&mut b).unwrap();
        if k == 0 {
            break;
        }
        assert!(b[..k] == whole[n..n + k], "sound differs at {n}");
        n += k;
        let t = a.health.0.0.lock().unwrap();
        most = most.max(t.blocks.values().map(|b| b.0.capacity()).sum::<usize>());
    }
    println!("{} MB read in {} requests, at most {} KB held, process grew by {:.1} MB", n >> 20, s.asked.load(Relaxed), most >> 10, memory() - before);
    assert_eq!(n, whole.len());
    assert!(most <= 2 << 20);
}

#[test]
fn dropped_connections_are_survived() {
    let (s, base) = host(Server::default(), &["bare.mp3", "back.m4a"]);
    s.drop_after.store(200 << 10, Relaxed);
    let whole = std::fs::read(long("bare.mp3")).unwrap();
    let mut a = open(&format!("{base}/bare.mp3"), 0.0, Stop::default()).unwrap();
    let mut b = vec![0; 5 << 20];
    a.source.read_exact(&mut b).unwrap();
    assert!(b == whole[..b.len()]);
    println!("5 MB over {} lines, most of them broken", s.asked.load(Relaxed));
    // The server goes away for a few seconds, then comes back.
    s.code.store(503, Relaxed);
    let t = s.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(4));
        t.code.store(0, Relaxed);
    });
    let mut c = vec![0; 5 << 20];
    a.source.read_exact(&mut c).unwrap();
    assert!(c == whole[5 << 20..10 << 20]);
    assert_eq!(a.health.trouble(), None);
    let got = when(&hear(Path::new(&format!("{base}/back.m4a")), 3000.0, 1.5, Stop::default()).unwrap());
    assert!((got - 3000.0).abs() < 0.05);
}

#[test]
fn stopping_is_immediate() {
    let (s, base) = host(Server::default(), &["bare.mp3"]);
    let later = |stop: &Stop| {
        let asked = stop.asked.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            asked.store(1, Relaxed);
            Instant::now()
        })
    };
    let stop = Stop::default();
    let mut a = open(&format!("{base}/bare.mp3"), 0.0, stop.clone()).unwrap();
    let mut b = vec![0; 3 << 20];
    s.mute.store(1, Relaxed);
    let t = later(&stop);
    let e = a.source.read_exact(&mut b).unwrap_err();
    let late = t.join().unwrap().elapsed();
    println!("reading let go after {late:?}: {e}");
    assert!(late < Duration::from_millis(100));
    // And while opening, with a server that never answers.
    let stop = Stop::default();
    let t = later(&stop);
    assert_eq!(open(&format!("{base}/bare.mp3"), 0.0, stop).err().unwrap(), "stopped");
    let late = t.join().unwrap().elapsed();
    println!("opening let go after {late:?}");
    assert!(late < Duration::from_millis(100));
    s.mute.store(0, Relaxed);
}

#[test]
fn servers_that_cannot_jump() {
    let (_, base) = host(Server { whole: true, ..Default::default() }, &["bare.mp3", "front.m4a", "back.m4a"]);
    for name in ["bare.mp3", "front.m4a"] {
        for at in [0.0, 3600.0] {
            let t = Instant::now();
            let got = when(&hear(Path::new(&format!("{base}/{name}")), at, 1.5, Stop::default()).unwrap());
            println!("{name} at {at} without jumping: off by {:.3} s, {:?}", got - at, t.elapsed());
            assert!((got - at).abs() < 0.1, "{name} at {at}: {got}");
        }
    }
    let r = hear(Path::new(&format!("{base}/back.m4a")), 0.0, 1.0, Stop::default()).map(|s| s.len());
    assert_eq!(r.unwrap_err(), "This show’s server can’t stream that one. Download it to listen.");
}

#[test]
fn what_goes_wrong_is_said_plainly() {
    let (s, base) = host(Server::default(), &["bare.mp3"]);
    let put = |name: &str, b: Vec<u8>| s.files.lock().unwrap().insert(name.into(), Arc::new(b));
    put("/login.html", b"<html>".to_vec());
    put("/empty.mp3", vec![]);
    put("/noise.mp3", (0..200_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8 & 0x7f).collect());
    let why = |u: String| hear(Path::new(&u), 0.0, 1.0, Stop::default()).unwrap_err();
    assert_eq!(why(format!("{base}/gone.mp3")), "That isn’t on the show’s server any more.");
    assert_eq!(why(format!("{base}/login.html")), "The show’s server sent a web page instead of sound.");
    assert_eq!(why(format!("{base}/noise.mp3")), "Deadwax can’t play that kind of file.");
    assert_eq!(why(format!("{base}/empty.mp3")), "The show’s server sent an empty file.");
    let t = Instant::now();
    assert_eq!(why("http://127.0.0.1:9/x.mp3".into()), LOST);
    println!("nobody there: said so after {:?}", t.elapsed());
    // Another file turns up under the same address.
    let mut a = open(&format!("{base}/hop/bare.mp3"), 0.0, Stop::default()).unwrap();
    put("/bare.mp3", vec![0; 9 << 20]);
    let mut b = vec![0; 6 << 20];
    let e = a.source.read_exact(&mut b).unwrap_err();
    assert_eq!(e.to_string(), "This episode changed on its server. Play it again to go on.");
}

// ---------------------------------------------------------------- downloads and the library

fn library(name: &str) -> (PathBuf, Connection) {
    let d = shed().join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let db = connect(&d).unwrap();
    (d, db)
}

#[test]
fn downloads_go_on_where_they_stopped() {
    let (s, base) = host(Server::default(), &["bare.mp3"]);
    let whole = std::fs::read(long("bare.mp3")).unwrap();
    let (d, db) = library("downloads");
    let one = Entry { guid: "1".into(), title: "T".into(), url: format!("{base}/hop/bare.mp3?a=../../x"), ..Default::default() };
    let feed = Feed { address: format!("{base}/f"), title: "S".into(), episodes: vec![one], ..Default::default() };
    let show = keep(&db, &feed).unwrap().0;
    let e = episodes(&db, show, 0, 10).unwrap().remove(0);
    assert_eq!(place(&d, &e), PathBuf::from(&e.url));
    // Stopped a third of the way in.
    let stop = Stop::default();
    let third = whole.len() as u64 / 3;
    let r = download(&d, &e, &stop, |have, all| {
        assert_eq!(all, Some(whole.len() as u64));
        if have > third {
            stop.asked.store(1, Relaxed);
        }
    });
    assert_eq!(r.unwrap_err(), "stopped");
    // On again, over a line that keeps breaking.
    s.drop_after.store(9 << 20, Relaxed);
    let (n, first) = (s.sent.load(Relaxed), Mutex::new(0));
    let f = download(&d, &e, &Stop::default(), |have, _| {
        let mut f = first.lock().unwrap();
        if *f == 0 {
            *f = have;
        }
    })
    .unwrap();
    assert!(*first.lock().unwrap() > third, "started over");
    println!("{} of {} MB fetched the second time", (s.sent.load(Relaxed) - n) >> 20, whole.len() >> 20);
    assert!(std::fs::read(&f).unwrap() == whole);
    downloaded(&db, e.id, &f).unwrap();
    let e = episode(&db, e.id).unwrap().unwrap();
    assert_eq!(place(&d, &e), f);
    assert_eq!(std::fs::read_dir(d.join("episodes")).unwrap().count(), 1);
    delete_download(&db, &d, e.id).unwrap();
    assert!(!f.exists() && episode(&db, e.id).unwrap().unwrap().file.is_none());

    // The file changes between two tries: nothing of the old one may stay.
    let stop = Stop::default();
    let _ = download(&d, &e, &stop, |_, _| stop.asked.store(1, Relaxed));
    let other: Vec<u8> = whole[1000..].to_vec();
    s.files.lock().unwrap().insert("/bare.mp3".into(), Arc::new(other.clone()));
    assert!(std::fs::read(download(&d, &e, &Stop::default(), |_, _| {}).unwrap()).unwrap() == other);
    s.code.store(404, Relaxed);
    let mut gone = e.clone();
    gone.id = 99;
    assert_eq!(download(&d, &gone, &Stop::default(), |_, _| {}).unwrap_err(), "That isn’t on the show’s server any more.");
}

#[test]
fn shows_are_remembered() {
    let (s, base) = serve(Server::default());
    let item = |i: i64| format!("<item><title>E{i}</title><guid>g{i}</guid><pubDate>{i} Mar 2024 10:00 GMT</pubDate><itunes:duration>1000</itunes:duration><enclosure url='{base}/{i}.mp3' type='audio/mpeg'/></item>");
    let put = |r: std::ops::RangeInclusive<i64>| {
        let items: String = r.rev().map(item).collect();
        s.files.lock().unwrap().insert("/feed".into(), Arc::new(format!("<rss><channel><title>Show</title>{items}</channel></rss>").into_bytes()));
    };
    put(1..=5);
    let (d, db) = library("shows");
    let id = subscribe(&db, &format!("{base}/hop/feed")).unwrap();
    assert_eq!(subscribe(&db, &format!("{base}/hop/feed")).unwrap(), id);
    let titles = |v: Vec<Episode>| v.into_iter().map(|e| e.title).collect::<Vec<_>>();
    assert_eq!(titles(episodes(&db, id, 0, 3).unwrap()), ["E5", "E4", "E3"]);
    assert_eq!(titles(episodes(&db, id, 3, 3).unwrap()), ["E2", "E1"]);
    assert_eq!(titles(new_episodes(&db, 9).unwrap()), ["E5"]);
    let n = s.log.lock().unwrap().len();
    assert_eq!(refresh(&db, id).unwrap(), 0);
    assert!(s.log.lock().unwrap()[n..].iter().any(|l| l.to_lowercase().contains("if-none-match")));
    put(1..=7);
    assert_eq!(refresh(&db, id).unwrap(), 2);
    assert_eq!(titles(new_episodes(&db, 9).unwrap()), ["E7", "E6", "E5"]);
    let all = shows(&db).unwrap();
    assert_eq!((all.len(), all[0].episodes, all[0].fresh, all[0].problem.as_str()), (1, 7, 3, ""));

    let e = episodes(&db, id, 0, 9).unwrap();
    let (a, b) = (Item::Episode(e[0].id), Item::Book("D:\\Books\\It’s".into()));
    save_position(&db, &a, 100.0, 1000.0).unwrap();
    save_position(&db, &b, 5000.0, 90000.0).unwrap();
    assert_eq!(in_progress(&db, 9).unwrap().into_iter().map(|p| (p.item, p.at)).collect::<Vec<_>>(), [(b.clone(), 5000.0), (a.clone(), 100.0)]);
    db.execute("update progress set played=played-10 where item=?", [b.key()]).unwrap();
    assert_eq!(in_progress(&db, 9).unwrap()[0].item, a);
    assert_eq!(titles(new_episodes(&db, 9).unwrap()), ["E6", "E5"]);
    save_position(&db, &a, 990.0, 1000.0).unwrap();
    assert_eq!(position(&db, &a).unwrap(), (0.0, true));
    assert!(episode(&db, e[0].id).unwrap().unwrap().finished);
    save_position(&db, &a, 20.0, 1000.0).unwrap();
    assert_eq!(position(&db, &a).unwrap(), (20.0, false));
    mark_finished(&db, &b, true).unwrap();
    assert_eq!(position(&db, &b).unwrap(), (0.0, true));
    mark_finished(&db, &b, false).unwrap();
    assert_eq!(position(&db, &b).unwrap(), (0.0, false));

    // Trouble is noted, nothing is lost, and there is no asking again right away.
    s.code.store(500, Relaxed);
    assert_eq!(refresh(&db, id).unwrap_err(), "The show’s server answered 500.");
    assert_eq!(shows(&db).unwrap()[0].problem, "The show’s server answered 500.");
    let n = s.asked.load(Relaxed);
    assert_eq!(refresh_all(&db, 3600, &Stop::default()).unwrap(), 0);
    assert_eq!(s.asked.load(Relaxed), n);
    unsubscribe(&db, &d, id).unwrap();
    assert!(shows(&db).unwrap().is_empty() && in_progress(&db, 9).unwrap().is_empty());
    assert_eq!(subscribe(&db, "nonsense").unwrap_err(), "That isn’t a web address.");
}

/// Needs the internet: set RSIFY_TEST_SHOW to the name of a show.
#[test]
fn a_real_show() {
    let Ok(name) = std::env::var("RSIFY_TEST_SHOW") else { return };
    let t = Instant::now();
    let found = search(&name).unwrap();
    println!("{} shows in {:?}; first: {} by {}", found.len(), t.elapsed(), found[0].title, found[0].author);
    let (_, db) = library("live");
    let t = Instant::now();
    let id = subscribe(&db, &found[0].feed).unwrap();
    let s = shows(&db).unwrap().remove(0);
    println!("{} episodes in {:?}; cover {:?} bytes", s.episodes, t.elapsed(), picture(&s.cover).map(|p| p.len()));
    let t = Instant::now();
    println!("again: {} new in {:?}", refresh(&db, id).unwrap(), t.elapsed());
    for e in episodes(&db, id, 0, 2).unwrap() {
        println!("{} ({} s, {})", e.title, e.secs, e.kind);
        for at in [0.0, e.secs * 0.7, e.secs * 0.3] {
            let t = Instant::now();
            let s = hear(Path::new(&e.url), at, 2.0, Stop::default()).unwrap();
            println!("  at {at:.0}: {:.1} s of sound after {:?}, peak {:.2}", s.len() as f64 / 96000.0, t.elapsed(), s.iter().fold(0f32, |a, b| a.max(b.abs())));
            assert!(s.len() > 96000);
        }
    }
}
