use std::collections::HashMap;
use std::io::Cursor;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use eframe::egui;

const STORIES: [&str; 3] = [
    include_str!("../stories/story1.txt"),
    include_str!("../stories/story2.txt"),
    include_str!("../stories/story3.txt"),
];

const DEFAULT_FONT_SIZE: f32 = 16.0;
const MIN_FONT_SIZE: f32 = 8.0;
const MAX_FONT_SIZE: f32 = 72.0;
const ZOOM_STEP: f32 = 1.25;

const LIGHT_THEME_TEXT_COLOR: egui::Color32 = egui::Color32::from_gray(30);

const TTS_CONFIG_FILE: &str = "speechgen-tts.txt";
const DEFAULT_TTS_VOICE: &str = "Thando";
const SPEECHGEN_API: &str = "https://speechgen.io/index.php?r=api/text";
const TTS_TIMEOUT: Duration = Duration::from_secs(60);
const TTS_POLL_INTERVAL: Duration = Duration::from_millis(150);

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
    token: Option<String>,
    email: String,
    voice: String,
}

impl TtsConfig {
    fn is_ready(&self) -> bool {
        self.token.as_deref().is_some_and(|t| !t.is_empty()) && !self.email.is_empty()
    }
}

fn parse_tts_config(text: &str) -> TtsConfig {
    let mut config = TtsConfig {
        token: None,
        email: String::new(),
        voice: DEFAULT_TTS_VOICE.to_owned(),
    };
    let text = text.trim_start_matches('\u{feff}');
    for line in text.lines() {
        if let Some((name, value)) = line.split_once('=') {
            let value = value.trim();
            match name.trim().to_lowercase().as_str() {
                "token" => config.token = Some(value.to_owned()),
                "email" => config.email = value.to_owned(),
                "voice" if !value.is_empty() => config.voice = value.to_owned(),
                _ => {}
            }
        }
    }
    config
}

fn load_tts_config() -> TtsConfig {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.to_owned()));
    for dir in exe_dir.into_iter().chain(std::env::current_dir().ok()) {
        if let Ok(text) = std::fs::read_to_string(dir.join(TTS_CONFIG_FILE)) {
            return parse_tts_config(&text);
        }
    }
    TtsConfig {
        token: None,
        email: String::new(),
        voice: DEFAULT_TTS_VOICE.to_owned(),
    }
}

/// The API returns `status` as a JSON number in some responses and as a
/// string in others, so accept both.
fn json_status(value: &serde_json::Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
}

fn fetch_story_wav(config: &TtsConfig, story: &str) -> Result<Vec<u8>, String> {
    let synth_response = ureq::post(SPEECHGEN_API)
        .config()
        .timeout_global(Some(TTS_TIMEOUT))
        .build()
        .send_form([
            ("token", config.token.as_deref().unwrap_or_default()),
            ("email", config.email.as_str()),
            ("voice", config.voice.as_str()),
            ("text", story),
            ("format", "wav"),
        ])
        .map_err(|e| match e {
            ureq::Error::StatusCode(code) => format!(
                "SpeechGen error: HTTP {code} (check token/email in {TTS_CONFIG_FILE})"
            ),
            other => format!("SpeechGen error: {other}"),
        })?;
    let result: serde_json::Value = synth_response
        .into_body()
        .read_json()
        .map_err(|e| format!("SpeechGen error: {e}"))?;
    match json_status(&result["status"]) {
        Some(1) => {}
        _ => {
            let error = result["error"]
                .as_str()
                .unwrap_or("synthesis failed (no error message)")
                .to_owned();
            return Err(format!("SpeechGen error: {error}"));
        }
    }
    let file_url = result["file"]
        .as_str()
        .ok_or_else(|| "SpeechGen error: no file link in response".to_owned())?;
    let audio_response = ureq::get(file_url)
        .config()
        .timeout_global(Some(TTS_TIMEOUT))
        .build()
        .call()
        .map_err(|e| format!("SpeechGen audio download failed: {e}"))?;
    audio_response
        .into_body()
        .read_to_vec()
        .map_err(|e| format!("SpeechGen audio download failed: {e}"))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TtsState {
    Idle,
    Fetching(usize),
    Playing,
}

enum TtsEvent {
    Loaded { story: usize, wav: Vec<u8> },
    Error { story: usize, message: String },
}

struct ReaderApp {
    dict: HashMap<String, String>,
    story_index: usize,
    hovered_word: Option<String>,
    font_size: f32,
    tts_config: TtsConfig,
    tts_state: TtsState,
    tts_message: Option<String>,
    wav_cache: Vec<Option<Vec<u8>>>,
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
            wav_cache: STORIES.iter().map(|_| None).collect(),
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
        if !self.tts_config.is_ready() {
            self.tts_message = Some(format!(
                "SpeechGen TTS not set up: create {TTS_CONFIG_FILE} next to readzulu.exe with lines 'token = <api token>' and 'email = <account email>'"
            ));
            return;
        }
        self.tts_message = None;
        if let Some(wav) = self.wav_cache[self.story_index].clone() {
            self.play_wav(&wav);
            return;
        }
        self.tts_state = TtsState::Fetching(self.story_index);
        let config = self.tts_config.clone();
        let story = STORIES[self.story_index].to_owned();
        let story_index = self.story_index;
        let tx = self.tts_tx.clone();
        std::thread::spawn(move || {
            let event = match fetch_story_wav(&config, &story) {
                Ok(wav) => TtsEvent::Loaded {
                    story: story_index,
                    wav,
                },
                Err(message) => TtsEvent::Error {
                    story: story_index,
                    message,
                },
            };
            let _ = tx.send(event);
        });
    }

    fn play_wav(&mut self, wav: &[u8]) {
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
            Some(sink) => rodio::play(sink.mixer(), Cursor::new(wav.to_vec())),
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
                TtsEvent::Loaded { story, wav } => {
                    let is_pending_fetch =
                        matches!(self.tts_state, TtsState::Fetching(s) if s == story);
                    self.wav_cache[story] = Some(wav.clone());
                    if is_pending_fetch {
                        self.play_wav(&wav);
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
                        .on_hover_text("Speak this story in isiZulu (SpeechGen.io)")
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
    fn tts_config_parses_token_email_and_voice() {
        let config = parse_tts_config("\u{feff}token = abc123\r\nemail = me@example.com\r\n\r\nvoice = Themba\r\n");
        assert_eq!(config.token.as_deref(), Some("abc123"));
        assert_eq!(config.email, "me@example.com");
        assert_eq!(config.voice, "Themba");
        assert!(config.is_ready());
    }

    #[test]
    fn tts_config_defaults_when_missing_or_incomplete() {
        let config = parse_tts_config("");
        assert!(config.token.is_none());
        assert_eq!(config.voice, DEFAULT_TTS_VOICE);
        assert!(!config.is_ready());

        let config = parse_tts_config("email = me@example.com");
        assert!(config.token.is_none());
        assert!(!config.is_ready());

        let config = parse_tts_config("token = t");
        assert!(!config.is_ready());
        let config = parse_tts_config("token = t\nemail = me@example.com");
        assert!(config.is_ready());
    }

    #[test]
    fn json_status_accepts_numbers_and_strings() {
        assert_eq!(json_status(&serde_json::json!(1)), Some(1));
        assert_eq!(json_status(&serde_json::from_str::<serde_json::Value>("\"1\"").unwrap()), Some(1));
        assert_eq!(json_status(&serde_json::json!("ready")), None);
        assert_eq!(json_status(&serde_json::Value::Null), None);
    }

    #[test]
    fn tts_wav_cache_has_slot_per_story() {
        let app = ReaderApp::new();
        assert_eq!(app.wav_cache.len(), STORIES.len());
        assert!(app.wav_cache.iter().all(|slot| slot.is_none()));
    }

    #[test]
    fn start_tts_without_config_shows_setup_hint() {
        let mut app = ReaderApp::new();
        app.tts_config.token = None;
        app.tts_config.email.clear();
        app.start_tts();
        assert_eq!(app.tts_state, TtsState::Idle);
        assert!(app.tts_message.as_deref().unwrap().contains("speechgen-tts.txt"));
    }

    #[test]
    fn tts_loaded_event_is_cached_for_later_replay() {
        let mut app = ReaderApp::new();
        let _ = app
            .tts_tx
            .send(TtsEvent::Loaded { story: 1, wav: vec![7, 7, 7] });
        app.process_tts_events();
        assert_eq!(app.wav_cache[1], Some(vec![7, 7, 7]));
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
            wav: vec![1, 2, 3],
        });
        app.process_tts_events();
        assert_eq!(app.tts_state, TtsState::Fetching(0));
        assert!(app.tts_message.is_none());
        assert_eq!(app.wav_cache[2], Some(vec![1, 2, 3]));
    }
}
