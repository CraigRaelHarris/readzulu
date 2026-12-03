use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use eframe::egui;

const DEFAULT_FONT_SIZE: f32 = 16.0;
const MIN_FONT_SIZE: f32 = 8.0;
const MAX_FONT_SIZE: f32 = 72.0;
const ZOOM_STEP: f32 = 1.25;

const LIGHT_THEME_TEXT_COLOR: egui::Color32 = egui::Color32::from_gray(30);

const TTS_CONFIG_FILE: &str = "crikk-tts.txt";
const DEFAULT_TTS_VOICE: &str = "zu-ZA-ThandoNeural";
const CRIKK_TTS_API: &str = "https://crikk.com/api/tts/guest";
const CRIKK_TTS_PAGE: &str = "https://crikk.com/text-to-speech/zulu";
const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64)";
const TTS_TIMEOUT: Duration = Duration::from_secs(60);
const TTS_POLL_INTERVAL: Duration = Duration::from_millis(150);
const CRIKK_TEXT_LIMIT: usize = 5000;
const AUDIO_EXTENSIONS: [&str; 2] = ["mp3", "wav"];
const DICT_FILE: &str = "words.txt";

#[derive(Clone)]
struct Story {
    /// File name, e.g. `story1.txt`; determines the related audio file.
    name: String,
    text: String,
}

fn builtin_stories() -> Vec<Story> {
    [
        ("story1.txt", include_str!("../stories/story1.txt")),
        ("story2.txt", include_str!("../stories/story2.txt")),
        ("story3.txt", include_str!("../stories/story3.txt")),
    ]
    .into_iter()
    .map(|(name, text)| Story {
        name: name.to_owned(),
        text: text.to_owned(),
    })
    .collect()
}

/// Base data directories, in lookup order: current directory, then the
/// directory containing the executable.
fn data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd);
    }
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.to_owned()))
    {
        if !dirs.contains(&exe_dir) {
            dirs.push(exe_dir);
        }
    }
    dirs
}

/// Directories that may hold stories and their audio, in lookup order.
fn stories_search_dirs() -> Vec<PathBuf> {
    data_dirs().into_iter().map(|dir| dir.join("stories")).collect()
}

fn words_file_candidates() -> Vec<PathBuf> {
    data_dirs().into_iter().map(|dir| dir.join(DICT_FILE)).collect()
}

/// Built-in stories plus every extra `*.txt` file found in the `stories`
/// directories, appended in name order.
fn load_stories() -> Vec<Story> {
    let mut stories = builtin_stories();
    let builtin_names: Vec<String> = stories.iter().map(|s| s.name.clone()).collect();
    let mut seen: Vec<String> = Vec::new();
    let mut extras: Vec<Story> = Vec::new();
    for dir in stories_search_dirs() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_txt = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"));
            if !is_txt {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if builtin_names.iter().any(|b| b.eq_ignore_ascii_case(name))
                || seen.iter().any(|s| s.eq_ignore_ascii_case(name))
            {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path) {
                seen.push(name.to_owned());
                extras.push(Story {
                    name: name.to_owned(),
                    text,
                });
            }
        }
    }
    extras.sort_by(|a, b| a.name.cmp(&b.name));
    stories.extend(extras);
    stories
}

fn parse_dict(text: &str) -> HashMap<String, String> {
    let mut dict = HashMap::new();
    for line in text.lines() {
        if let Some((word, meaning)) = line.split_once('=') {
            dict.insert(word.trim().to_lowercase(), meaning.trim().to_string());
        }
    }
    dict
}

/// The embedded dictionary, overlaid with a `words.txt` found on disk (the
/// file this app appends newly imported words to).
fn load_dict() -> HashMap<String, String> {
    let mut dict = parse_dict(include_str!("../words.txt"));
    for path in words_file_candidates() {
        if let Ok(text) = std::fs::read_to_string(&path) {
            for (word, meaning) in parse_dict(&text) {
                dict.insert(word, meaning);
            }
            break;
        }
    }
    dict
}

fn normalize(word: &str) -> &str {
    word.trim_matches(|c: char| !c.is_alphanumeric())
}

#[derive(Clone)]
struct TtsConfig {
    voice: String,
}

fn parse_tts_config(text: &str) -> TtsConfig {
    let mut voice = None;
    for line in text.trim_start_matches('\u{feff}').lines() {
        if let Some((name, value)) = line.split_once('=') {
            if name.trim().eq_ignore_ascii_case("voice") {
                let value = value.trim();
                if !value.is_empty() {
                    voice = Some(value.to_owned());
                }
            }
        }
    }
    TtsConfig {
        voice: voice.unwrap_or_else(|| DEFAULT_TTS_VOICE.to_owned()),
    }
}

fn load_tts_config() -> TtsConfig {
    for dir in data_dirs() {
        if let Ok(text) = std::fs::read_to_string(dir.join(TTS_CONFIG_FILE)) {
            return parse_tts_config(&text);
        }
    }
    TtsConfig {
        voice: DEFAULT_TTS_VOICE.to_owned(),
    }
}

/// The `stories` directory new files are written to: the first one that
/// exists, or the current directory's (created if needed).
fn stories_write_dir() -> Result<PathBuf, String> {
    let dirs = stories_search_dirs();
    if let Some(existing) = dirs.iter().find(|d| d.is_dir()) {
        return Ok(existing.clone());
    }
    let dir = dirs
        .first()
        .cloned()
        .ok_or_else(|| "no directory to save stories in".to_owned())?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    Ok(dir)
}

fn story_file_stem(story_file: &str) -> &str {
    story_file
        .rsplit_once('.')
        .map_or(story_file, |(stem, _)| stem)
}

fn audio_candidates(story_file: &str) -> Vec<String> {
    let stem = story_file_stem(story_file);
    AUDIO_EXTENSIONS
        .iter()
        .map(|ext| format!("{stem}.{ext}"))
        .collect()
}

/// Reads the audio file related to a story (e.g. `stories/story1.mp3` for
/// `stories/story1.txt`), if one exists on disk.
fn load_related_audio(story_file: &str) -> Option<Vec<u8>> {
    for dir in stories_search_dirs() {
        for name in audio_candidates(story_file) {
            if let Ok(bytes) = std::fs::read(dir.join(name)) {
                return Some(bytes);
            }
        }
    }
    None
}

/// Writes synthesized audio next to the story text so it is reused on the
/// next run. Returns an error message instead of the audio on failure.
fn save_related_audio(story_file: &str, bytes: &[u8]) -> Result<(), String> {
    let dir = stories_write_dir()?;
    let path = dir.join(format!("{}.mp3", story_file_stem(story_file)));
    std::fs::write(&path, bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Strips a leading ID3v2 tag so concatenated chunks decode as one stream.
fn strip_id3_tag(bytes: &[u8]) -> &[u8] {
    if bytes.len() >= 10 && &bytes[0..3] == b"ID3" {
        let size = ((bytes[6] as usize & 0x7f) << 21)
            | ((bytes[7] as usize & 0x7f) << 14)
            | ((bytes[8] as usize & 0x7f) << 7)
            | (bytes[9] as usize & 0x7f);
        let end = 10 + size;
        if bytes.len() >= end {
            return &bytes[end..];
        }
    }
    bytes
}

/// Splits text into chunks of at most `limit` characters, breaking at word
/// boundaries (or hard-splitting single words longer than the limit).
fn split_text_chunks(text: &str, limit: usize) -> Vec<String> {
    fn flush(chunks: &mut Vec<String>, current: &mut String) {
        if !current.is_empty() {
            chunks.push(std::mem::take(current));
        }
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        if !current.is_empty() && current.len() + 1 + word.len() > limit {
            flush(&mut chunks, &mut current);
        }
        let mut rest = word;
        while rest.len() > limit {
            let mut cut = limit;
            while !rest.is_char_boundary(cut) {
                cut -= 1;
            }
            chunks.push(rest[..cut].to_owned());
            rest = &rest[cut..];
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(rest);
    }
    flush(&mut chunks, &mut current);
    chunks
}

fn crikk_http_error(code: u16) -> String {
    match code {
        400 => "Crikk error: HTTP 400 (text or voice rejected)".to_owned(),
        429 => "Crikk error: HTTP 429 (guest usage limit reached, try again later)".to_owned(),
        other => format!("Crikk error: HTTP {other}"),
    }
}

/// Synthesizes the story via the free Crikk Zulu text-to-speech tool and
/// returns MP3 bytes.
fn fetch_story_audio(voice: &str, story: &str) -> Result<Vec<u8>, String> {
    let chunks = split_text_chunks(story, CRIKK_TEXT_LIMIT);
    if chunks.is_empty() {
        return Err("The story is empty - nothing to speak".to_owned());
    }
    let mut audio = Vec::new();
    for chunk in chunks {
        let response = ureq::post(CRIKK_TTS_API)
            .config()
            .timeout_global(Some(TTS_TIMEOUT))
            .build()
            .header("User-Agent", BROWSER_USER_AGENT)
            .header("Referer", CRIKK_TTS_PAGE)
            .header("Origin", "https://crikk.com")
            .send_json(serde_json::json!({ "text": chunk, "voice": voice }))
            .map_err(|e| match e {
                ureq::Error::StatusCode(code) => crikk_http_error(code),
                other => format!("Crikk error: {other}"),
            })?;
        let bytes = response
            .into_body()
            .read_to_vec()
            .map_err(|e| format!("Crikk error: {e}"))?;
        audio.extend_from_slice(strip_id3_tag(&bytes));
    }
    Ok(audio)
}

/// Keeps file-name-safe characters and makes sure the name ends in `.txt`.
fn sanitize_story_file_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let clean = clean.trim_matches(|c| c == '-' || c == '.');
    let clean = if clean.is_empty() { "story" } else { clean };
    if clean.to_lowercase().ends_with(".txt") {
        clean.to_owned()
    } else {
        format!("{clean}.txt")
    }
}

/// Derives a name for an imported story that does not collide with the
/// existing stories or files already on disk.
fn unique_story_name(existing: &[Story], dir: &Path, desired: &str) -> String {
    let desired = sanitize_story_file_name(desired);
    let taken = |name: &str| {
        existing.iter().any(|s| s.name.eq_ignore_ascii_case(name)) || dir.join(name).exists()
    };
    if !taken(&desired) {
        return desired;
    }
    let stem = story_file_stem(&desired).to_owned();
    for n in 2.. {
        let candidate = format!("{stem}-{n}.txt");
        if !taken(&candidate) {
            return candidate;
        }
    }
    unreachable!()
}

/// Collects the words of an imported story that are missing from the
/// dictionary, in order of first appearance, lowercased and deduplicated.
fn extract_new_words(dict: &HashMap<String, String>, text: &str) -> Vec<String> {
    let mut new_words: Vec<String> = Vec::new();
    for token in text.split_whitespace() {
        let key = normalize(token).to_lowercase();
        if key.is_empty()
            || dict.contains_key(&key)
            || new_words.iter().any(|w| *w == key)
        {
            continue;
        }
        new_words.push(key);
    }
    new_words
}

/// The `words.txt` file new words are appended to: the first one that exists,
/// or one created next to the executable.
fn words_write_path() -> Result<PathBuf, String> {
    if let Some(existing) = words_file_candidates().into_iter().find(|p| p.is_file()) {
        return Ok(existing);
    }
    let base = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.to_owned()))
        .or_else(|| std::env::current_dir().ok())
        .ok_or_else(|| "no directory to save words.txt in".to_owned())?;
    Ok(base.join(DICT_FILE))
}

/// Appends `word =` lines (empty meaning - to be filled in) to the given
/// dictionary file.
fn append_new_words_to(path: &Path, new_words: &[String]) -> Result<(), String> {
    if new_words.is_empty() {
        return Ok(());
    }
    let mut content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    for word in new_words {
        content.push_str(&format!("{word} =\n"));
    }
    std::fs::write(path, content).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// Appends unknown words of an imported story to `words.txt`.
fn append_new_words(new_words: &[String]) -> Result<PathBuf, String> {
    let path = words_write_path()?;
    append_new_words_to(&path, new_words)?;
    Ok(path)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TtsState {
    Idle,
    Fetching(usize),
    Playing,
}

enum TtsEvent {
    Loaded {
        story: usize,
        audio: Vec<u8>,
        warning: Option<String>,
    },
    Error {
        story: usize,
        message: String,
    },
}

struct ReaderApp {
    dict: HashMap<String, String>,
    stories: Vec<Story>,
    story_index: usize,
    hovered_word: Option<String>,
    font_size: f32,
    tts_config: TtsConfig,
    tts_state: TtsState,
    tts_message: Option<String>,
    audio_cache: Vec<Option<Vec<u8>>>,
    device_sink: Option<rodio::MixerDeviceSink>,
    tts_player: Option<rodio::Player>,
    tts_tx: Sender<TtsEvent>,
    tts_rx: Receiver<TtsEvent>,
}

impl ReaderApp {
    fn new() -> Self {
        let (tts_tx, tts_rx) = mpsc::channel();
        let stories = load_stories();
        let story_count = stories.len();
        Self {
            dict: load_dict(),
            stories,
            story_index: 0,
            hovered_word: None,
            font_size: DEFAULT_FONT_SIZE,
            tts_config: load_tts_config(),
            tts_state: TtsState::Idle,
            tts_message: None,
            audio_cache: vec![None; story_count],
            device_sink: None,
            tts_player: None,
            tts_tx,
            tts_rx,
        }
    }

    fn zoom(&mut self, factor: f32) {
        self.font_size = (self.font_size * factor).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
    }

    fn meaning_of(&self, word: &str) -> String {
        match self.dict.get(&normalize(word).to_lowercase()) {
            Some(meaning) if !meaning.is_empty() => meaning.clone(),
            _ => "(no translation)".to_owned(),
        }
    }

    fn start_tts(&mut self) {
        self.tts_message = None;
        if let Some(audio) = self.audio_cache[self.story_index].clone() {
            self.play_audio(&audio);
            return;
        }
        self.tts_state = TtsState::Fetching(self.story_index);
        let voice = self.tts_config.voice.clone();
        let story = self.stories[self.story_index].clone();
        let story_index = self.story_index;
        let tx = self.tts_tx.clone();
        std::thread::spawn(move || {
            let (audio, warning) = match load_related_audio(&story.name) {
                Some(bytes) => (bytes, None),
                None => match fetch_story_audio(&voice, &story.text) {
                    Ok(bytes) => {
                        let warning = save_related_audio(&story.name, &bytes).err();
                        (bytes, warning)
                    }
                    Err(message) => {
                        let _ = tx.send(TtsEvent::Error {
                            story: story_index,
                            message,
                        });
                        return;
                    }
                },
            };
            let _ = tx.send(TtsEvent::Loaded {
                story: story_index,
                audio,
                warning,
            });
        });
    }

    /// Copies the picked text file into the `stories` directory as a new
    /// story and appends its unknown words to `words.txt`. Returns a message
    /// describing the import.
    fn import_story(&mut self, path: &Path) -> Result<String, String> {
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "story.txt".to_owned());
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if text.trim().is_empty() {
            return Err(format!("{file_name} is empty - nothing to import"));
        }
        let dir = stories_write_dir()?;
        let name = unique_story_name(&self.stories, &dir, &file_name);
        let path_in_stories = dir.join(&name);
        std::fs::write(&path_in_stories, &text)
            .map_err(|e| format!("cannot write {}: {e}", path_in_stories.display()))?;

        let new_words = extract_new_words(&self.dict, &text);
        let words_warning = append_new_words(&new_words).err();
        for word in &new_words {
            self.dict.insert(word.clone(), String::new());
        }
        self.stories.push(Story {
            name: name.clone(),
            text,
        });
        self.audio_cache.push(None);
        self.stop_tts();
        self.story_index = self.stories.len() - 1;
        self.hovered_word = None;

        let mut message = format!(
            "Imported {name}: {} new word(s) added to {DICT_FILE}",
            new_words.len()
        );
        if let Some(warning) = words_warning {
            message = format!("{message} (warning: {warning})");
        }
        Ok(message)
    }

    fn play_audio(&mut self, audio: &[u8]) {
        if self.device_sink.is_none() {
            match rodio::DeviceSinkBuilder::open_default_sink() {
                Ok(sink) => self.device_sink = Some(sink),
                Err(e) => {
                    self.tts_state = TtsState::Idle;
                    self.tts_message = Some(format!("Audio device error: {e}"));
                    return;
                }
            }
        }
        let play_result = match self.device_sink.as_ref() {
            Some(sink) => rodio::play(sink.mixer(), Cursor::new(audio.to_vec())),
            None => return,
        };
        match play_result {
            Ok(player) => {
                self.tts_player = Some(player);
                self.tts_state = TtsState::Playing;
            }
            Err(e) => {
                self.tts_state = TtsState::Idle;
                self.tts_message = Some(format!("Audio playback failed: {e}"));
            }
        }
    }

    fn stop_tts(&mut self) {
        self.tts_player = None;
        self.tts_state = TtsState::Idle;
    }

    fn process_tts_events(&mut self) {
        while let Ok(event) = self.tts_rx.try_recv() {
            match event {
                TtsEvent::Loaded {
                    story,
                    audio,
                    warning,
                } => {
                    let is_pending_fetch =
                        matches!(self.tts_state, TtsState::Fetching(s) if s == story);
                    if story < self.audio_cache.len() {
                        self.audio_cache[story] = Some(audio.clone());
                    }
                    if is_pending_fetch {
                        self.play_audio(&audio);
                        if self.tts_message.is_none() {
                            self.tts_message = warning;
                        }
                    }
                }
                TtsEvent::Error { story, message } => {
                    if matches!(self.tts_state, TtsState::Fetching(s) if s == story) {
                        self.tts_state = TtsState::Idle;
                        self.tts_message = Some(message);
                    }
                }
            }
        }
        if self.tts_state == TtsState::Playing
            && self
                .tts_player
                .as_ref()
                .is_none_or(|player| player.empty())
        {
            self.stop_tts();
        }
    }
}

impl eframe::App for ReaderApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.process_tts_events();
        if self.tts_state != TtsState::Idle {
            ui.ctx().request_repaint_after(TTS_POLL_INTERVAL);
        }

        let gesture_zoom = ui.input(|i| i.zoom_delta());
        if gesture_zoom > 0.0 && gesture_zoom != 1.0 {
            self.zoom(gesture_zoom);
        }

        egui::Panel::top("top_bar").show(ui, |ui| {
            let mut translation = match (&self.tts_message, &self.hovered_word) {
                (Some(message), _) => message.clone(),
                (None, Some(word)) => format!("{}: {}", word, self.meaning_of(word)),
                (None, None) => "Hover over a word to see its meaning".to_owned(),
            };
            let mut next_clicked = false;
            let mut add_clicked = false;
            let mut zoom_out_clicked = false;
            let mut zoom_in_clicked = false;
            egui::Sides::new().show(
                ui,
                |ui| {
                    next_clicked = ui
                        .button("Next story")
                        .on_hover_text("Advance to the next story, wrapping around")
                        .clicked();
                    add_clicked = ui
                        .button("Add story…")
                        .on_hover_text("Import a text file as a new story; its new words are added to words.txt")
                        .clicked();
                    let (tts_label, tts_enabled) = match self.tts_state {
                        TtsState::Idle => ("Read aloud", true),
                        TtsState::Fetching(_) => ("Loading…", false),
                        TtsState::Playing => ("Stop", true),
                    };
                    if ui
                        .add_enabled(tts_enabled, egui::Button::new(tts_label))
                        .on_hover_text("Speak this story in isiZulu (Crikk text-to-speech)")
                        .clicked()
                    {
                        match self.tts_state {
                            TtsState::Idle => self.start_tts(),
                            TtsState::Playing => self.stop_tts(),
                            TtsState::Fetching(_) => {}
                        }
                    }
                    zoom_out_clicked = ui
                        .button("-")
                        .on_hover_text("Zoom out (pinch or Ctrl+scroll also works)")
                        .clicked();
                    zoom_in_clicked = ui
                        .button("+")
                        .on_hover_text("Zoom in (pinch or Ctrl+scroll also works)")
                        .clicked();
                },
                |ui| {
                    ui.add_sized(
                        [ui.available_width(), 22.0],
                        egui::TextEdit::singleline(&mut translation).interactive(false),
                    );
                },
            );
            if zoom_out_clicked {
                self.zoom(1.0 / ZOOM_STEP);
            }
            if zoom_in_clicked {
                self.zoom(ZOOM_STEP);
            }
            if next_clicked {
                self.stop_tts();
                self.story_index = (self.story_index + 1) % self.stories.len();
                self.hovered_word = None;
                self.tts_message = None;
            }
            if add_clicked {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("Text file", &["txt"])
                    .set_title("Import a Zulu story")
                    .pick_file()
                {
                    match self.import_story(&path) {
                        Ok(message) | Err(message) => self.tts_message = Some(message),
                    }
                }
            }
        });

        egui::CentralPanel::default_margins().show(ui, |ui| {
            let mut hovered_word: Option<String> = None;
            let text_color = if ui.visuals().dark_mode {
                ui.visuals().text_color()
            } else {
                LIGHT_THEME_TEXT_COLOR
            };
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                ui.with_layout(
                    egui::Layout::left_to_right(egui::Align::TOP).with_main_wrap(true),
                    |ui| {
                        let font = egui::FontId::proportional(self.font_size);
                        for word in self.stories[self.story_index].text.split_whitespace() {
                            let text =
                                egui::RichText::new(word).font(font.clone()).color(text_color);
                            if ui.add(egui::Label::new(text).extend()).hovered() {
                                hovered_word = Some(normalize(word).to_owned());
                            }
                        }
                    },
                );
            });
            self.hovered_word = hovered_word;
        });
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([900.0, 600.0])
            .with_min_inner_size([420.0, 260.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Zulu Story Reader",
        options,
        Box::new(|_cc| Ok(Box::new(ReaderApp::new()))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_strips_surrounding_punctuation() {
        assert_eq!(normalize("Sawubona,"), "Sawubona");
        assert_eq!(normalize("(bese"), "bese");
        assert_eq!(normalize("emgwaqeni."), "emgwaqeni");
    }

    #[test]
    fn dict_lookups_are_case_insensitive() {
        let dict = load_dict();
        assert_eq!(
            dict.get("sawubona").map(String::as_str),
            Some("hello (I see you)")
        );
        assert!(dict.contains_key("emakethe"));
    }

    #[test]
    fn every_builtin_story_word_has_a_translation() {
        let dict = load_dict();
        for story in builtin_stories() {
            for word in story.text.split_whitespace() {
                let key = normalize(word).to_lowercase();
                assert!(dict.contains_key(&key), "missing translation for {key}");
            }
        }
    }

    #[test]
    fn builtin_stories_have_txt_names() {
        for story in builtin_stories() {
            assert!(story.name.ends_with(".txt"));
        }
    }

    #[test]
    fn loaded_stories_include_all_builtins() {
        let stories = load_stories();
        for builtin in builtin_stories() {
            assert!(
                stories
                    .iter()
                    .any(|s| s.name.eq_ignore_ascii_case(&builtin.name)),
                "built-in {} missing from loaded stories",
                builtin.name
            );
        }
    }

    #[test]
    fn zoom_in_and_out_clamp_to_bounds() {
        let mut app = ReaderApp::new();
        assert_eq!(app.font_size, DEFAULT_FONT_SIZE);
        for _ in 0..200 {
            app.zoom(ZOOM_STEP);
        }
        assert_eq!(app.font_size, MAX_FONT_SIZE);
        for _ in 0..200 {
            app.zoom(1.0 / ZOOM_STEP);
        }
        assert_eq!(app.font_size, MIN_FONT_SIZE);
    }

    #[test]
    fn tts_config_parses_voice_override() {
        let config = parse_tts_config("\u{feff}voice = zu-ZA-ThembaNeural\r\n");
        assert_eq!(config.voice, "zu-ZA-ThembaNeural");
    }

    #[test]
    fn tts_config_defaults_when_missing_or_empty() {
        assert_eq!(parse_tts_config("").voice, DEFAULT_TTS_VOICE);
        assert_eq!(parse_tts_config("voice =\n").voice, DEFAULT_TTS_VOICE);
        assert_eq!(parse_tts_config("token = x\nemail = y").voice, DEFAULT_TTS_VOICE);
    }

    #[test]
    fn audio_candidates_prefer_generated_mp3_then_wav() {
        assert_eq!(
            audio_candidates("story1.txt"),
            vec!["story1.mp3".to_owned(), "story1.wav".to_owned()]
        );
        assert_eq!(
            audio_candidates("notes.txt"),
            vec!["notes.mp3".to_owned(), "notes.wav".to_owned()]
        );
    }

    #[test]
    fn story_file_stem_handles_missing_extension() {
        assert_eq!(story_file_stem("story1.txt"), "story1");
        assert_eq!(story_file_stem("story1"), "story1");
    }

    #[test]
    fn sanitize_story_file_name_keeps_safe_chars_and_extension() {
        assert_eq!(sanitize_story_file_name("tale 1.txt"), "tale-1.txt");
        assert_eq!(sanitize_story_file_name("isizulu:story"), "isizulu-story.txt");
        assert_eq!(sanitize_story_file_name("umlando.TXT"), "umlando.TXT");
        assert_eq!(sanitize_story_file_name("??"), "story.txt");
    }

    #[test]
    fn unique_story_name_renames_collisions() {
        let existing: Vec<Story> = vec![Story {
            name: "tale.txt".to_owned(),
            text: String::new(),
        }];
        let dir = PathBuf::from(std::env::temp_dir());
        assert_eq!(unique_story_name(&existing, &dir, "new.txt"), "new.txt");
        assert_eq!(
            unique_story_name(&existing, &dir, "tale.txt"),
            "tale-2.txt"
        );
    }

    #[test]
    fn extract_new_words_skips_known_and_duplicates() {
        let mut dict = HashMap::new();
        dict.insert("sawubona".to_owned(), "hello".to_owned());
        let words = extract_new_words(&dict, "Sawubona, sawubona! induna inkosi.");
        assert_eq!(words, vec!["induna".to_owned(), "inkosi".to_owned()]);
        assert!(extract_new_words(&dict, "").is_empty());
        assert!(extract_new_words(&dict, "— ... !?").is_empty());
    }

    #[test]
    fn meaning_of_reports_missing_and_empty_entries_alike() {
        let mut app = ReaderApp::new();
        assert_eq!(app.meaning_of("definitelynotaword"), "(no translation)");
        app.dict.insert("unknowntome".to_owned(), String::new());
        assert_eq!(app.meaning_of("unknowntome"), "(no translation)");
        assert_eq!(app.meaning_of("Sawubona"), "hello (I see you)");
    }

    #[test]
    fn strip_id3_tag_removes_leading_tag_and_keeps_frames() {
        let tag = [
            b'I', b'D', b'3', 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05,
        ];
        let mut bytes = tag.to_vec();
        bytes.extend_from_slice(&[0x00; 5]); // tag payload counted by the size field
        bytes.extend_from_slice(&[0xff, 0xfb, 0x90, 0x00, 0x00]);
        assert_eq!(strip_id3_tag(&bytes), &[0xff, 0xfb, 0x90, 0x00, 0x00]);
    }

    #[test]
    fn strip_id3_tag_leaves_plain_audio_untouched() {
        let bytes = [0xff, 0xfb, 0x90, 0x00, 0x00];
        assert_eq!(strip_id3_tag(&bytes), &bytes);
        assert_eq!(strip_id3_tag(b"ID3"), b"ID3");
    }

    #[test]
    fn split_text_chunks_keeps_short_text_as_one_chunk() {
        let chunks = split_text_chunks("Sawubona igama lami", CRIKK_TEXT_LIMIT);
        assert_eq!(chunks, vec!["Sawubona igama lami".to_owned()]);
    }

    #[test]
    fn split_text_chunks_respects_limit_at_word_boundaries() {
        let text = "aaa bbb ccc ddd";
        let chunks = split_text_chunks(text, 7);
        assert_eq!(chunks, vec!["aaa bbb".to_owned(), "ccc ddd".to_owned()]);
    }

    #[test]
    fn split_text_chunks_hard_splits_oversized_words() {
        let chunks = split_text_chunks("aaaaaaaaaa", 4);
        assert_eq!(
            chunks,
            vec!["aaaa".to_owned(), "aaaa".to_owned(), "aa".to_owned()]
        );
    }

    #[test]
    fn split_text_chunks_empty_text_yields_no_chunks() {
        assert!(split_text_chunks("   ", CRIKK_TEXT_LIMIT).is_empty());
    }

    #[test]
    fn crikk_http_error_mentions_status() {
        assert!(crikk_http_error(500).contains("HTTP 500"));
        assert!(crikk_http_error(429).contains("429"));
    }

    #[test]
    #[ignore = "hits the live Crikk API - run explicitly with cargo test -- --ignored"]
    fn crikk_guest_api_synthesizes_zulu_mp3() {
        let audio = fetch_story_audio(DEFAULT_TTS_VOICE, "Sawubona.")
            .expect("Crikk guest TTS should succeed");
        assert!(!audio.is_empty());
        assert!(audio.len() >= 4);
        let starts_with_frame = audio[0] == 0xff && (audio[1] & 0xe0) == 0xe0;
        assert!(starts_with_frame, "expected an MPEG frame sync, got {:02x?}", &audio[0..4]);
    }

    #[test]
    fn related_audio_save_and_load_roundtrip() {
        let story_file = "roundtrip-test-story.txt";
        let bytes = vec![0xff, 0xfb, 1, 2, 3, 4];
        save_related_audio(story_file, &bytes).expect("save should succeed");
        let loaded = load_related_audio(story_file).expect("saved audio should be found");
        assert_eq!(loaded, bytes);
        let dirs = stories_search_dirs();
        let saved_in = dirs
            .iter()
            .find(|dir| dir.join("roundtrip-test-story.mp3").exists());
        assert!(saved_in.is_some(), "audio should be saved in a stories directory");
        for dir in dirs {
            let _ = std::fs::remove_file(dir.join("roundtrip-test-story.mp3"));
        }
        assert!(load_related_audio(story_file).is_none());
    }

    #[test]
    fn tts_audio_cache_has_slot_per_story() {
        let app = ReaderApp::new();
        assert_eq!(app.audio_cache.len(), app.stories.len());
        assert!(app.audio_cache.iter().all(|slot| slot.is_none()));
    }

    #[test]
    fn tts_loaded_event_is_cached_for_later_replay() {
        let mut app = ReaderApp::new();
        let story = app.stories.len() - 1;
        let _ = app.tts_tx.send(TtsEvent::Loaded {
            story,
            audio: vec![7, 7, 7],
            warning: None,
        });
        app.process_tts_events();
        assert_eq!(app.audio_cache[story], Some(vec![7, 7, 7]));
        assert_eq!(app.tts_state, TtsState::Idle);
    }

    #[test]
    fn tts_error_event_resets_state_and_shows_message() {
        let mut app = ReaderApp::new();
        app.tts_state = TtsState::Fetching(0);
        let _ = app
            .tts_tx
            .send(TtsEvent::Error { story: 0, message: "boom".to_owned() });
        app.process_tts_events();
        assert_eq!(app.tts_state, TtsState::Idle);
        assert_eq!(app.tts_message.as_deref(), Some("boom"));
    }

    #[test]
    fn tts_event_for_abandoned_story_does_not_disturb_current_state() {
        let mut app = ReaderApp::new();
        app.tts_state = TtsState::Fetching(0);
        let other = app.stories.len() - 1;
        let _ = app.tts_tx.send(TtsEvent::Error {
            story: other,
            message: "old story error".to_owned(),
        });
        let _ = app.tts_tx.send(TtsEvent::Loaded {
            story: other,
            audio: vec![1, 2, 3],
            warning: None,
        });
        app.process_tts_events();
        assert_eq!(app.tts_state, TtsState::Fetching(0));
        assert!(app.tts_message.is_none());
        assert_eq!(app.audio_cache[other], Some(vec![1, 2, 3]));
    }

    #[test]
    #[ignore = "writes into the repo stories/ and words.txt - run alone explicitly"]
    fn import_story_copies_file_adds_story_and_appends_words() {
        let dir = std::env::temp_dir().join(format!("readzulu-import-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("test-tale.txt");
        std::fs::write(&source, "Sawubona inkosana.").unwrap();

        let dict_backup = std::fs::read_to_string("words.txt").unwrap();
        let mut app = ReaderApp::new();
        let story_count = app.stories.len();
        let message = app
            .import_story(&source)
            .expect("import should succeed");
        assert!(message.contains("test-tale.txt"), "message: {message}");
        assert!(message.contains("1 new word"), "message: {message}");
        assert_eq!(app.stories.len(), story_count + 1);
        assert_eq!(app.story_index, story_count);
        assert_eq!(app.stories.last().unwrap().name, "test-tale.txt");
        assert_eq!(app.stories.last().unwrap().text, "Sawubona inkosana.");
        assert!(app.audio_cache.len() == app.stories.len());
        assert!(app.dict.contains_key("inkosana"));
        assert_eq!(app.meaning_of("inkosana"), "(no translation)");
        assert_eq!(app.meaning_of("Sawubona"), "hello (I see you)");
        assert!(stories_search_dirs()
            .iter()
            .any(|d| d.join("test-tale.txt").exists()));
        let words_on_disk = std::fs::read_to_string("words.txt").unwrap();
        assert!(words_on_disk.contains("inkosana ="));
        assert!(words_on_disk.starts_with(&dict_backup));

        // Re-importing the same file must rename, not overwrite.
        let message = app.import_story(&source).expect("re-import should succeed");
        assert!(message.contains("test-tale-2.txt"), "message: {message}");
        assert_eq!(app.stories.len(), story_count + 2);

        // Cleanup.
        for d in stories_search_dirs() {
            let _ = std::fs::remove_file(d.join("test-tale.txt"));
            let _ = std::fs::remove_file(d.join("test-tale-2.txt"));
        }
        std::fs::write("words.txt", &dict_backup).unwrap();
        let _ = std::fs::remove_file(&source);
        let _ = std::fs::remove_dir_all(&dir);
        let mut app = ReaderApp::new();
        assert_eq!(app.stories.len(), story_count);
        assert!(!app.dict.contains_key("inkosana"));
    }

    #[test]
    fn append_new_words_adds_lines_and_fixes_missing_newline() {
        let dir = std::env::temp_dir().join(format!("readzulu-append-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let words_file = dir.join(DICT_FILE);
        std::fs::write(&words_file, "sawubona = hello").unwrap();
        append_new_words_to(&words_file, &["inkosi".to_owned(), "induna".to_owned()])
            .expect("append should succeed");
        assert_eq!(
            std::fs::read_to_string(&words_file).unwrap(),
            "sawubona = hello\ninkosi =\ninduna =\n"
        );

        std::fs::remove_file(&words_file).unwrap();
        append_new_words_to(&words_file, &["umlando".to_owned()])
            .expect("append should create the file");
        assert_eq!(std::fs::read_to_string(&words_file).unwrap(), "umlando =\n");

        append_new_words_to(&words_file, &[]).expect("no-op succeeds");
        assert_eq!(std::fs::read_to_string(&words_file).unwrap(), "umlando =\n");

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
