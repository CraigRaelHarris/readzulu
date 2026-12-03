use std::collections::HashMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use eframe::egui;

const STORIES: [&str; 3] = [
    include_str!("../stories/story1.txt"),
    include_str!("../stories/story2.txt"),
    include_str!("../stories/story3.txt"),
];
const STORY_FILES: [&str; STORIES.len()] = ["story1.txt", "story2.txt", "story3.txt"];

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

fn load_dict() -> HashMap<String, String> {
    let mut dict = HashMap::new();
    for line in include_str!("../words.txt").lines() {
        if let Some((word, meaning)) = line.split_once('=') {
            dict.insert(word.trim().to_lowercase(), meaning.trim().to_string());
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
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.to_owned()));
    for dir in std::env::current_dir().ok().into_iter().chain(exe_dir) {
        if let Ok(text) = std::fs::read_to_string(dir.join(TTS_CONFIG_FILE)) {
            return parse_tts_config(&text);
        }
    }
    TtsConfig {
        voice: DEFAULT_TTS_VOICE.to_owned(),
    }
}

/// Directories that may hold audio files related to a story, in lookup order.
fn audio_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        dirs.push(cwd.join("stories"));
    }
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.to_owned()))
    {
        let dir = exe_dir.join("stories");
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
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
    for dir in audio_search_dirs() {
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
    let dirs = audio_search_dirs();
    let dir = match dirs.iter().find(|d| d.is_dir()) {
        Some(existing) => existing.clone(),
        None => dirs
            .first()
            .cloned()
            .ok_or_else(|| "no directory to save audio in".to_owned())?,
    };
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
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
        Self {
            dict: load_dict(),
            story_index: 0,
            hovered_word: None,
            font_size: DEFAULT_FONT_SIZE,
            tts_config: load_tts_config(),
            tts_state: TtsState::Idle,
            tts_message: None,
            audio_cache: STORIES.iter().map(|_| None).collect(),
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
        self.dict
            .get(&normalize(word).to_lowercase())
            .cloned()
            .unwrap_or_else(|| "(no translation)".to_owned())
    }

    fn start_tts(&mut self) {
        self.tts_message = None;
        if let Some(audio) = self.audio_cache[self.story_index].clone() {
            self.play_audio(&audio);
            return;
        }
        self.tts_state = TtsState::Fetching(self.story_index);
        let voice = self.tts_config.voice.clone();
        let story = STORIES[self.story_index].to_owned();
        let story_file = STORY_FILES[self.story_index].to_owned();
        let story_index = self.story_index;
        let tx = self.tts_tx.clone();
        std::thread::spawn(move || {
            let (audio, warning) = match load_related_audio(&story_file) {
                Some(bytes) => (bytes, None),
                None => match fetch_story_audio(&voice, &story) {
                    Ok(bytes) => {
                        let warning = save_related_audio(&story_file, &bytes).err();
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
                    self.audio_cache[story] = Some(audio.clone());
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
            let mut zoom_out_clicked = false;
            let mut zoom_in_clicked = false;
            egui::Sides::new().show(
                ui,
                |ui| {
                    next_clicked = ui.button("Next story").clicked();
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
                self.story_index = (self.story_index + 1) % STORIES.len();
                self.hovered_word = None;
                self.tts_message = None;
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
                        for word in STORIES[self.story_index].split_whitespace() {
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
    fn every_story_word_has_a_translation() {
        let dict = load_dict();
        for story in STORIES {
            for word in story.split_whitespace() {
                let key = normalize(word).to_lowercase();
                assert!(dict.contains_key(&key), "missing translation for {key}");
            }
        }
    }

    #[test]
    fn every_story_has_a_registered_file_name() {
        assert_eq!(STORIES.len(), STORY_FILES.len());
        for file in STORY_FILES {
            assert!(file.ends_with(".txt"), "story file {file} lacks .txt");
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
        let dirs = audio_search_dirs();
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
        assert_eq!(app.audio_cache.len(), STORIES.len());
        assert!(app.audio_cache.iter().all(|slot| slot.is_none()));
    }

    #[test]
    fn tts_loaded_event_is_cached_for_later_replay() {
        let mut app = ReaderApp::new();
        let _ = app.tts_tx.send(TtsEvent::Loaded {
            story: 1,
            audio: vec![7, 7, 7],
            warning: None,
        });
        app.process_tts_events();
        assert_eq!(app.audio_cache[1], Some(vec![7, 7, 7]));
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
        let _ = app.tts_tx.send(TtsEvent::Error {
            story: 2,
            message: "old story error".to_owned(),
        });
        let _ = app.tts_tx.send(TtsEvent::Loaded {
            story: 2,
            audio: vec![1, 2, 3],
            warning: None,
        });
        app.process_tts_events();
        assert_eq!(app.tts_state, TtsState::Fetching(0));
        assert!(app.tts_message.is_none());
        assert_eq!(app.audio_cache[2], Some(vec![1, 2, 3]));
    }
}
