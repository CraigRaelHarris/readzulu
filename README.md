# readzulu

A basic Windows desktop app for reading Zulu stories with instant word translations.

Built with [Rust](https://www.rust-lang.org/) and [egui](https://github.com/emilk/egui) (via `eframe`). The stories and the dictionary are text files embedded into the executable at compile time — no external files are needed at runtime.

## What it does

- Shows a Zulu story as read-only text in the main area of the window.
- Hover the mouse over any word and its meaning appears in the translation box at the top right.
- **Next story** button (top left) advances to the next story, wrapping around to the first.
- **Read aloud** button speaks the story in isiZulu using SpeechGen.io text-to-speech (see below). While speaking, the button turns into **Stop**.
- Zoom the story text in or out:
  - Touchpad pinch gesture (two fingers expand/contract)
  - Ctrl + mouse wheel
  - The `-` / `+` buttons next to **Next story**

If a word has no entry in the dictionary, the translation box shows `(no translation)`.

## Hearing the story (SpeechGen.io text-to-speech)

The **Read aloud** button uses [SpeechGen.io](https://speechgen.io), which offers real isiZulu voices. Default voice: `Thando` (female); alternatives include `Themba` (male) and about 45 others — see the [voice list](https://speechgen.io/index.php?r=api/voices). This needs a one-time setup:

1. Create an account at [speechgen.io](https://speechgen.io) and top up your balance (API access requires a paid account). Copy your API `token` from the [Dashboard](https://speechgen.io/en/profile/).
2. Create a file named `speechgen-tts.txt` next to `readzulu.exe` (or in the directory you run the app from):

   ```
   token = <your api token>
   email = <your account email>
   voice = Themba
   ```

   `voice` is optional (defaults to Thando).

3. Press **Read aloud**. The story is synthesized, downloaded, and played; it is cached in memory for instant replay. Speaking requires an internet connection; everything else in the app works offline.

`speechgen-tts.txt` contains a secret token — it is listed in `.gitignore` and must never be committed. Without the file, the button still works but shows a setup hint.

## Project layout

```
readzulu/
  Cargo.toml        Rust package manifest (eframe dependency)
  src/
    main.rs         Entire app: layout, hover lookup, zoom, embedded files
  stories/
    story1.txt      Zulu stories (embedded at compile time)
    story2.txt
    story3.txt
  words.txt         Shared dictionary, one "word = meaning" per line
  speechgen-tts.txt Optional SpeechGen API config (NOT in the repo - see above)
```

## Requirements

- Windows 10 or later
- [Rust toolchain](https://rustup.rs/) (MSVC target; the default `rustup` install on Windows includes it)

## How to run

From the project directory:

```
cargo run --release
```

Or build the executable once and run it directly:

```
cargo build --release
target\release\readzulu.exe
```

Run the unit tests:

```
cargo test
```

The tests verify punctuation handling, case-insensitive dictionary lookups, the TTS config parser, and that every word used in every story has a dictionary entry — so a failing test tells you exactly which word is missing a translation.

## Adding content

**Add a word:** open `words.txt` and add a line:

```
newword = its meaning
```

**Add a story:** create `stories/story4.txt`, then register it in `src/main.rs` by extending the `STORIES` constant:

```rust
const STORIES: [&str; 4] = [
    include_str!("../stories/story1.txt"),
    include_str!("../stories/story2.txt"),
    include_str!("../stories/story3.txt"),
    include_str!("../stories/story4.txt"),
];
```

Because everything is embedded with `include_str!`, you must rebuild (`cargo build --release`) after editing stories or the dictionary for changes to appear in the app.
