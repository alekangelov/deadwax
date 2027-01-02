//! Keeps Deadwax up to date. Each release has a small note saying what is newest, signed with a key
//! that never leaves the computer releases are made on. A newer installer is fetched quietly, and
//! runs when Deadwax is closed. A copy that wasn't installed only says that there is something new.
use crate::{App, Prefs, with};
use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey};
use sha2::{Digest, Sha256};
use slint::{ComponentHandle, Timer, TimerMode, Weak};
use std::{
    cell::{Cell, RefCell},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::LazyLock,
    time::Duration,
};

const KEY: &[u8] = include_bytes!("release.pub");
const PAGE: &str = "https://github.com/alekangelov/deadwax/releases";
/// More than any installer will ever be.
const MOST: u64 = 200 << 20;

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    let real = test("RSIFY_TEST_UPDATE").is_none();
    ureq::Agent::config_builder().user_agent("deadwax").https_only(real).timeout_connect(Some(Duration::from_secs(15))).timeout_global(Some(Duration::from_secs(900))).build().into()
});

thread_local! {
    static READY: RefCell<Option<New>> = const { RefCell::new(None) };
    static BUSY: Cell<bool> = const { Cell::new(false) };
    static AGAIN: Cell<bool> = const { Cell::new(false) };
    static CLOCK: Timer = Timer::default();
}

#[derive(Clone, Debug, PartialEq)]
struct New {
    version: String,
    sha256: String,
    size: u64,
    /// Where the installer is, once it is here.
    at: PathBuf,
}

fn test(_name: &str) -> Option<String> {
    #[cfg(any(test, feature = "drive"))]
    return std::env::var(_name).ok();
    #[cfg(not(any(test, feature = "drive")))]
    None
}

fn here() -> String {
    test("RSIFY_TEST_VERSION").unwrap_or(env!("CARGO_PKG_VERSION").into())
}

fn numbers(v: &str) -> Option<[u32; 3]> {
    let all: Vec<u32> = v.split('.').map(|n| n.parse().ok()).collect::<Option<_>>()?;
    all.try_into().ok()
}

fn newer(a: &str, b: &str) -> bool {
    numbers(a) > numbers(b)
}

/// Reads the note if its signature is right.
fn read(note: &[u8], signature: &[u8], key: &[u8]) -> Option<New> {
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, key).verify(note, signature).ok()?;
    let v: serde_json::Value = serde_json::from_slice(note).ok()?;
    let new = New { version: v["version"].as_str()?.into(), sha256: v["sha256"].as_str()?.to_lowercase(), size: v["size"].as_u64()?, at: PathBuf::new() };
    numbers(&new.version)?;
    (new.sha256.len() == 64 && new.size <= MOST).then_some(new)
}

fn fetch(url: &str, most: u64) -> Option<Vec<u8>> {
    AGENT.get(url).call().ok()?.body_mut().with_config().limit(most).read_to_vec().ok()
}

fn right(path: &Path, new: &New) -> bool {
    let Ok(mut f) = fs::File::open(path) else { return false };
    let (mut h, mut b, mut n) = (Sha256::new(), vec![0; 1 << 16], 0);
    while let Ok(k @ 1..) = f.read(&mut b) {
        h.update(&b[..k]);
        n += k as u64;
    }
    n == new.size && h.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>() == new.sha256
}

/// What is newest. Err if that can't be told.
fn look() -> Result<New, String> {
    let base = test("RSIFY_TEST_UPDATE").unwrap_or(format!("{PAGE}/latest/download"));
    let gone = || "Can’t reach GitHub right now.".to_string();
    let note = fetch(&format!("{base}/latest.json"), 1 << 16).ok_or_else(gone)?;
    let signature = fetch(&format!("{base}/latest.json.sig"), 1 << 12).ok_or_else(gone)?;
    read(&note, &signature, KEY).ok_or("The newest version isn’t signed the way it should be, so Deadwax leaves it alone.".into())
}

/// Gets the installer, unless it is here already.
fn get(mut new: New, dir: &Path) -> Result<New, String> {
    let name = format!("Deadwax-{}-setup.exe", new.version);
    let to = dir.join(&name);
    new.at = to.clone();
    if right(&to, &new) {
        return Ok(new);
    }
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let base = test("RSIFY_TEST_UPDATE").unwrap_or(format!("{PAGE}/download/v{}", new.version));
    let half = to.with_extension("part");
    let run = || -> Option<()> {
        let mut from = AGENT.get(&format!("{base}/{name}")).call().ok()?.into_body().into_reader().take(new.size + 1);
        let mut f = fs::File::create(&half).ok()?;
        std::io::copy(&mut from, &mut f).ok()?;
        f.flush().ok()
    };
    run().ok_or("The download didn’t work. Deadwax tries again later.")?;
    if !right(&half, &new) {
        let _ = fs::remove_file(&half);
        return Err("The download wasn’t what it should be, so it’s gone again.".into());
    }
    fs::rename(&half, &to).map_err(|e| e.to_string())?;
    Ok(new)
}

/// Whether this copy was put here by the installer.
fn installed() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    dir.join("unins000.exe").is_file().then_some(dir)
}

fn wanted() -> bool {
    with(|s, _| s.store.get("update").is_none_or(|v| v != "0")) == Some(true)
}

/// Looks for something newer. `asked` if the listener pressed the button, who then hears how it went.
pub fn check(app: &App, asked: bool) {
    let p = app.global::<Prefs>();
    if READY.with_borrow(|r| r.is_some()) || BUSY.replace(true) {
        return;
    }
    if asked {
        p.set_update_line("Looking…".into());
    }
    let dir = with(|s, _| s.store.dir.join("update"));
    let (app, fits) = (app.as_weak(), installed().is_some());
    std::thread::spawn(move || {
        let got = look().and_then(|new| {
            if !newer(&new.version, &here()) {
                // What was fetched for this version has done its work.
                if let Some(d) = &dir {
                    let _ = fs::remove_dir_all(d);
                }
                return Ok(None);
            }
            match &dir {
                Some(d) if fits => get(new, d).map(Some),
                _ => Ok(Some(new)),
            }
        });
        let _ = app.upgrade_in_event_loop(move |app| {
            BUSY.set(false);
            let p = app.global::<Prefs>();
            match got {
                Ok(Some(new)) => {
                    let ready = !new.at.as_os_str().is_empty();
                    let tried = with(|s, _| s.store.get("update-tried").as_deref() == Some(&new.version)) == Some(true);
                    let line = if ready && tried {
                        format!("{} is here, but didn’t go in last time.", new.version)
                    } else if ready { format!("{} is ready. It goes in when you close Deadwax.", new.version) } else { format!("{} is out.", new.version) };
                    p.set_update_line(line.as_str().into());
                    p.set_update_do(if ready { "Restart now" } else { "Get it" }.into());
                    if !asked {
                        with(|s, app| {
                            // Said once for each version.
                            if s.store.get("update-told").as_deref() != Some(&new.version) {
                                s.store.set("update-told", &new.version);
                                s.say(app, format!("Deadwax {line}"), None);
                            }
                        });
                    }
                    if ready {
                        READY.set(Some(new));
                    }
                }
                Ok(None) => p.set_update_line(format!("{} is the newest.", here()).into()),
                Err(why) if asked => p.set_update_line(why.into()),
                Err(why) => eprintln!("no update: {why}"),
            }
        });
    });
}

pub fn wire(app: &App) {
    let p = app.global::<Prefs>();
    p.set_update_line(format!("This is {}.", here()).into());
    p.set_update_do("Look now".into());
    p.set_update(wanted());
    let w = app.as_weak();
    p.on_update_press(move || {
        let Some(app) = w.upgrade() else { return };
        match app.global::<Prefs>().get_update_do().as_str() {
            "Restart now" => {
                AGAIN.set(true);
                // Not from in here, where the button is still at work.
                let _ = w.upgrade_in_event_loop(|app| crate::tray::quit(&app));
            }
            "Get it" => crate::spotify::browse(&format!("{PAGE}/latest")),
            _ => check(&app, true),
        }
    });
    #[cfg(feature = "drive")]
    if test("RSIFY_TEST_UPDATE").is_none() {
        return;
    }
    let now = |w: &Weak<App>| {
        if let Some(app) = w.upgrade().filter(|_| wanted()) {
            check(&app, false);
        }
    };
    let (a, b) = (app.as_weak(), app.as_weak());
    Timer::single_shot(Duration::from_secs(if cfg!(feature = "drive") { 1 } else { 20 }), move || now(&a));
    CLOCK.with(|c| c.start(TimerMode::Repeated, Duration::from_secs(6 * 3600), move || now(&b)));
}

/// The last thing before the end: what puts the new version in, if there is one. A version that
/// didn't go in once isn't tried again behind the listener's back.
pub fn last() -> Option<Command> {
    let new = READY.take()?;
    let (dir, again) = (installed()?, AGAIN.get());
    let (tried, log, playing) = with(|s, _| {
        (s.store.get("update-tried").as_deref() == Some(&new.version), s.store.dir.join("update.log"), s.playing)
    })?;
    if (!again && (tried || !wanted())) || !right(&new.at, &new) {
        return None;
    }
    with(|s, _| s.store.set("update-tried", &new.version));
    let mut c = Command::new(&new.at);
    c.args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // The installer wants its quotes inside the word, which Rust puts around it.
        c.raw_arg(format!("/DIR=\"{}\"", dir.display())).raw_arg(format!("/LOG=\"{}\"", log.display()));
    }
    if again {
        c.arg(if playing { "/relaunch=playing" } else { "/relaunch=quiet" });
    }
    Some(c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::{rand::SystemRandom, signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair}};

    #[test]
    fn versions_are_numbers() {
        assert!(newer("0.10.0", "0.9.9") && newer("1.0.0", "0.99.0") && !newer("0.2.0", "0.2.0") && !newer("0.1.9", "0.2.0"));
        assert!(!newer("zero", "0.2.0") && !newer("1.2", "0.2.0"));
    }

    #[test]
    fn only_a_signed_note_counts() {
        let pair = || {
            let d = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &SystemRandom::new()).unwrap();
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, d.as_ref()).unwrap()
        };
        let (mine, other) = (pair(), pair());
        let note = format!(r#"{{"version":"9.0.0","sha256":"{}","size":5}}"#, "AB".repeat(32));
        let sign = |k: &EcdsaKeyPair, t: &str| k.sign(&SystemRandom::new(), t.as_bytes()).unwrap();
        let (key, good) = (mine.public_key().as_ref(), sign(&mine, &note));
        assert_eq!(read(note.as_bytes(), good.as_ref(), key).unwrap().sha256, "ab".repeat(32));
        assert!(read(note.replace("9.0.0", "9.0.1").as_bytes(), good.as_ref(), key).is_none());
        assert!(read(note.as_bytes(), sign(&other, &note).as_ref(), key).is_none());
        assert!(read(note.as_bytes(), b"", key).is_none());
        // Signed, but not a version: no way to get a path of someone's choosing in.
        let odd = note.replace("9.0.0", "..\\\\..\\\\x");
        assert!(read(odd.as_bytes(), sign(&mine, &odd).as_ref(), key).is_none());
        assert_eq!((KEY.len(), KEY[0]), (65, 4));
    }

    #[test]
    fn a_wrong_file_is_noticed() {
        let p = std::env::temp_dir().join(format!("deadwax-update-{}", std::process::id()));
        fs::write(&p, "hello").unwrap();
        let mut new = New { version: "9.0.0".into(), sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824".into(), size: 5, at: p.clone() };
        assert!(right(&p, &new));
        new.size = 6;
        assert!(!right(&p, &new));
        new.size = 5;
        fs::write(&p, "hellp").unwrap();
        assert!(!right(&p, &new) && !right(Path::new("nowhere"), &new));
        let _ = fs::remove_file(p);
    }
}
