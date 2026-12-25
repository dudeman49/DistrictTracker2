> **Disclaimer:** AI assisted in the development of this program.

# District Tracker

Shows a streamer's viewers which district they are in. It follows the game's log
and keeps a text file up to date for OBS.

Works on Windows with **Toontown Rewritten** and **The Legend of Pirates Online
(TLOPO)**, separately or at the same time. It is a Rust rewrite of
[TTR-District-Tracker-1.1](https://github.com/dudeman49/TTR-District-Tracker-1.1).

![The Tracker tab, following both games](docs/screenshot.png)

## Features

- Finds the games by itself and picks up district changes within about a second
- One text file for both games, or separate files for each
- Clears the text when you leave, close the game, or close the tracker
- Knows when you're in Toontown's Welcome Valley, and which district it's in
- Updates TLOPO's district names automatically; every name can be edited
- Pause and resume each game, and a history of the districts you visited
- Can hide in an icon by the clock and start with Windows
- Light: close to no CPU while idle, and roughly 70-120 MB of memory

## Download

Get `district-tracker.exe` from the
[latest release](https://github.com/dudeman49/DistrictTracker2/releases/latest).
It is a single file and needs nothing else installed.

Windows may say "Windows protected your PC", because the file isn't signed. To open
it anyway, click **More info**, then **Run anyway**.

To update, close the tracker and replace the old file with the new one in the same
folder. Your settings and history are kept. The app tells you when there is a new
version; you can turn that off in Settings.

## Setup

1. Put `district-tracker.exe` in a folder where it can stay, and open it.
2. Click **Copy file path for OBS** at the top of the window.
3. In OBS, add a **Text (GDI+)** source, turn on **Read from file**, and paste
   the path.

After that, just have the app open. Turn on **Start with Windows** in Settings to
not have to think about that either.

Games are found from the running game, the list of installed programs, or the
usual folders. If that fails, choose the folder in Settings.

## The Tracker tab

The light on each game's card is green while its districts are being tracked, and
red when they aren't. Point at it to see why.

**Pause tracking** clears that game's text until you click **Resume tracking**,
which picks up where you are now. Districts you passed through in between stay out
of the history. A pause ends when the app is closed. To keep the last district on
stream until the game closes instead, turn off **Hide the district while tracking
is paused** in Settings.

Past districts are kept for a year, or as long as you choose in Settings.

## Text files

**Output mode** in Settings decides what is written:

- **Single unified file** (default): `now-playing.txt` follows whichever game
  you're in. If you're in a district in both, it shows the one that changed last,
  or what you choose.
- **Individual files**: each game has its own `district.txt`. You can add more.

**Output folder** decides where:

- **Next to the tracker** (default): the folder `district-tracker.exe` is in. If
  files can't be written there, as in Program Files, they go in
  `%APPDATA%\District Tracker`.
- **Game folders**: the folder each game is installed in. Only for individual files.
- **Custom folder**: any folder you like.

If the folder changes, also because you moved the app, paste the new path into OBS.
Outside the game folders, the names of individual files start with `ttr-` or
`tlopo-`, like `ttr-district.txt`.

You can change each file's name, its text, and what it shows when you're not
playing. The text can contain:

| Placeholder | Becomes |
| --- | --- |
| `{district}` | `Splat Summit` |
| `{game}` | `Toontown Rewritten` |
| `{time}` | how long you've been there, like `12m` or `1h 05m` |
| `{id}` | `5060` |

Under **Time format**, `{time}` can also look like `1h 04m 07s`, `1:04` or
`1:04:07`, or be written your own way. `{h}`, `{m}` and `{s}` are the numbers;
`{hh}`, `{mm}` and `{ss}` have at least two digits:

| Custom format | Becomes |
| --- | --- |
| `{h}h {m}m {s}s` | `1h 4m 7s` |
| `{m} min` | `64 min` |

Toontown's log has no times, so for a district you entered before opening the app,
`{time}` is left out, along with brackets around it.

If the tracker or the computer crashes, the last district stays in the file until
the tracker starts again.

## District names

The **Districts** tab shows each game's whole list. You can rename any district,
reset it, or add new ones. If you enter one the app doesn't know, the game's card
offers to name it.

- **Toontown Rewritten**: the names are built in, as its API doesn't list ids. If
  the game adds or renames a district, update it here.
- **Welcome Valley** is a place within your district, so both are shown, like
  `Welcome Valley (Zoink Falls)`. In Settings you can have the text files show only
  one of the two.
- **TLOPO**: the names come from <https://api.tlopo.com/shards/>. The app checks at
  startup, every hour, and when you enter a district it doesn't know. Names you
  changed yourself are kept. Nothing is requested while TLOPO is turned off.

## Icon by the clock

Minimizing hides the window. Click the icon by the clock to bring it back, or
right-click it to quit. Opening the app again also brings it back. In Settings you
can turn this off, or have the close button do the same.

## Your data

Settings, the history and TLOPO's district list are in
`%APPDATA%\District Tracker`. The app only goes online for TLOPO's
district list and to ask GitHub, once a day, whether there is a new version. Both
can be turned off.

## Build it yourself

Install [Rust](https://rustup.rs), then run this in the project folder:

```powershell
cargo build --release
```

The result is a single file, `target\release\district-tracker.exe`. It can be
copied anywhere and needs nothing else installed.

## Code

| File | What it does |
| --- | --- |
| `src/tracker.rs` | background thread that follows the logs and writes files |
| `src/games.rs` | what differs per game, including log parsing |
| `src/names.rs` | TLOPO district names from the API |
| `src/updates.rs` | tells when there is a new version |
| `src/web.rs` | small downloads for the two above |
| `src/config.rs` | settings |
| `src/history.rs` | saves past visits |
| `src/clock.rs` | times and dates in the format set in Windows |
| `src/app.rs` | the window |
| `src/tray.rs` | the icon by the clock |
| `src/mouse.rs` | keeps mouse movement from redrawing the window too often |
| `src/system.rs` | finding games, starting with Windows, single instance |

To publish a version, change it in `Cargo.toml`, run `cargo build`, commit, and push a
tag like `v1.2.3`. GitHub then builds the exe and puts it on the Releases page.

Run the tests with `cargo test`. One reads real TLOPO logs and is skipped unless
asked for:

```powershell
$env:DT_REAL_LOGS = "$env:LOCALAPPDATA\TLOPO\logs"; cargo test -- --include-ignored
```
