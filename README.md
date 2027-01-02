<p align="center"><img src="ui/deadwax.png" width="112" alt=""></p>
<h1 align="center">Deadwax</h1>
<p align="center">A true-black music player for Windows. Your files, podcasts, audiobooks and Spotify, without a browser inside.</p>
<p align="center"><a href="https://github.com/alekangelov/deadwax/releases/latest"><b>Download for Windows</b></a> · <a href="https://alekangelov.github.io/deadwax/">Website</a></p>

![The shelf: one record open, the rest as spines](docs/shelf.png)

Dead wax is the blank black ring at the end of a record, between the last song and the label.

## What it does

- **Your music.** MP3, FLAC, AAC, ALAC, Ogg Vorbis and WAV, shown as a shelf of records. Playlists, likes, history, queue, mixes.
- **A seek bar that shows the song.** Every bar is as tall as the music is loud.
- **Sound.** Gapless, crossfade, ten-band equalizer, even volume, choice of output, sleep timer.
- **Podcasts.** Search or paste a feed, stream or download, speed without the chipmunk voice, skip silences.
- **Audiobooks.** `.m4b` and folders of numbered chapters. It remembers where you were.
- **Lyrics** from `.lrc` files, a full view, and a mini player that stays on top.
- **Video files**, which stop drawing when you minimise and keep playing.
- **Spotify**, with your own Premium account, through Spotify's own player. See below.
- **YouTube, sound only.** Paste a link or search.
- **Keeps playing when you close it**, down by the clock, with the window and its graphics gone.
- **Media keys and headphone buttons**, and anything you like pinned to the sidebar.

| | |
|---|---|
| ![Spotify home](docs/spotify.png) | ![Full view](docs/full.png) |
| ![An artist](docs/artist.png) | ![Records](docs/records.png) |

<sub>The bands, covers and playlists in these pictures are made up.</sub>

## Memory

Measured on one Windows 11 PC with an NVIDIA card. "Reserved" is all memory the program asked for (private bytes). Most of it in normal mode belongs to the graphics driver.

| | Reserved |
|---|---|
| Light mode | about 20 to 30 MB |
| Light mode, window closed and playing | about 20 MB |
| Normal | about 150 to 220 MB |
| Normal, window closed and playing | about 130 to 140 MB |
| Spotify's own player, only while you use Spotify | about 90 MB on top |

Task Manager shows much less than that after a while, as Deadwax lets Windows have back what it isn't using. Light mode is a switch in Settings. It turns off animations and draws without the graphics card.

## Install

Windows 10 (1809) or 11, 64-bit. Get the installer or the portable zip from [Releases](https://github.com/alekangelov/deadwax/releases/latest). The installer is for your user only and needs no administrator.

It isn't signed, so Windows will likely say **"Windows protected your PC"**. Press *More info*, then *Run anyway*. You can check the download against `SHA256SUMS.txt` first.

**Updates:** an installed Deadwax looks for a new version on GitHub a few times a day, and puts it in when you close it. Each one is signed, and anything unsigned is left alone. Turn it off in Settings. The portable one only tells you.

This is an early version, and it has been tested on a single computer. [Tell me what breaks.](https://github.com/alekangelov/deadwax/issues)

## Connecting Spotify

Press **Sign in with Spotify** and follow your browser. It takes a few minutes, once, because Spotify wants every listener to bring their own keys. You need Premium. Deadwax notices when a step is done and opens the next one:

1. Create an app on Spotify's developer page and copy its Client ID. Deadwax picks it up.
2. Say yes in your browser. Deadwax never sees your password.
3. Download Spotify's own player, Soloist. Deadwax finds the download and unpacks it. It may not be passed along with other apps.
4. Copy your Soloist key and press *Paste the key*.
5. Pick *Deadwax* once in Spotify's device list.

Soloist builds run out after 90 days. Deadwax tells you, and picks up the new download by itself.

## Privacy

There is no account, no tracking and no server of mine. Everything is kept in `%LOCALAPPDATA%\Deadwax`, and your Spotify sign-in is encrypted for your Windows user. Your Spotify front page and its covers are kept there too, so that it is there at once; disconnecting deletes them. Deadwax goes online for podcasts, YouTube and Spotify, when you use them, and to look for new episodes of shows you follow and for a new version of itself.

Uninstalling leaves that folder alone. Delete it if you want everything gone.

## Build it

You need [Rust](https://rustup.rs) and the Visual Studio C++ build tools.

```
cargo run --release
```

`release.ps1` makes the installer and the zip, and also needs Python, [Inno Setup 6](https://jrsoftware.org/isinfo.php) and a signing key for updates (your own goes with your own `src/release.pub`). Everything is built on my own computer; there is no CI.

Written in Rust, with [Slint](https://slint.dev) for the interface and [Symphonia](https://github.com/pdeljanov/Symphonia) for the sound. YouTube links are worked out with two scripts from [yt-dlp's ejs](https://github.com/yt-dlp/ejs), which save everyone a lot of trouble.

## The fine print

Deadwax is not made, endorsed or checked by Spotify or YouTube, and their names and logos are theirs. It uses Spotify's public interface and official player, and it talks to YouTube directly, which YouTube's terms may not allow. Whether to use either is up to you.

Licensed under the [GNU GPL, version 3](LICENSE). The typefaces are cut-down, renamed versions of Archivo and Geist, under the [Open Font License](ui/fonts). The licences of all other parts come with each download as `THIRD-PARTY.txt`.
