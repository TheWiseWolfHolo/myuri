//! The assistant window: one conversation with one assistant.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::text::{TextView, TextViewState};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    Animation, AnimationExt, AnyWindowHandle, App, AppContext, Bounds, ClipboardItem, Context, Div,
    ElementId, Entity, FontWeight, InteractiveElement, IntoElement, MouseButton, ObjectFit,
    ParentElement, Render, Rgba, FollowMode, ListAlignment, ListState, Stateful, StatefulInteractiveElement,
    Styled, StyledImage, Subscription, TitlebarOptions, WeakEntity, Window, WindowBounds,
    WindowControlArea, WindowOptions, div, img, px, relative, size, svg,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetWindowRect, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetForegroundWindow, SetWindowPos,
};

use myuri_core::catalog::{self, Catalog};
use myuri_core::config::{
    self, Assistant, ImageProvider, ModelRef, Provider, Purpose, Reasoning,
    SpeechProvider, SpeechSettings, ThemeChoice,
};
use myuri_core::edit::{self, Field};
use myuri_core::image::{ImageRequest, ImageSpec, ReferenceImage};
use myuri_core::plugins::{VoiceFeatures, voice_features};
use myuri_core::speech::Voice;

use crate::images::{self, ImageOptions};
use crate::imageview::{self, KeyOutcome, Lightbox, LightboxAction, LightboxItem, MediaImage};
use crate::secrets;
use crate::speech;
use myuri_core::gesture::Pos;
use myuri_core::history::{self, Conversation, Entry, SavedAudio, SavedCall};
use myuri_core::llm::{Event, Picture, Role, ToolCall, ToolResult, Turn};

use crate::mcp::Kit;

use crate::applog::info;
use crate::capture::{Content, ImageFormat};
use crate::chat::Route;
use crate::icon::Glyph;
use crate::net::Abort;
use crate::picker::{DefaultScope, ModelPicker, PickerDefaults, PickerEvent};
use crate::theme::{self, Palette};
use crate::{panel, win};

mod archive;
mod revision;
mod context;
mod delivery;
mod formula;
mod media;
mod task;
mod terms;
pub(crate) use terms::forget_temporary_terms;
mod result;
pub(crate) use delivery::answer_view;
use archive::Archive;
pub(crate) use archive::{delete_history, flush_history};
use myuri_core::history::{Receipt, Status, Usage};
use task::{Draft, Plan, Run};
use result::Proposal;

/// What the window needs to know to start.
pub struct Opening {
    pub source: String,
    pub quick: bool,
    pub issue: Option<String>,
    pub document: Option<crate::document::Selection>,
    pub edit_target: Option<crate::bridge::EditTarget>,
    pub assistant: Assistant,
    pub system: String,
    pub route: Result<Route, String>,
    pub content: Option<Content>,
    pub dark: bool,
    /// Where the panel was asked for; the window opens next to it.
    pub anchor: Pos,
    /// Every provider, for switching models.
    pub providers: Vec<Provider>,
    pub image_providers: Vec<ImageProvider>,
    pub speech_providers: Vec<SpeechProvider>,
    pub favorites: Vec<ModelRef>,
    pub image_favorites: Vec<ModelRef>,
    /// `[models] default` and `[image] default` from config.toml.
    pub default_chat: Option<ModelRef>,
    pub default_image: Option<ModelRef>,
    /// `[speech]` from config.toml: which provider/model listens and speaks.
    pub speech: SpeechSettings,
    pub catalog: Arc<Catalog>,
    /// A saved conversation to continue.
    pub resume: Option<Conversation>,
    pub resume_mode: Option<(Purpose, ModelRef)>,
}

/// What is open above the input box.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sheet {
    None,
    Models,
    Reasoning,
    Image(ImageParameter),
    Voice,
    Speed,
    Stability,
    Style,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ImageParameter {
    Size,
    Resolution,
    Quality,
    Format,
}

#[derive(Clone, Default)]
enum Mode {
    #[default]
    Chat,
    Image {
        provider_id: String,
        model: String,
    },
    Speech {
        provider_id: String,
        model: String,
    },
}

impl ImageOptions {
    fn get(&self, parameter: ImageParameter) -> Option<&str> {
        match parameter {
            ImageParameter::Size => self.size.as_deref(),
            ImageParameter::Resolution => self.resolution.as_deref(),
            ImageParameter::Quality => self.quality.as_deref(),
            ImageParameter::Format => self.format.as_deref(),
        }
    }

    fn set(&mut self, parameter: ImageParameter, value: String) {
        let slot = match parameter {
            ImageParameter::Size => &mut self.size,
            ImageParameter::Resolution => &mut self.resolution,
            ImageParameter::Quality => &mut self.quality,
            ImageParameter::Format => &mut self.format,
        };
        *slot = Some(value);
    }
}

impl ImageParameter {
    fn label(self) -> (&'static str, &'static str) {
        match self {
            Self::Size => ("image-size", "画幅"),
            Self::Resolution => ("image-resolution", "分辨率"),
            Self::Quality => ("image-quality", "质量"),
            Self::Format => ("image-format", "格式"),
        }
    }

    fn choices(self, spec: &ImageSpec) -> Vec<(String, String)> {
        match self {
            Self::Size => spec.sizes.clone(),
            Self::Quality => spec.qualities.clone(),
            Self::Resolution => spec.resolutions.iter().map(|v| (v.clone(), v.clone())).collect(),
            Self::Format => spec.formats.iter().map(|v| (v.clone(), v.clone())).collect(),
        }
    }
}

struct Attachment {
    image: ReferenceImage,
    media: Option<MediaImage>,
    from_original: bool,
}

#[derive(Clone)]
struct AudioCard {
    path: PathBuf,
    duration: Duration,
    summary: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Playing {
    Reply(usize),
    Clip(usize),
}

enum Reading {
    Saved(PathBuf),
    Unsaved(speech::Clip, String),
    Wav(Vec<u8>, Duration),
}

/// A generated picture saved to disk, with its preview.
#[derive(Clone)]
struct Shot {
    path: PathBuf,
    media: Option<MediaImage>,
}

/// Identifies one image inside the conversation for lightbox gallery indexing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GallerySlot {
    User(usize, usize),
    Shot(usize, usize),
}

/// Where a tool call stands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CallStatus {
    /// Just asked for by the model.
    Pending,
    /// The user has to allow it first.
    Waiting,
    Running,
    Review,
    Done,
    Failed,
    Unknown,
    Denied,
}

#[derive(Clone)]
struct CallState {
    call: ToolCall,
    status: CallStatus,
    /// What goes back to the model.
    result: String,
    /// Large responses stay local until the user chooses how much to return.
    review: Option<String>,
    abort: Option<Abort>,
    /// The arguments and the result are shown.
    open: bool,
}

impl CallState {
    fn validate_group(calls: &mut [Self], kit: &Kit) -> Result<(), String> {
        let mut ids = std::collections::HashSet::new();
        for state in calls {
            if state.call.id.is_empty() || !ids.insert(state.call.id.clone()) {
                return Err("工具请求编号为空或重复，本批未执行".into());
            }
            kit.validate_call(&state.call.name, &state.call.arguments)?;
            state.call.arguments = canonical_arguments(&state.call.arguments)?;
        }
        Ok(())
    }

    fn settled(&self) -> bool {
        matches!(
            self.status,
            CallStatus::Done | CallStatus::Failed | CallStatus::Denied | CallStatus::Unknown
        )
    }
}

fn canonical_arguments(raw: &str) -> Result<String, String> {
    let mut value: serde_json::Value = serde_json::from_str(raw).map_err(|_| "工具参数无效")?;
    if !value.is_object() { return Err("工具参数必须是对象".into()); }
    value.sort_all_objects();
    Ok(value.to_string())
}

/// How many times in a row the model may come back for more tools.
const MAX_ROUNDS: usize = 16;
/// Longer tool results are cut before they go to the model.
const MAX_RESULT: usize = 60_000;
const RESULT_PREVIEW: usize = 1500;

/// Capture helpers belong to the source message, including while that
/// message is parked in a draft. Deleting it also removes the shortcuts.
#[derive(Clone)]
struct Original {
    image: Option<Arc<ReferenceImage>>,
    document: Option<crate::document::Selection>,
}

#[derive(Clone)]
struct Message {
    original: Option<Original>,
    receipt: Receipt,
    plan: Option<Arc<Plan>>,
    role: Role,
    text: String,
    pictures: Vec<Picture>,
    /// Decoded media headers parallel to `pictures` (1:1).
    thumbs: Vec<Option<MediaImage>>,
    /// Pictures the assistant generated.
    shots: Vec<Shot>,
    audio: Option<AudioCard>,
    /// Replies are rendered as Markdown; user messages as written.
    view: Option<Entity<TextViewState>>,
    /// A long user message shown in full.
    expanded: bool,
    /// What the model thought before answering, where the provider shares it.
    thoughts: String,
    /// When the thinking began, and how long it took once the answer started.
    thinking_since: Option<Instant>,
    thought_for: Option<Duration>,
    thoughts_open: bool,
    /// Tools the assistant asked for in this message.
    calls: Vec<CallState>,
}

impl Message {
    /// A reply that has not received anything yet.
    fn blank(&self) -> bool {
        self.role == Role::Assistant
            && self.text.is_empty()
            && self.shots.is_empty()
            && self.audio.is_none()
            && self.thoughts.is_empty()
            && self.calls.is_empty()
    }
}

pub struct ChatView {
    quick: bool,
    quick_result: Option<crate::events::QuickResult>,
    // Expanding a short result is a view change, even during generation.
    history_after: u64,
    hidden: bool,
    anchor: Pos,
    topmost: bool,
    source: String,
    edit_target: Option<crate::bridge::EditTarget>,
    proposal: Option<Proposal>,
    applying: bool,
    run: Option<Run>,
    operation: u64,
    scope: u64,
    waiting_material: bool,
    quoting: bool,
    alternate: Option<Vec<Message>>,
    drafts: [Draft; 3],
    playback: Option<speech::PlaybackId>,
    reading: Option<Abort>,
    transcription: Option<Abort>,
    dictation_id: u64,
    draft_revision: u64,
    delayed_dictation: Option<String>,
    retry_speech: Option<(usize, bool)>,
    retry_playback: Option<usize>,
    unsaved_images: Option<media::PendingImages>,
    unsaved_audio: Option<speech::Clip>,
    saving_local: bool,
    close_requested: bool,
    next_material: bool,
    show_context: bool,
    term_editor: Option<terms::TermEditor>,
    preview_receipt: Option<usize>,
    retry_confirmation: Option<(usize, u64)>,
    handle: AnyWindowHandle,
    hwnd: isize,
    assistant: Assistant,
    glyph: Glyph,
    system: String,
    route: Result<Route, String>,
    mode: Mode,
    /// For this conversation; starts as the assistant's setting.
    reasoning: Option<Reasoning>,
    providers: Vec<Provider>,
    image_providers: Vec<ImageProvider>,
    speech_providers: Vec<SpeechProvider>,
    catalog: Arc<Catalog>,
    picker: Entity<ModelPicker>,
    sheet: Sheet,
    /// The sheet a mouse press just closed, so the same click on its button
    /// does not open it again.
    dismissed: Sheet,
    theme: ThemeChoice,
    palette: Palette,
    lightbox: Option<Lightbox>,
    messages: Vec<Message>,
    input: Entity<TextareaState>,
    editing: Option<usize>,
    edit_input: Entity<TextareaState>,
    scroll: ListState,
    /// The request in flight.
    abort: Option<Abort>,
    /// Counts requests, so events from a stopped one are recognized.
    generation: u64,
    image_options: ImageOptions,
    attachments: Vec<Attachment>,
    pending_reference: Option<ReferenceImage>,
    last_image_model: Option<ModelRef>,
    default_chat: Option<ModelRef>,
    default_image: Option<ModelRef>,
    default_speech: Option<ModelRef>,
    tts_options: speech::TtsOptions,
    voices: Vec<Voice>,
    voice_loading: bool,
    voice_error: Option<String>,
    voice_generation: u64,
    error: Option<String>,
    notice: Option<String>,
    notice_generation: u64,
    /// The user pinned the window: losing focus no longer closes it.
    keep_open: bool,
    /// Whether the window has had the keyboard yet.
    activated: bool,
    /// The reply whose copy button was just used.
    copied: Option<usize>,
    /// Complete routes, checked once when the window opens.
    asr: Option<(SpeechProvider, String)>,
    tts: Option<(SpeechProvider, String)>,
    /// The message being read out, and a counter against late results.
    speaking: Option<Playing>,
    speak_generation: u64,
    /// Reply index currently exporting TTS audio to disk.
    saving_speech: Option<usize>,
    /// An open microphone recording, when the user is dictating.
    recorder: Option<speech::Recorder>,
    /// A recording in flight being transcribed.
    transcribing: bool,
    _subscriptions: Vec<Subscription>,
    /// Under which id and creation time the conversation is saved.
    archive: Archive,
    created: u64,
    /// The assistant's tools and skills, gathered at the first request.
    kit: Option<Arc<Kit>>,
    kit_loading: bool,
    /// Servers whose tools need no further asking in this conversation.
    trusted: std::collections::HashSet<String>,
    /// Requests made in a row because the model asked for tools.
    rounds: usize,
}

pub fn open(opening: Opening, cx: &mut App) -> Option<(AnyWindowHandle, WeakEntity<ChatView>)> {
    let prefs = &opening.assistant.window;
    let name = opening.assistant.name.clone();
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(prefs.width as f32), px(prefs.height as f32)),
            cx,
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some(name.clone().into()),
            appears_transparent: true,
            traffic_light_position: None,
        }),
        window_min_size: Some(size(px(320.0), px(180.0))),
        // Shown once it is in place, so it never jumps across the screen.
        focus: !opening.quick,
        show: false,
        ..Default::default()
    };
    match gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| ChatView::new(opening, window, cx))
    }) {
        Ok((handle, view)) => Some((handle, view.downgrade())),
        Err(error) => {
            info!("window: cannot open \"{name}\": {error}");
            None
        }
    }
}

impl ChatView {
    fn new(opening: Opening, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let hwnd = match HasWindowHandle::window_handle(window).map(|handle| handle.as_raw()) {
            Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
            _ => 0,
        };
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 6)
                .placeholder("继续问")
        });
        let edit_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 10)
                .placeholder("编辑消息内容")
        });
        let catalog = opening.catalog;
        let initial_theme = config::load_settings(&crate::config_dir())
            .map(|settings| settings.panel.theme)
            .unwrap_or(if opening.dark {
                ThemeChoice::Dark
            } else {
                ThemeChoice::Light
            });
        let palette = theme::palette(opening.dark);
        let default_chat = opening.default_chat;
        let default_image = opening.default_image.filter(|reference| {
            opening
                .image_providers
                .iter()
                .any(|provider| provider.enabled && provider.id == reference.provider)
        });
        let default_speech = opening
            .speech
            .tts
            .as_deref()
            .and_then(ModelRef::parse);
        let initial_defaults = build_picker_defaults(
            &opening.assistant,
            default_chat.as_ref(),
            default_image.as_ref(),
            default_speech.as_ref(),
            opening.route.as_ref().ok(),
        );
        let picker = cx.new(|cx| {
            ModelPicker::new(
                opening.providers.clone(),
                opening.image_providers.clone(),
                opening.speech_providers.clone(),
                opening.favorites.clone(),
                opening.image_favorites.clone(),
                catalog.clone(),
                Purpose::Chat,
                palette,
                window,
                cx,
            )
            .with_defaults(initial_defaults)
        });
        let handle = Window::window_handle(window);
        let view = cx.weak_entity();
        let subscriptions = vec![
            cx.intercept_keystrokes(move |event, window, cx| {
                if Window::window_handle(window) != handle {
                    return;
                }
                let Some(view) = view.upgrade() else { return };
                // Compact results have no composer. Do not attach or change
                // models behind the scenes while the answer has focus.
                if view.read(cx).quick { return; }
                let keystroke = &event.keystroke;
                let ctrl = keystroke.modifiers.control
                    && keystroke.modifiers.number_of_modifiers() == 1;
                let plain = !keystroke.modifiers.modified();
                if view.read(cx).lightbox.is_some() {
                    if !plain && !ctrl {
                        return;
                    }
                    let vp = window.viewport_size();
                    let stage = Lightbox::stage_size((f32::from(vp.width), f32::from(vp.height)));
                    view.update(cx, |this, cx| {
                        let Some(lb) = this.lightbox.as_mut() else {
                            return;
                        };
                        match lb.handle_key(keystroke.key.as_str(), ctrl, stage) {
                            KeyOutcome::Close => {
                                this.close_lightbox(window, cx);
                                cx.stop_propagation();
                            }
                            KeyOutcome::Copy => {
                                this.lightbox_copy(cx);
                                cx.stop_propagation();
                            }
                            KeyOutcome::Handled => {
                                cx.stop_propagation();
                                cx.notify();
                            }
                            KeyOutcome::Ignored => {
                                // Keep stray typing and chat shortcuts from leaking behind the lightbox.
                                if plain || (ctrl && matches!(keystroke.key.as_str(), "v" | "m" | "enter")) {
                                    cx.stop_propagation();
                                }
                            }
                        }
                    });
                    return;
                }
                if !ctrl {
                    return;
                }
                match keystroke.key.as_str() {
                    "v" => {
                        view.update(cx, |this, cx| {
                            if this.sheet != Sheet::None
                                || this.editing.is_some()
                                || !this.can_attach()
                            {
                                return;
                            }
                            if let Some(image) =
                                crate::clipboard::read_image(HWND(this.hwnd as *mut _))
                                    .and_then(|image| {
                                        let bytes = match image.format {
                                            ImageFormat::Png => image.bytes,
                                            ImageFormat::Dib => {
                                                imageview::dib_to_bmp(&image.bytes)?
                                            }
                                        };
                                        ReferenceImage::from_bytes(bytes)
                                    })
                            {
                                this.attach(image);
                                cx.stop_propagation();
                                cx.notify();
                            }
                        });
                    }
                    "m" => {
                        view.update(cx, |this, cx| {
                            if this.sheet == Sheet::Models {
                                this.close_sheet(window, cx);
                            } else {
                                this.chip_clicked(Sheet::Models, window, cx);
                            }
                            cx.stop_propagation();
                        });
                    }
                    "enter" => {
                        view.update(cx, |this, cx| {
                            if let Some(index) = this.editing {
                                let is_user = this
                                    .messages
                                    .get(index)
                                    .is_some_and(|m| m.role == Role::User);
                                this.save_edit(is_user, window, cx);
                                cx.stop_propagation();
                            }
                        });
                    }
                    _ => {}
                }
            }),
            cx.subscribe_in(
                &picker,
                window,
                |this, _, event: &PickerEvent, window, cx| match event {
                    PickerEvent::Chosen(purpose, reference) => {
                        // Allow switching models during an active request without
                        // interrupting it; the new selection applies to the next turn.
                        this.choose_model(*purpose, reference, window, cx);
                        this.close_sheet(window, cx);
                    }
                    PickerEvent::SetDefault {
                        purpose,
                        model,
                        scope,
                    } => {
                        this.set_default(*purpose, model, *scope, window, cx);
                    }
                    PickerEvent::ToggleFavorite(purpose, model) => {
                        this.toggle_favorite(*purpose, model, cx);
                    }
                    PickerEvent::Dismissed => this.close_sheet(window, cx),
                },
            ),
            cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    // Enter ends a dictation; the second Enter sends the message.
                    InputEvent::PressEnter { shift: false, .. } if this.recorder.is_some() => {
                        this.finish_recording(window, cx)
                    }
                    InputEvent::PressEnter { shift: false, .. } => this.submit(window, cx),
                    InputEvent::Change => { this.draft_revision += 1; this.close_requested = false; cx.notify() },
                    _ => {}
                },
            ),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.activated = true;
                } else if this.activated && !this.quick && this.assistant.window.close_on_blur && !this.keep_open
                    && !this.busy() && !this.has_draft(cx) && !this.applying && !this.close_requested {
                    window.remove_window();
                }
            }),
            cx.observe_window_appearance(window, |this, window, cx| {
                let theme = this.theme;
                this.sync_theme(theme, window, cx);
            }),
            cx.observe_keystrokes(|this, event, window, cx| {
                let keystroke = &event.keystroke;
                if keystroke.modifiers.modified() || Window::window_handle(window) != this.handle {
                    return;
                }
                if keystroke.key.as_str() != "escape" {
                    return;
                }
                if this.lightbox.is_some() {
                    this.close_lightbox(window, cx);
                } else if this.recorder.is_some() || this.transcribing {
                    this.cancel_dictation();
                    cx.notify();
                } else if this.editing.is_some() {
                    this.cancel_edit(window, cx);
                } else if this.sheet != Sheet::None {
                    this.close_sheet(window, cx);
                } else if this.busy() {
                    this.stop(cx);
                } else {
                    this.ask_close(window, cx);
                }
            }),
        ];
        let asr = speech_route(
            &opening.speech_providers,
            opening.speech.asr.as_deref(),
        );
        let tts = speech_route(
            &opening.speech_providers,
            opening.speech.tts.as_deref(),
        );
        let last_image_model = default_image.clone();
        let quick = opening.quick && opening.content.is_some() && opening.issue.is_none()
            && matches!(opening.assistant.task(), "translate" | "explain" | "polish" | "summarize" | "ocr")
            && opening.assistant.tools.is_empty() && opening.assistant.skills.is_empty()
            && opening.content.as_ref().is_some_and(|content| opening.assistant.sends(Some(content.kind())));
        let mut view = Self {
            quick,
            quick_result: None,
            history_after: 0,
            hidden: false,
            anchor: opening.anchor,
            topmost: opening.assistant.window.pinned,
            source: opening.source,
            edit_target: opening.edit_target,
            proposal: None,
            applying: false,
            run: None,
            operation: 0,
            scope: 0,
            waiting_material: false,
            quoting: false,
            alternate: None,
            drafts: Default::default(),
            playback: None,
            reading: None,
            transcription: None,
            dictation_id: 0,
            draft_revision: 0,
            delayed_dictation: None,
            retry_speech: None,
            retry_playback: None,
            unsaved_images: None,
            unsaved_audio: None,
            saving_local: false,
            close_requested: false,
            next_material: false,
            show_context: false,
            term_editor: None,
            preview_receipt: None,
            retry_confirmation: None,
            handle,
            hwnd,
            glyph: Glyph::of(&opening.assistant),
            reasoning: opening.assistant.reasoning,
            assistant: opening.assistant,
            system: opening.system,
            route: opening.route,
            mode: Mode::Chat,
            providers: opening.providers,
            image_providers: opening.image_providers,
            speech_providers: opening.speech_providers,
            catalog,
            picker,
            sheet: Sheet::None,
            dismissed: Sheet::None,
            theme: initial_theme,
            palette,
            lightbox: None,
            messages: Vec::new(),
            input,
            editing: None,
            edit_input,
            scroll: {
                let scroll = ListState::new(0, ListAlignment::Top, px(200.0));
                scroll.set_follow_mode(FollowMode::Tail);
                scroll
            },
            abort: None,
            generation: 0,
            image_options: ImageOptions::default(),
            attachments: Vec::new(),
            pending_reference: None,
            last_image_model,
            default_chat,
            default_image,
            default_speech,
            tts_options: speech::TtsOptions::default(),
            voices: Vec::new(),
            voice_loading: false,
            voice_error: None,
            voice_generation: 0,
            error: None,
            notice: None,
            notice_generation: 0,
            keep_open: false,
            activated: false,
            copied: None,
            asr,
            tts,
            speaking: None,
            speak_generation: 0,
            saving_speech: None,
            recorder: None,
            transcribing: false,
            archive: Archive::new(history::unique_id(), 0, cx),
            created: crate::historyview::now(),
            kit: None,
            kit_loading: false,
            trusted: Default::default(),
            rounds: 0,
            _subscriptions: subscriptions,
        };
        if let Some(conversation) = opening.resume {
            view.restore(conversation, cx);
        }
        if let Some((purpose, model)) = opening.resume_mode {
            view.choose_model(purpose, &model, window, cx);
        }
        if let Some(content) = opening.content {
            let kind = content.kind();
            let (turn, thumbs) = first_turn(content);
            view.push(turn, thumbs, cx);
            if let Some(message) = view.messages.last_mut() {
                message.original = Some(Original {
                    image: message.thumbs.first().and_then(Option::as_ref)
                        .and_then(|media| ReferenceImage::from_bytes(media.bytes().to_owned())).map(Arc::new),
                    document: opening.document,
                });
            }
            view.waiting_material = true;
            if opening.issue.is_none() && view.ready(cx) && view.assistant.sends(Some(kind)) {
                let (vision, tools) = view.route.as_ref().map(|route| route.capabilities(&view.catalog)).unwrap_or_default();
                let needs_vision = view.messages.last().is_some_and(|m| !m.pictures.is_empty());
                if (needs_vision && vision.is_none()) || (!view.assistant.tools.is_empty() && tools.is_none()) {
                    view.quick = false;
                    view.show_context = true;
                    view.error = Some("未确认模型支持本次输入。核对发送范围后可手动发送或更换模型".into());
                } else {
                    view.submit(window, cx);
                }
            }
        }
        if let Some(issue) = opening.issue {
            view.error = Some(issue);
        } else if matches!(view.mode, Mode::Chat) && let Err(reason) = &view.route {
            view.error = Some(reason.clone());
        }
        view.place(opening.anchor);
        if !view.quick {
            view.input.update(cx, |input, cx| input.focus(window, cx));
        }
        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            weak.upgrade().is_none_or(|view| view.update(cx, |view, cx| view.may_close(cx)))
        });
        view
    }

    /// Size the window, move it next to `anchor`, apply the always-on-top
    /// setting, then show it and give it the keyboard.
    fn place(&self, anchor: Pos) {
        let hwnd = HWND(self.hwnd as _);
        let prefs = &self.assistant.window;
        unsafe {
            let quiet = SWP_NOZORDER | SWP_NOACTIVATE;
            // Onto the right monitor first, so that its scaling is the one in force.
            let _ = SetWindowPos(
                hwnd,
                HWND::default(),
                anchor.x,
                anchor.y,
                0,
                0,
                quiet | SWP_NOSIZE,
            );
            let scale = win::scale_at(anchor);
            let want = if self.quick {
                ((430.0 * scale).round() as i32, (226.0 * scale).round() as i32)
            } else {
                ((prefs.width as f32 * scale).round() as i32, (prefs.height as f32 * scale).round() as i32)
            };
            let _ = SetWindowPos(
                hwnd,
                HWND::default(),
                0,
                0,
                want.0,
                want.1,
                quiet | SWP_NOMOVE,
            );
            // The invisible resize border counts toward the window's own size.
            let (mut outer, mut inner) = (RECT::default(), RECT::default());
            let _ = GetWindowRect(hwnd, &mut outer);
            let _ = GetClientRect(hwnd, &mut inner);
            let extent = (
                want.0 + (outer.right - outer.left) - inner.right,
                want.1 + (outer.bottom - outer.top) - inner.bottom,
            );
            let extent = match win::work_area_at(anchor) {
                Some(area) => (extent.0.min(area.right - area.left), extent.1.min(area.bottom - area.top)),
                None => extent,
            };
            let gap = (12.0 * scale).round() as i32;
            let (x, y) = match win::work_area_at(anchor) {
                Some(area) => panel::beside(anchor, extent, area, gap),
                None => (anchor.x, anchor.y),
            };
            let above = if self.topmost || self.quick {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            };
            let flags = if self.quick { SWP_SHOWWINDOW | SWP_NOACTIVATE } else { SWP_SHOWWINDOW };
            let _ = SetWindowPos(hwnd, above, x, y, extent.0, extent.1, flags);
            if !self.quick { let _ = SetForegroundWindow(hwnd); }
        }
    }

    /// Synchronize this open chat window with a new theme choice or OS appearance change.
    pub fn sync_theme(
        &mut self,
        theme: ThemeChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.theme = theme;
        let dark = theme::is_dark(theme, window.appearance());
        theme::apply_to_components(dark, cx);
        let palette = theme::palette(dark);
        self.palette = palette;
        self.picker.update(cx, |picker, cx| {
            picker.set_palette(palette);
            cx.notify();
        });
        cx.notify();
    }

    fn push(&mut self, turn: Turn, thumbs: Vec<Option<MediaImage>>, cx: &mut Context<Self>) {
        let view = (turn.role == Role::Assistant)
            .then(|| cx.new(|cx| TextViewState::markdown(&turn.text, cx)));
        self.messages.push(Message {
            original: None,
            receipt: self.run.as_ref().map_or_else(Receipt::default, |run| run.receipt.clone()),
            plan: self.run.as_ref().map(|run| run.plan.clone()),
            role: turn.role,
            text: turn.text,
            pictures: turn.pictures,
            thumbs,
            shots: Vec::new(),
            audio: None,
            view,
            expanded: false,
            thoughts: String::new(),
            thinking_since: None,
            thought_for: None,
            thoughts_open: false,
            calls: Vec::new(),
        });
    }

    /// Put a saved conversation back on screen, to be continued.
    fn restore(&mut self, mut conversation: Conversation, cx: &mut Context<Self>) {
        crate::historyview::restrict_media(&mut conversation);
        self.show_context = true;
        self.scope = conversation.messages.iter().rev().filter_map(|m| m.receipt.as_ref())
            .find(|r| r.purpose == Some(Purpose::Chat)).map_or(0, |r| r.scope);
        self.archive = Archive::new(conversation.id, conversation.revision, cx);
        self.operation = conversation.messages.iter().filter_map(|entry| entry.receipt.as_ref().map(|r| r.operation)).max().unwrap_or_default().max(1);
        self.created = conversation.created;
        let revision = self.assistant_revision();
        // Historical tool permissions are never imported into a new window.
        // Keep whole tool rounds visible locally, including arguments and results.
        let tool_rounds: std::collections::HashSet<_> = conversation.messages.iter()
            .filter(|entry| !entry.calls.is_empty()).filter_map(|entry| entry.receipt.as_ref().map(|r| r.operation)).collect();
        let same_assistant = conversation.assistant_id.as_ref().is_some_and(|id| id == &self.assistant.stable_id());
        for entry in conversation.messages {
            let role = if entry.role == "user" {
                Role::User
            } else {
                Role::Assistant
            };
            let pictures: Vec<Picture> = entry
                .pictures
                .into_iter()
                .map(|(mime, base64)| Picture { mime, base64 })
                .collect();
            let thumbs: Vec<Option<MediaImage>> = pictures
                .iter()
                .map(|picture| MediaImage::from_base64(&picture.mime, &picture.base64))
                .collect();
            let turn = match role {
                Role::User => Turn {
                    pictures,
                    ..Turn::user(entry.text)
                },
                Role::Assistant => Turn::assistant(entry.text),
            };
            self.push(turn, thumbs, cx);
            if let Some(message) = self.messages.last_mut() {
                message.receipt = entry.receipt.unwrap_or_default();
                if !same_assistant || message.receipt.assistant_revision != revision
                    || message.receipt.status != Status::Complete || !entry.calls.is_empty()
                    || tool_rounds.contains(&message.receipt.operation)
                {
                    message.receipt.excluded = true;
                }
                message.calls = entry
                    .calls
                    .into_iter()
                    .map(|saved| CallState {
                        abort: None,
                        status: if saved.unknown { CallStatus::Unknown }
                        else if saved.denied { CallStatus::Denied }
                        else if saved.failed {
                            CallStatus::Failed
                        } else {
                            CallStatus::Done
                        },
                        call: ToolCall {
                            id: saved.id,
                            name: saved.name,
                            arguments: saved.arguments,
                            echo: saved.echo,
                        },
                        result: saved.result,
                        review: None,
                        open: false,
                    })
                    .collect();
                message.thoughts = entry.thoughts;
                message.shots = entry
                    .shots
                    .into_iter()
                    .map(PathBuf::from)
                    .map(|path| Shot {
                        media: MediaImage::from_file(path.clone()),
                        path,
                    })
                    .collect();
                message.audio = entry.audio.map(|saved| AudioCard {
                    path: PathBuf::from(saved.path),
                    duration: Duration::from_millis(saved.duration_ms),
                    summary: saved.summary,
                });
            }
        }
    }

    /// Save the conversation as it stands, off the UI thread.
    fn remember(&self) {
        if self.quick || self.operation <= self.history_after { return; }
        let committed = &self.messages[..self.messages.len().saturating_sub(usize::from(self.waiting_material))];
        let last = committed.last().map(|m| &m.receipt);
        let conversation = Conversation {
            id: String::new(),
            revision: 0,
            assistant_id: Some(self.assistant.stable_id()),
            assistant: self.assistant.name.clone(),
            model: last.map(|r| r.model.clone()).unwrap_or_default(),
            purpose: last.and_then(|r| r.purpose),
            created: self.created,
            updated: crate::historyview::now(),
            messages: committed.iter()
                .map(|m| Entry {
                    receipt: Some(m.receipt.clone()),
                    role: if m.role == Role::User {
                        "user"
                    } else {
                        "assistant"
                    }
                    .into(),
                    text: m.text.clone(),
                    thoughts: m.thoughts.clone(),
                    pictures: m
                        .pictures
                        .iter()
                        .map(|p| (p.mime.clone(), p.base64.clone()))
                        .collect(),
                    shots: m
                        .shots
                        .iter()
                        .map(|shot| shot.path.display().to_string())
                        .collect(),
                    calls: m
                        .calls
                        .iter()
                        .map(|state| SavedCall {
                            id: state.call.id.clone(),
                            name: state.call.name.clone(),
                            arguments: state.call.arguments.clone(),
                            echo: state.call.echo.clone(),
                            result: state.result.clone(),
                            failed: state.status != CallStatus::Done,
                            denied: state.status == CallStatus::Denied,
                            unknown: matches!(state.status, CallStatus::Running | CallStatus::Unknown),
                        })
                        .collect(),
                    audio: m.audio.as_ref().map(|card| SavedAudio {
                        path: card.path.display().to_string(),
                        duration_ms: card.duration.as_millis().min(u128::from(u64::MAX)) as u64,
                        summary: card.summary.clone(),
                    }),
                })
                .collect(),
        };
        self.archive.enqueue(conversation);
    }

    fn model_reference(&self) -> Option<(Purpose, ModelRef)> {
        let (purpose, provider, model) = match &self.mode {
            Mode::Chat => {
                let route = self.route.as_ref().ok()?;
                (Purpose::Chat, &route.provider_id, &route.model)
            }
            Mode::Image { provider_id, model } => (Purpose::Images, provider_id, model),
            Mode::Speech { provider_id, model } => (Purpose::Speech, provider_id, model),
        };
        Some((
            purpose,
            ModelRef {
                provider: provider.clone(),
                model: model.clone(),
            },
        ))
    }

    fn image_route(&self) -> Option<(&ImageProvider, &str)> {
        let Mode::Image { provider_id, model } = &self.mode else {
            return None;
        };
        let provider = self
            .image_providers
            .iter()
            .find(|provider| provider.id == *provider_id && provider.enabled)?;
        Some((provider, model))
    }

    fn direct_speech_route(&self) -> Option<(&SpeechProvider, &str)> {
        let Mode::Speech { provider_id, model } = &self.mode else {
            return None;
        };
        let provider = self
            .speech_providers
            .iter()
            .find(|provider| provider.id == *provider_id && provider.enabled)?;
        Some((provider, model))
    }

    fn image_spec(&self) -> Option<ImageSpec> {
        let (provider, model) = self.image_route()?;
        Some(ImageSpec::for_plugin(provider.api, model, provider.plugin.as_deref().or(provider.vertex.then_some("vertex"))))
    }

    /// Whether the composer accepts pasted/attached images in the current mode.
    fn can_attach(&self) -> bool {
        matches!(self.mode, Mode::Chat)
            || self.image_spec().is_some_and(|spec| spec.supports_edit)
    }

    fn choose_model(
        &mut self,
        purpose: Purpose,
        reference: &ModelRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        if self.mode.purpose() != purpose && self.busy() {
            return self.show_notice("完成本次任务后再切换用途", cx);
        }
        self.swap_draft(purpose, window, cx);
        self.term_editor = None;
        self.voice_generation += 1;
        self.voice_loading = false;
        self.voice_error = None;
        let ModelRef { provider, model } = reference.clone();
        let placeholder = match purpose {
            Purpose::Chat => {
                self.mode = Mode::Chat;
                self.route = Route::to(&self.providers, reference);
                self.error = self.route.as_ref().err().cloned();
                "继续问"
            }
            Purpose::Images => {
                self.mode = Mode::Image {
                    provider_id: provider,
                    model,
                };
                if let Some((provider, model)) = self.image_route() {
                    let spec = ImageSpec::for_plugin(provider.api, model, provider.plugin.as_deref().or(provider.vertex.then_some("vertex")));
                    self.image_options = ImageOptions::new(provider, spec.clone());
                    if spec.supports_edit {
                        self.last_image_model = Some(reference.clone());
                        if let Some(image) = self.pending_reference.take() {
                            self.attach(image);
                        }
                    } else {
                        self.pending_reference = None;
                    }
                }
                "描述要生成或修改的图片"
            }
            Purpose::Speech => {
                self.mode = Mode::Speech {
                    provider_id: provider,
                    model,
                };
                self.voices.clear();
                if let Some((provider, _)) = self.direct_speech_route() {
                    let provider = provider.clone();
                    self.tts_options =
                        speech::tts_options(&provider, &speech::TtsOptions::default());
                    if voice_features(provider.api, provider.plugin.as_deref()).directory {
                        self.fetch_voices(provider, cx);
                    }
                }
                "输入要合成语音的文字"
            }
        };
        self.input.update(cx, |input, cx| {
            input.set_placeholder(placeholder, window, cx)
        });
    }

    fn attach(&mut self, image: ReferenceImage) {
        if !self
            .attachments
            .iter()
            .any(|attachment| attachment.image == image)
        {
            let media = MediaImage::from_bytes(image.bytes.clone());
            self.attachments.push(Attachment { image, media, from_original: false });
        }
    }

    fn edit_shot(&mut self, path: &std::path::Path, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        let image = std::fs::read(path)
            .map_err(|error| error.to_string())
            .and_then(|bytes| {
                ReferenceImage::from_bytes(bytes).ok_or_else(|| "参考图格式无法识别".into())
            });
        match image {
            Ok(image) => self.edit_reference(image, window, cx),
            Err(reason) => {
                self.error = Some(reason);
                cx.notify();
            }
        }
    }

    fn edit_reference(
        &mut self,
        image: ReferenceImage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy() {
            return;
        }
        if !self.image_spec().is_some_and(|spec| spec.supports_edit) {
            if let Some(reference) = self.last_image_model.clone() {
                self.choose_model(Purpose::Images, &reference, window, cx);
            } else {
                self.pending_reference = Some(image);
                self.sheet = Sheet::Models;
                self.picker.update(cx, |picker, cx| {
                    picker.set_purpose(Purpose::Images, window, cx)
                });
                return cx.notify();
            }
        }
        self.attach(image);
        self.input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// A chat or image request is in flight.
    fn busy(&self) -> bool {
        self.abort.is_some() || self.kit_loading || self.tools_open()
    }

    /// The newest reply has tool calls that are not finished.
    fn tools_open(&self) -> bool {
        self.messages.last().is_some_and(|m| m.calls.iter().any(|state| !state.settled()))
    }

    /// Ask for a reply to the conversation so far.
    fn request(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        let Some(run) = &self.run else { return };
        match run.plan.as_ref() {
            Plan::Image(..) => return self.generate(cx),
            Plan::Speech(..) => return self.synthesize(cx),
            Plan::Chat(_) => {}
        }
        if let Err(reason) = self.check_run_documents() {
            return self.reject_tools(reason, cx);
        }
        // The reply fills in as it streams.
        if !self.messages.last().is_some_and(Message::blank) {
            self.push(Turn::assistant(""), Vec::new(), cx);
        }
        self.generation += 1;
        let generation = self.generation;
        // Servers start the first time they are needed, which can take a
        // moment; the request goes out once they are up.
        let equipped = !self.assistant.tools.is_empty() || !self.assistant.skills.is_empty();
        if equipped {
            self.kit_loading = true;
            let (assistant, dir) = (self.assistant.clone(), crate::config_dir());
            let previous = self.kit.clone();
            let (tx, rx) = async_channel::bounded(1);
            let worker = std::thread::Builder::new().name("myuri-tool-scope".into()).spawn(move || {
                let kit = previous.unwrap_or_else(|| Arc::new(Kit::gather(&dir, &assistant)));
                // Revalidate before every dispatch, including the continuation
                // after a tool ran or waited on approval. Keep disk I/O off GPUI.
                let checked = if kit.problems.is_empty() {
                    kit.check_current().map(|()| kit)
                } else {
                    Err(kit.problems.join("；"))
                };
                let _ = tx.send_blocking(checked);
            });
            if worker.is_err() {
                return self.reject_tools("无法启动工具权限检查，未发送材料".into(), cx);
            }
            cx.spawn(async move |this, cx| {
                let checked = rx.recv().await.unwrap_or_else(|_| Err("工具权限检查中断，未发送材料".into()));
                let _ = this.update(cx, |this, cx| {
                    if this.generation != generation || this.run.is_none() { return; }
                    match checked {
                        Ok(kit) => {
                            this.kit_loading = false;
                            this.kit = Some(kit.clone());
                            this.dispatch_chat(generation, kit, cx);
                        }
                        Err(reason) => this.reject_tools(reason, cx),
                    }
                });
            }).detach();
            return cx.notify();
        }
        self.dispatch_chat(generation, Arc::default(), cx);
    }

    fn reject_tools(&mut self, reason: String, cx: &mut Context<Self>) {
        self.trusted.clear();
        self.kit = None;
        self.error = Some(reason);
        self.drop_empty_reply();
        self.finish(Status::Failed);
        cx.notify();
    }

    fn dispatch_chat(&mut self, generation: u64, kit: Arc<Kit>, cx: &mut Context<Self>) {
        if let Err(reason) = self.check_run_documents() {
            return self.reject_tools(reason, cx);
        }
        let turns = outgoing_turns(&self.messages[..self.messages.len() - 1]);
        if turns.is_empty() {
            self.drop_empty_reply();
            self.finish(Status::Failed);
            return cx.notify();
        }
        let (tx, rx) = async_channel::bounded(256);
        let Some(run) = &self.run else { return };
        let Plan::Chat(route) = run.plan.as_ref() else { return };
        let model_info = route.model_info(&self.catalog);
        let info = model_info.as_ref();
        let (reasoning, temperature) = (run.receipt.reasoning, self.assistant.temperature);
        let system = format!("{}{}", run.system, kit.prompt);
        let estimate = context::estimate(&system, &turns, &kit.tools);
        if let Err(reason) = estimate.check(info, route.capabilities(&self.catalog)) {
            self.error = Some(reason);
            self.drop_empty_reply();
            self.finish(Status::Failed);
            return cx.notify();
        }
        if let Some(reply) = self.messages.last_mut() {
            estimate.note(&mut reply.receipt);
            reply.receipt.timings.dispatched_ms = Some(run.elapsed_ms());
        }
        self.abort = Some(route.send(
            &self.assistant,
            &system,
            &turns,
            reasoning,
            temperature,
            info,
            &kit.tools,
            move |event| {
                let _ = tx.send_blocking(event);
            },
        ));
        cx.spawn(async move |this, cx| {
            while let Ok(first) = rx.recv().await {
                // Take everything that has arrived, so a burst costs one frame.
                let mut events = vec![first];
                for _ in 1..256 {
                    let Ok(more) = rx.try_recv() else { break };
                    match (events.last_mut(), more) {
                        (Some(Event::Text(prev)), Event::Text(next))
                        | (Some(Event::Reasoning(prev)), Event::Reasoning(next)) => prev.push_str(&next),
                        (_, event) => events.push(event),
                    }
                }
                if this
                    .update(cx, |this, cx| this.on_events(generation, events, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn on_events(&mut self, generation: u64, events: Vec<Event>, cx: &mut Context<Self>) {
        if generation != self.generation || self.run.is_none() || self.abort.is_none() {
            return;
        }
        if let Some(run) = &self.run && let Some(reply) = self.messages.last_mut() {
            let timing = &mut reply.receipt.timings;
            let elapsed = run.elapsed_ms();
            if events.iter().any(|event| !matches!(event, Event::Dispatch(_))) {
                timing.first_event_ms.get_or_insert(elapsed);
            }
            if timing.first_text_ms.is_none() && events.iter().any(|e| matches!(e, Event::Text(t) if !t.is_empty())) {
                timing.first_text_ms = Some(elapsed);
                crate::applog::debug!("task: dispatch {:?}, first event {:?}, first text {} ms",
                    timing.dispatched_ms, timing.first_event_ms, elapsed);
            }
        }
        for event in events {
            match event {
                Event::Text(piece) => {
                    if let Some(reply) = self.messages.last_mut() {
                        if reply.thought_for.is_none() {
                            reply.thought_for = reply.thinking_since.map(|since| since.elapsed());
                        }
                        reply.text.push_str(&piece);
                        if let Some(view) = &reply.view {
                            view.update(cx, |view, cx| view.push_str(&piece, cx));
                        }
                    }
                }
                Event::Reasoning(piece) => {
                    if let Some(reply) = self.messages.last_mut() {
                        reply.thinking_since.get_or_insert_with(Instant::now);
                        reply.thoughts.push_str(&piece);
                    }
                }
                Event::Call(call) => {
                    if let Some(reply) = self.messages.last_mut() {
                        reply.calls.push(CallState {
                            call,
                            abort: None,
                            status: CallStatus::Pending,
                            result: String::new(),
                            review: None,
                            open: false,
                        });
                    }
                }
                Event::Dispatch(parameters) => {
                    if let Some(reply) = self.messages.last_mut() {
                        reply.receipt.parameters = parameters;
                    }
                }
                Event::Usage { input, output, cached, cache_write, thinking, model } => {
                    if let Some(reply) = self.messages.last_mut() {
                        let usage = reply.receipt.usage.get_or_insert_with(Usage::default);
                        if input.is_some() { usage.input = input; }
                        if output.is_some() { usage.output = output; }
                        if cached.is_some() { usage.cached = cached; }
                        if cache_write.is_some() { usage.cache_write = cache_write; }
                        if thinking.is_some() { usage.thinking = thinking; }
                        if model.is_some() { usage.model = model; }
                        let model = usage.model.as_deref().or_else(|| self.run.as_ref().and_then(|r| match r.plan.as_ref() {
                            Plan::Chat(route) => Some(route.effective_model()),
                            _ => None,
                        }));
                        usage.rates = model.and_then(|id| self.catalog.lookup_direct(id))
                            .and_then(myuri_core::history::ReferenceRates::from_info);
                    }
                }
                Event::Done => {
                    self.abort = None;
                    let Some(reply) = self.messages.last_mut() else { return };
                    if reply.thought_for.is_none() {
                        reply.thought_for = reply.thinking_since.map(|since| since.elapsed());
                    }
                    if !reply.calls.is_empty() {
                        self.remember();
                        self.advance(cx);
                    } else if reply.text.trim().is_empty() {
                        self.error = Some("未收到正文，已停止本次任务".into());
                        self.drop_empty_reply();
                        self.finish(Status::Failed);
                    } else {
                        self.finish(Status::Complete);
                    }
                    break;
                }
                Event::Error(reason) => {
                    self.error = Some(reason);
                    self.interrupt_calls();
                    let partial = self.messages.last().is_some_and(|m| !m.text.is_empty());
                    self.drop_empty_reply();
                    self.finish(if partial { Status::Partial } else { Status::Failed });
                    break;
                }
            }
        }
        cx.notify();
    }

    /// Draw a picture from the last user message, off the UI thread.
    fn generate(&mut self, cx: &mut Context<Self>) {
        let prompt = self
            .messages
            .last()
            .filter(|m| m.role == Role::User)
            .map(|m| m.text.clone())
            .unwrap_or_default();
        let Some(plan) = self.run.as_ref().map(|r| r.plan.clone()) else { return };
        self.push(Turn::assistant(""), Vec::new(), cx);
        self.generation += 1;
        let generation = self.generation;
        let abort = Abort::new();
        self.abort = Some(abort.clone());
        let (tx, rx) = async_channel::bounded(1);
        let session = self.archive.id();
        std::thread::spawn(move || {
            let Plan::Image(provider, model, options, references) = plan.as_ref() else { return };
            let request = ImageRequest {
                model,
                prompt: &prompt,
                size: options.size.as_deref(),
                resolution: options.resolution.as_deref(),
                quality: options.quality.as_deref(),
                format: options.format.as_deref(),
                references,
            };
            let result = images::generate_report(provider, &request, &abort, &session)
                .map(|report| media::PendingImages::new(report).persist(Some(&abort)));
            let _ = tx.send_blocking(result);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(result) = rx.recv().await {
                let _ = this.update(cx, |this, cx| this.on_generated(generation, result, cx));
            }
        })
        .detach();
        cx.notify();
    }

    /// The picture request answered; a stopped one is dropped on the floor.
    fn on_generated(
        &mut self,
        generation: u64,
        result: Result<media::SavedImages, String>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            return;
        }
        self.abort = None;
        match result {
            Err(reason) => {
                self.error = Some(reason);
                self.drop_empty_reply();
                self.finish(Status::Failed);
            }
            Ok(saved) => {
                self.error = saved.warning;
                self.unsaved_images = saved.pending;
                if saved.shots.is_empty() && self.unsaved_images.is_none() {
                    self.error.get_or_insert_with(|| "没有收到图片".into());
                    self.drop_empty_reply();
                } else if let Some(reply) = self.messages.last_mut() {
                    reply.shots = saved.shots;
                }
                self.finish(if self.error.is_none() { Status::Complete } else { Status::Partial });
            }
        }
        cx.notify();
    }

    fn synthesize(&mut self, cx: &mut Context<Self>) {
        let Some(plan) = self.run.as_ref().map(|r| r.plan.clone()) else { return };
        let Some(text) = self.messages.last().map(|m| m.text.clone()) else { return };
        self.push(Turn::assistant(""), Vec::new(), cx);
        self.generation += 1;
        let generation = self.generation;
        let abort = Abort::new();
        self.abort = Some(abort.clone());
        let (tx, rx) = async_channel::bounded(1);
        let session = self.archive.id();
        std::thread::spawn(move || {
            let Plan::Speech(provider, model, options, voice) = plan.as_ref() else { return };
            let result = speech::tts_with_abort(provider, model, &text, options, &abort, &session)
                .map_err(|reason| (reason, None)).and_then(|clip| {
                    if abort.is_stopped() { return Err(("请求已停止".to_string(), None)); }
                    let path = match speech::save(&speech::folder(), &clip.bytes, clip.ext) {
                        Ok(path) => path,
                        Err(reason) => return Err((reason, Some(clip))),
                    };
                    let duration = speech::duration_saved(&path).map_err(|reason| (format!("音频已保存，读取时长失败。{reason}"), None))?;
                    let summary = voice_summary(voice, voice_features(provider.api, provider.plugin.as_deref()), options);
                    Ok(AudioCard { path, duration, summary })
                });
            let _ = tx.send_blocking(result);
        });
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.recv().await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.abort = None;
                match result {
                    Ok(audio) => {
                        if let Some(reply) = this.messages.last_mut() {
                            reply.audio = Some(audio);
                        }
                        this.finish(Status::Complete);
                    }
                    Err((reason, clip)) => {
                        this.unsaved_audio = clip;
                        this.error = Some(reason);
                        this.drop_empty_reply();
                        this.finish(Status::Failed);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// A reply with nothing in it would be sent back as an empty turn.
    fn drop_empty_reply(&mut self) {
        if self.messages.last().is_some_and(Message::blank) {
            self.messages.pop();
        }
    }

    /// Validate the complete batch before authorizing it. Start at most one
    /// call, and wait for its reply or the user's decision before continuing.
    fn advance(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.messages.len().checked_sub(1) else {
            return;
        };
        if self.messages[index].calls.is_empty() {
            return;
        }
        if self.run.is_none() || self.abort.is_some() { return; }
        let kit = self.kit.clone().unwrap_or_default();
        // Check all arguments first, before launching any operation.
        if self.messages[index].calls.iter().all(|s| s.status == CallStatus::Pending)
            && let Err(reason) = CallState::validate_group(&mut self.messages[index].calls, &kit) {
            self.error = Some(reason);
            self.interrupt_calls();
            self.finish(Status::Failed);
            return cx.notify();
        }
        for n in 0..self.messages[index].calls.len() {
            let state = &self.messages[index].calls[n];
            if state.settled() { continue; }
            if state.status != CallStatus::Pending { return; }
            let name = &state.call.name;
            let trusted = self.permission(&kit, &state.call).is_some_and(|key| self.trusted.contains(&key));
            if kit.asks_first(name) && !trusted {
                self.messages[index].calls[n].status = CallStatus::Waiting;
            } else {
                self.run_call(index, n, cx);
            }
            return cx.notify();
        }
        self.remember();
        self.rounds += 1;
        if self.rounds >= MAX_ROUNDS {
            self.error = Some(format!("连着调用了 {MAX_ROUNDS} 轮工具，先停在这里"));
            self.finish(Status::Partial);
        } else {
            self.request(cx);
        }
        cx.notify();
    }

    /// Carry out one tool call off the UI thread.
    fn run_call(&mut self, index: usize, n: usize, cx: &mut Context<Self>) {
        if let Err(reason) = self.check_run_documents() {
            self.interrupt_calls();
            return self.reject_tools(reason, cx);
        }
        let Some(kit) = self.kit.clone() else {
            let state = &mut self.messages[index].calls[n];
            state.status = CallStatus::Failed;
            state.result = "Error: the tool is not available.".into();
            return;
        };
        let state = &mut self.messages[index].calls[n];
        state.status = CallStatus::Running;
        let abort = Abort::new();
        state.abort = Some(abort.clone());
        let (name, arguments) = (state.call.name.clone(), state.call.arguments.clone());
        let generation = self.generation;
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(kit.call_cancellable(&name, &arguments, &abort));
        });
        cx.spawn(async move |this, cx| {
            let Ok(outcome) = rx.recv().await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                let Some(state) = this
                    .messages
                    .get_mut(index)
                    .and_then(|m| m.calls.get_mut(n))
                else {
                    return;
                };
                state.abort = None;
                match outcome {
                    Ok(text) => {
                        if text.chars().nth(RESULT_PREVIEW).is_some() {
                            let mut bounded = text;
                            if let Some((cut, _)) = bounded.char_indices().nth(MAX_RESULT) {
                                bounded.truncate(cut);
                                bounded.push_str("\n…(truncated)");
                                bounded.shrink_to_fit();
                            }
                            state.status = CallStatus::Review;
                            state.review = Some(bounded);
                            return cx.notify();
                        }
                        state.status = CallStatus::Done;
                        state.result = text;
                    }
                    Err(reason) => {
                        state.status = CallStatus::Unknown;
                        state.result = reason;
                        this.interrupt_calls();
                        this.error = Some("工具未返回可确认的结果，已停止后续操作".into());
                        this.finish(Status::Failed);
                        return cx.notify();
                    }
                }
                this.advance(cx);
            });
        })
        .detach();
    }

    fn review_result(&mut self, generation: u64, index: usize, n: usize, size: usize, cx: &mut Context<Self>) {
        if generation != self.generation || self.run.is_none() { return; }
        let Some(state) = self.messages.get_mut(index).and_then(|m| m.calls.get_mut(n)) else { return };
        if state.status != CallStatus::Review { return; }
        let Some(text) = state.review.take() else { return };
        state.result = match size {
            0 => "The tool ran, but the user has withheld the output.".into(),
            RESULT_PREVIEW => format!("{}\n…(truncated)", text.chars().take(RESULT_PREVIEW).collect::<String>()),
            _ => text,
        };
        state.status = CallStatus::Done;
        self.advance(cx);
    }

    /// Reusable approvals stay bound to the server revision, tool, destination and material scope.
    fn decide(
        &mut self,
        index: usize,
        n: usize,
        allow: bool,
        always: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self
            .messages
            .get_mut(index)
            .and_then(|m| m.calls.get_mut(n))
        else {
            return;
        };
        if state.status != CallStatus::Waiting {
            return;
        }
        if !allow {
            state.status = CallStatus::Denied;
            state.result = "The user declined this tool call.".into();
        } else {
            if always {
                let call = &self.messages[index].calls[n].call;
                if let Some(key) = self.kit.as_ref().and_then(|kit| self.permission(kit, call)) {
                    self.trusted.insert(key);
                }
            }
            self.run_call(index, n, cx);
        }
        self.advance(cx);
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(abort) = self.abort.take() {
            abort.abort();
        }
        self.kit_loading = false;
        // Whatever the stopped request still delivers belongs to nobody.
        self.generation += 1;
        self.interrupt_calls();
        self.drop_empty_reply();
        self.finish(Status::Stopped);
        if self.quick { self.error = Some("已停止等待，未自动重发".into()); }
        cx.notify();
    }

    fn retry_at(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.busy() || self.waiting_material || index >= self.messages.len() {
            return;
        }
        let id = self.messages[index].receipt.operation;
        let Some(user) = self.messages[..=index].iter().rposition(|m| m.role == Role::User && m.receipt.operation == id) else {
            return self.show_notice("原提问已移除", cx);
        };
        if self.messages[user].plan.is_none() {
            return self.show_notice("无法核对原请求，请复制需要的材料后新提问", cx);
        }
        self.retry_confirmation = Some((user, id));
        cx.notify();
    }

    fn confirm_retry(&mut self, user: usize, id: u64, cx: &mut Context<Self>) {
        if self.retry_confirmation != Some((user, id)) || self.busy() || self.applying || self.waiting_material
            || self.messages.get(user).is_none_or(|m| m.receipt.operation != id || m.role != Role::User)
        { return; }
        self.retry_confirmation = None;
        self.stop_playing();
        self.editing = None;
        self.alternate = Some(self.messages.clone());
        if user != 0 { self.edit_target = None; }
        self.messages.truncate(user + 1);
        self.trusted.clear();
        self.start_run(cx);
    }

    fn delete_message(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.busy() || index >= self.messages.len() {
            return;
        }
        self.stop_playing();
        if self.editing == Some(index) {
            self.editing = None;
        } else if let Some(editing) = self.editing
            && editing > index
        {
            self.editing = Some(editing - 1);
        }
        if index < self.scroll.item_count() { self.scroll.splice(index..index + 1, 0); }
        let removed = self.messages.remove(index);
        if removed.original.is_some() {
            self.edit_target = None;
            self.release_original_attachments();
        }
        self.lightbox = None;
        self.pending_reference = None;
        self.retry_confirmation = None;
        if self.waiting_material && index == self.messages.len() {
            self.waiting_material = false;
            self.quoting = false;
        }
        for message in &mut self.messages {
            if message.receipt.operation == removed.receipt.operation { message.receipt.excluded = true; }
        }
        self.alternate = None;
        self.proposal = None;
        self.retry_speech = None;
        self.retry_playback = None;
        self.error = None;
        self.remember();
        cx.notify();
    }

    fn start_edit(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        let Some(text) = self.messages.get(index).map(|m| m.text.clone()) else {
            return;
        };
        self.editing = Some(index);
        self.retry_playback = None;
        self.retry_speech = None;
        self.edit_input.update(cx, |input, cx| {
            input.set_value(text, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = None;
        self.input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn save_edit(&mut self, resend: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.editing.take() else {
            return;
        };
        if self.busy() || index >= self.messages.len() {
            return cx.notify();
        }
        let updated = self.edit_input.read(cx).value().to_string();
        if updated.trim().is_empty() && self.messages[index].pictures.is_empty() {
            self.input.update(cx, |input, cx| input.focus(window, cx));
            return cx.notify();
        }
        let is_user = self.messages[index].role == Role::User;
        if resend && is_user && !self.waiting_material && self.messages[index].plan.is_none() {
            return self.show_notice("原请求无法核对，请另开提问", cx);
        }
        if !self.waiting_material {
            self.alternate = Some(self.messages.clone());
        }
        self.proposal = None;
        self.messages[index].receipt.edited = true;
        if is_user { self.edit_target = None; }
        self.messages[index].text = updated.clone();
        if !is_user {
            self.messages[index].view = Some(cx.new(|cx| TextViewState::markdown(&updated, cx)));
        }
        self.input.update(cx, |input, cx| input.focus(window, cx));
        if resend && is_user && self.waiting_material && index + 1 == self.messages.len() {
            self.submit(window, cx);
        } else if resend && is_user && !self.waiting_material {
            self.stop_playing();
            self.messages.truncate(index + 1);
            self.trusted.clear();
            self.start_run(cx);
        } else {
            self.remember();
            cx.notify();
        }
    }

    fn clear_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.applying || self.pending_save() {
            return self.show_notice("请先处理待保存内容", cx);
        }
        self.lightbox = None;
        if self.busy() {
            self.stop(cx);
        } else {
            self.remember();
        }
        self.stop_playing();
        self.cancel_dictation();
        self.waiting_material = false;
        self.quoting = false;
        self.alternate = None;
        self.proposal = None;
        self.edit_target = None;
        self.retry_confirmation = None;
        self.next_material = false;
        self.term_editor = None;
        self.show_context = false;
        self.preview_receipt = None;
        self.retry_playback = None;
        self.retry_speech = None;
        self.kit = None;
        self.drafts = Default::default();
        self.input.update(cx, |input, cx| input.set_value("", window, cx));
        self.messages.clear();
        self.operation = 0;
        self.history_after = 0;
        self.scope = 0;
        self.scroll.reset(0);
        self.editing = None;
        self.error = None;
        self.attachments.clear();
        self.pending_reference = None;
        self.trusted.clear();
        self.rounds = 0;
        self.archive = Archive::new(history::unique_id(), 0, cx);
        self.created = crate::historyview::now();
        self.input.update(cx, |input, cx| input.focus(window, cx));
        self.show_notice("已清空上下文", cx);
    }

    fn open_lightbox_at(&mut self, target: GallerySlot, cx: &mut Context<Self>) {
        let can_edit = self.image_providers.iter().any(|provider| provider.enabled);
        let mut items = Vec::new();
        let mut selected = 0;
        for (msg_idx, message) in self.messages.iter().enumerate() {
            for (pic_idx, media) in message.thumbs.iter().enumerate() {
                if let Some(media) = media {
                    if target == GallerySlot::User(msg_idx, pic_idx) {
                        selected = items.len();
                    }
                    items.push(LightboxItem {
                        media: media.clone(),
                        editable: can_edit,
                    });
                }
            }
            for (shot_idx, shot) in message.shots.iter().enumerate() {
                if let Some(media) = &shot.media {
                    if target == GallerySlot::Shot(msg_idx, shot_idx) {
                        selected = items.len();
                    }
                    items.push(LightboxItem {
                        media: media.clone(),
                        editable: can_edit,
                    });
                }
            }
        }
        self.sheet = Sheet::None;
        self.lightbox = Lightbox::open(items, selected);
        cx.notify();
    }

    fn open_attachment_lightbox(&mut self, target: usize, cx: &mut Context<Self>) {
        let mut items = Vec::new();
        let mut selected = 0;
        for (idx, attachment) in self.attachments.iter().enumerate() {
            if let Some(media) = &attachment.media {
                if idx == target {
                    selected = items.len();
                }
                items.push(LightboxItem {
                    media: media.clone(),
                    editable: false,
                });
            }
        }
        self.sheet = Sheet::None;
        self.lightbox = Lightbox::open(items, selected);
        cx.notify();
    }

    fn close_lightbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.lightbox = None;
        self.input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn lightbox_copy(&mut self, cx: &mut Context<Self>) {
        let Some(lb) = self.lightbox.as_mut() else {
            return;
        };
        let Some(item) = lb.current() else { return };
        if !crate::clipboard::write_image(HWND(self.hwnd as _), item.media.bytes()) {
            return;
        }
        lb.copied = true;
        lb.copied_generation = lb.copied_generation.wrapping_add(1);
        let generation = lb.copied_generation;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1400))
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(lb) = this.lightbox.as_mut()
                    && lb.copied_generation == generation
                {
                    lb.copied = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn lightbox_save(&mut self, cx: &mut Context<Self>) {
        let Some(lb) = self.lightbox.as_mut() else {
            return;
        };
        let Some(item) = lb.items.get_mut(lb.index) else {
            return;
        };
        let label = match images::save(&images::folder(), item.media.bytes(), 0) {
            Ok(path) => {
                item.media.path = Some(path);
                "已保存到图片文件夹".to_string()
            }
            Err(reason) => format!("保存失败：{reason}"),
        };
        lb.status = Some(label);
        lb.status_generation = lb.status_generation.wrapping_add(1);
        let generation = lb.status_generation;
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2200))
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(lb) = this.lightbox.as_mut()
                    && lb.status_generation == generation
                {
                    lb.status = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn handle_lightbox_action(
        &mut self,
        action: LightboxAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            LightboxAction::Close => self.close_lightbox(window, cx),
            LightboxAction::Copy => self.lightbox_copy(cx),
            LightboxAction::Save => self.lightbox_save(cx),
            LightboxAction::Reveal(path) => win::shell_select(&path),
            LightboxAction::OpenExternal(path) => win::shell_open(&path),
            LightboxAction::EditReference(bytes) => {
                self.lightbox = None;
                match ReferenceImage::from_bytes(bytes) {
                    Some(image) => self.edit_reference(image, window, cx),
                    None => {
                        self.error = Some("参考图格式无法识别".into());
                        cx.notify();
                    }
                }
            }
        }
    }

    fn show_notice(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.notice_generation = self.notice_generation.wrapping_add(1);
        let generation = self.notice_generation;
        self.notice = Some(text.into());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(2200))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.notice_generation == generation {
                    this.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn picker_defaults(&self) -> PickerDefaults {
        build_picker_defaults(
            &self.assistant,
            self.default_chat.as_ref(),
            self.default_image.as_ref(),
            self.default_speech.as_ref(),
            self.route.as_ref().ok(),
        )
    }

    fn set_default(
        &mut self,
        purpose: Purpose,
        model: &ModelRef,
        scope: DefaultScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dir = crate::config_dir();
        let written = format!("{}/{}", model.provider, model.model);
        let outcome = (|| -> Result<String, String> {
            let (name, table, key, label) = match (purpose, scope) {
                (Purpose::Chat, DefaultScope::Assistant) => (config::ASSISTANTS_FILE, "assistant", "model", format!("已设为「{}」默认", self.assistant.name)),
                (Purpose::Chat, DefaultScope::Global) => (config::SETTINGS_FILE, "models", "default", "已设为全局默认".into()),
                (Purpose::Images, _) => (config::SETTINGS_FILE, "image", "default", "已设为默认生图".into()),
                (Purpose::Speech, _) => (config::SETTINGS_FILE, "speech", "tts", "已设为默认语音".into()),
            };
            let source = std::fs::read_to_string(dir.join(name)).map_err(|e| e.to_string())?;
            let value = Field::Text(written.clone());
            let next = if name == config::ASSISTANTS_FILE {
                let (identity, id) = match self.assistant.id.as_deref() {
                    Some(id) => ("id", id),
                    None => ("name", self.assistant.name.as_str()),
                };
                if !config::parse_assistants(source.trim_start_matches('\u{feff}'))?.iter()
                    .any(|a| a.stable_id() == self.assistant.stable_id() && a.enabled) {
                    return Err("助手已变更，请重新打开后设置默认模型".into());
                }
                let next = edit::set_entry(&source, table, identity, id, &[(key, value)])?;
                config::parse_assistants(&next)?;
                next
            } else {
                let next = edit::set_setting(&source, table, key, value)?;
                config::parse_settings(&next)?;
                next
            };
            publish_config(&dir, name, &source, next)?;
            Ok(label)
        })();
        match outcome {
            Ok(label) => {
                match (purpose, scope) {
                    (Purpose::Chat, DefaultScope::Global) => {
                        self.default_chat = Some(model.clone());
                    }
                    (Purpose::Chat, DefaultScope::Assistant) => {
                        self.assistant.model = Some(written);
                    }
                    (Purpose::Images, _) => {
                        self.default_image = Some(model.clone());
                        self.last_image_model = Some(model.clone());
                    }
                    (Purpose::Speech, _) => {
                        self.default_speech = Some(model.clone());
                        self.tts = speech_route(&self.speech_providers, Some(&written));
                    }
                }
                self.choose_model(purpose, model, window, cx);
                let defaults = self.picker_defaults();
                let picker_notice = label.clone();
                self.picker.update(cx, |picker, cx| {
                    picker.set_defaults(defaults, Some(picker_notice), cx);
                });
                self.show_notice(label, cx);
            }
            Err(reason) => {
                self.error = Some(reason);
                cx.notify();
            }
        }
    }

    fn toggle_favorite(&mut self, purpose: Purpose, model: &ModelRef, cx: &mut Context<Self>) {
        let dir = crate::config_dir();
        let file = match purpose {
            Purpose::Chat => config::PROVIDERS_FILE,
            Purpose::Images => config::IMAGE_PROVIDERS_FILE,
            Purpose::Speech => return,
        };
        let path = dir.join(file);
        let reference = format!("{}/{}", model.provider, model.model);
        let outcome = std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|source| {
                let (next, added) = edit::toggle_favorite(&source, &reference)?;
                match purpose {
                    Purpose::Chat => config::parse_providers(&next).map(|_| ()),
                    Purpose::Images => config::parse_image_providers(&next).map(|_| ()),
                    Purpose::Speech => Ok(()),
                }?;
                publish_config(&dir, file, &source, next)?;
                Ok(added)
            });
        if let Err(reason) = outcome {
            self.error = Some(reason);
            cx.notify();
        }
    }

    /// The reasoning levels the current model offers, and whether it can only
    /// be switched on and off. Models the catalog does not know get the
    /// common set.
    fn reasoning_levels(&self) -> (Vec<Reasoning>, bool) {
        if !matches!(self.mode, Mode::Chat) {
            return (Vec::new(), false);
        }
        let info = self
            .route
            .as_ref()
            .ok()
            .and_then(|route| route.model_info(&self.catalog));
        match info {
            Some(info) => (info.levels(), info.switch_only()),
            None => (
                vec![
                    Reasoning::None,
                    Reasoning::Low,
                    Reasoning::Medium,
                    Reasoning::High,
                ],
                false,
            ),
        }
    }

    /// A button under the input box was clicked.
    fn chip_clicked(&mut self, sheet: Sheet, window: &mut Window, cx: &mut Context<Self>) {
        // The press that closed this sheet is the same click; leave it closed.
        if std::mem::replace(&mut self.dismissed, Sheet::None) == sheet {
            return;
        }
        self.sheet = sheet;
        if sheet == Sheet::Models {
            let current = self.model_reference();
            self.picker.update(cx, |picker, cx| {
                picker.open(
                    current
                        .as_ref()
                        .map(|(purpose, reference)| (*purpose, reference)),
                    window,
                    cx,
                )
            });
        }
        cx.notify();
    }

    fn close_sheet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sheet = Sheet::None;
        self.pending_reference = None;
        self.picker.update(cx, |picker, _| picker.sleep());
        self.input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn sheet(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let palette = self.palette;
        let body = match self.sheet {
            Sheet::None => return None,
            Sheet::Models => self.picker.clone().into_any_element(),
            Sheet::Reasoning => {
                let (levels, switch_only) = self.reasoning_levels();
                let chosen = self
                    .reasoning
                    .map(|level| self.route.as_ref().map_or(level, |r| r.display_level(level, &levels)));
                let options = std::iter::once(None).chain(levels.into_iter().map(Some));
                let rows = options
                    .enumerate()
                    .map(|(index, value)| {
                        sheet_row(("reasoning", index), palette, false)
                            .child(div().flex_1().child(reasoning_label(value, switch_only)))
                            .when(value == chosen, |row| {
                                row.child(
                                    svg()
                                        .path("icons/check.svg")
                                        .size(px(14.0))
                                        .flex_none()
                                        .text_color(palette.accent),
                                )
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.reasoning = value;
                                this.close_sheet(window, cx);
                            }))
                    })
                    .collect::<Vec<_>>();
                div()
                    .p(px(5.0))
                    .flex()
                    .flex_col()
                    .children(rows)
                    .into_any_element()
            }
            Sheet::Image(parameter) => {
                let spec = self.image_spec()?;
                let chosen = self.image_options.get(parameter);
                let rows = parameter.choices(&spec).into_iter().enumerate().map(
                    |(index, (value, label))| {
                        option_row(
                            ("image-option", index),
                            palette,
                            Some(value.as_str()) == chosen,
                            label,
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.image_options.set(parameter, value.clone());
                                this.close_sheet(window, cx);
                            },
                        ))
                    },
                );
                div()
                    .p(px(5.0))
                    .flex()
                    .flex_col()
                    .children(rows)
                    .into_any_element()
            }
            Sheet::Voice => {
                let rows = self.voices.iter().enumerate().map(|(index, voice)| {
                    let id = voice.id.clone();
                    let label = if voice.name.is_empty() {
                        voice.id.clone()
                    } else {
                        voice.name.clone()
                    };
                    option_row(
                        ("voice", index),
                        palette,
                        id == self.tts_options.voice,
                        label,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.tts_options.voice.clone_from(&id);
                        this.close_sheet(window, cx);
                    }))
                });
                let status = if self.voice_loading {
                    Some("正在拉取音色…".to_string())
                } else if let Some(reason) = &self.voice_error {
                    Some(reason.clone())
                } else {
                    self.voices.is_empty().then(|| self.voice_label())
                };
                div()
                    .id("voices")
                    .max_h(px(220.0))
                    .overflow_y_scroll()
                    .p(px(5.0))
                    .flex()
                    .flex_col()
                    .children(rows)
                    .children(status.map(|status| {
                        div()
                            .p(px(7.0))
                            .text_size(px(12.0))
                            .text_color(palette.muted)
                            .child(status)
                    }))
                    .into_any_element()
            }
            sheet @ (Sheet::Speed | Sheet::Stability | Sheet::Style) => {
                let chosen = self.speech_parameter(sheet);
                let (provider, _) = self.direct_speech_route()?;
                let features = voice_features(provider.api, provider.plugin.as_deref());
                let rows = speech_choices(sheet, features).into_iter().enumerate().map(
                    |(index, (value, label))| {
                        option_row(("speech-option", index), palette, value == chosen, label)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                match sheet {
                                    Sheet::Speed => this.tts_options.speed = Some(value),
                                    Sheet::Stability => this.tts_options.stability = Some(value),
                                    Sheet::Style => this.tts_options.style = Some(value),
                                    _ => unreachable!(),
                                }
                                this.close_sheet(window, cx);
                            }))
                    },
                );
                div()
                    .p(px(5.0))
                    .flex()
                    .flex_col()
                    .children(rows)
                    .into_any_element()
            }
        };
        let wide = self.sheet == Sheet::Models;
        Some(
            div()
                .id("sheet")
                .absolute()
                .bottom(relative(1.0))
                .left(px(14.0))
                // The model sheet spans the input box; the other is a small menu.
                .when(wide, |sheet| sheet.right(px(14.0)))
                .when(!wide, |sheet| {
                    sheet.w(px(if self.sheet == Sheet::Voice {
                        225.0
                    } else {
                        150.0
                    }))
                })
                .rounded(px(14.0))
                .border_1()
                .border_color(palette.hairline)
                .bg(palette.raised)
                .shadow_lg()
                .overflow_hidden()
                .occlude()
                .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                    this.dismissed = this.sheet;
                    this.close_sheet(window, cx);
                }))
                .child(body),
        )
    }

    fn copy(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(message) = self.messages.get(index) else {
            return;
        };
        if !message.text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(message.text.clone()));
        } else if let Some(media) = message.thumbs.iter().flatten().next() {
            if !crate::clipboard::write_image(HWND(self.hwnd as _), media.bytes()) {
                return;
            }
        } else {
            return;
        }
        self.copied = Some(index);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1400))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.copied == Some(index) {
                    this.copied = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn fetch_voices(&mut self, provider: SpeechProvider, cx: &mut Context<Self>) {
        self.voice_loading = true;
        let generation = self.voice_generation;
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(speech::voices(&provider));
        });
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.recv().await else { return };
            let _ = this.update(cx, |this, cx| {
                if this.voice_generation == generation {
                    this.voice_loading = false;
                    match result {
                        Ok(voices) => this.voices = voices,
                        Err(reason) => this.voice_error = Some(reason),
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn voice_label(&self) -> String {
        let selected = &self.tts_options.voice;
        if selected.is_empty() {
            return "默认音色".into();
        }
        self.voices
            .iter()
            .find(|voice| &voice.id == selected)
            .map(|voice| {
                if voice.name.is_empty() {
                    voice.id.clone()
                } else {
                    voice.name.clone()
                }
            })
            .unwrap_or_else(|| selected.clone())
    }

    fn speech_parameter(&self, sheet: Sheet) -> f32 {
        match sheet {
            Sheet::Speed => self.tts_options.speed.unwrap_or(1.0),
            Sheet::Stability => self.tts_options.stability.unwrap_or(0.5),
            Sheet::Style => self.tts_options.style.unwrap_or(0.0),
            _ => unreachable!(),
        }
    }

    fn stop_playing(&mut self) {
        self.speaking = None;
        self.speak_generation += 1;
        if let Some(id) = self.playback.take() { id.stop(); }
        if let Some(abort) = self.reading.take() { abort.abort(); }
    }

    fn playback_timer(&mut self, duration: Duration, cx: &mut Context<Self>) {
        let generation = self.speak_generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            let _ = this.update(cx, |this, cx| {
                if this.speak_generation == generation {
                    this.speaking = None;
                    cx.notify();
                }
            });
            // Wait a brief tail before closing MCI so the final samples finish
            // without keeping the saved MP3 file locked on disk.
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            let _ = this.update(cx, |this, _| {
                if this.speak_generation == generation {
                    if let Some(id) = this.playback.take() { id.stop(); }
                }
            });
        })
        .detach();
    }

    fn play_clip(&mut self, index: usize, cx: &mut Context<Self>) {
        let target = Playing::Clip(index);
        if self.speaking == Some(target) {
            self.stop_playing();
        } else if let Some(card) = self
            .messages
            .get(index)
            .and_then(|message| message.audio.as_ref())
        {
            let (path, duration) = (card.path.clone(), card.duration);
            self.stop_playing();
            self.speaking = Some(target);
            let generation = self.speak_generation;
            let id = speech::PlaybackId::new();
            self.playback = Some(id);
            let rx = speech::play_saved_owned(id, path);
            cx.spawn(async move |this, cx| {
                let Ok(result) = rx.recv().await else { return };
                let _ = this.update(cx, |this, cx| {
                    if this.speak_generation != generation {
                        return;
                    }
                    match result {
                        Ok(()) => this.playback_timer(duration, cx),
                        Err(reason) => {
                            this.speaking = None;
                            this.retry_playback = Some(index);
                            this.error = Some(reason);
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        cx.notify();
    }

    /// Synthesis runs off the UI thread; stopping discards any late playback.
    fn speak(&mut self, index: usize, save: bool, cx: &mut Context<Self>) {
        let target = Playing::Reply(index);
        if save && (self.saving_speech.is_some() || self.pending_save()) {
            return self.show_notice("上一段音频还在保存", cx);
        }
        if !save && self.speaking == Some(target) {
            self.stop_playing();
            return cx.notify();
        }
        let Some((provider, model)) = self.tts.clone() else {
            return;
        };
        if let Err(reason) = crate::privacy::check(&provider.base_url) {
            return self.show_notice(&reason,cx);
        }
        let Some(text) = self
            .messages
            .get(index)
            .map(|m| m.text.clone())
            .filter(|t| !t.is_empty())
        else {
            return;
        };

        let mut options = speech::TtsOptions::default();
        if save {
            self.saving_speech = Some(index);
        } else {
            self.stop_playing();
            self.speaking = Some(target);
            if voice_features(provider.api, provider.plugin.as_deref()).formats {
                options.output_format = "pcm_24000".into();
            }
        }
        let generation = self.speak_generation;
        let operation = self.messages[index].receipt.operation;
        let origin = self.archive.id();
        let abort = Abort::new();
        if !save { self.reading = Some(abort.clone()); }
        let session = self.archive.id();
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let result = speech::tts_with_abort(&provider, &model, &text, &options, &abort, &session).and_then(|clip| {
                if save {
                    Ok(match speech::save(&speech::folder(), &clip.bytes, clip.ext) {
                        Ok(path) => Reading::Saved(path),
                        Err(reason) => Reading::Unsaved(clip, reason),
                    })
                } else {
                    speech::wav_duration(&clip.bytes)
                        .map(|duration| Reading::Wav(clip.bytes, duration))
                }
            });
            let _ = tx.send_blocking(result);
        });
        cx.spawn(async move |this, cx| {
            let Ok(result) = rx.recv().await else { return };
            let _ = this.update(cx, |this, cx| {
                if save && this.saving_speech == Some(index) {
                    this.saving_speech = None;
                }
                if origin != this.archive.id()
                    || this.messages.get(index).is_none_or(|m| m.receipt.operation != operation)
                { return cx.notify(); }
                if !save && this.speak_generation != generation {
                    return;
                }
                match result {
                    Ok(Reading::Saved(path)) => win::shell_select(&path),
                    Ok(Reading::Unsaved(clip, reason)) => {
                        this.unsaved_audio = Some(clip);
                        this.error = Some(reason);
                    }
                    Ok(Reading::Wav(bytes, duration)) => match {
                        let id = speech::PlaybackId::new();
                        this.playback = Some(id);
                        speech::play_owned(id, bytes)
                    } {
                        Ok(()) => this.playback_timer(duration, cx),
                        Err(reason) => {
                            this.speaking = None;
                            this.error = Some(reason);
                        }
                    },
                    Err(reason) => {
                        this.retry_speech = Some((index, save));
                        this.error = Some(reason);
                        if !save {
                            this.speaking = None;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The microphone: click to record, click again to send it to the ears.
    fn dictate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.transcribing {
            return;
        }
        if self.recorder.is_some() {
            self.finish_recording(window, cx);
            return;
        }
        if let Some((provider, _)) = &self.asr && let Err(reason) = crate::privacy::check(&provider.base_url) {
            return self.show_notice(&reason,cx);
        }
        match speech::record() {
            Ok(recorder) => {
                self.recorder = Some(recorder);
                // Refresh the elapsed counter until the recording stops.
                cx.spawn(async move |this, cx| {
                    while this
                        .update(cx, |this, cx| {
                            cx.notify();
                            this.recorder.is_some()
                        })
                        .unwrap_or(false)
                    {
                        cx.background_executor().timer(Duration::from_secs(1)).await;
                    }
                })
                .detach();
            }
            Err(reason) => self.error = Some(reason),
        }
        cx.notify();
    }

    /// Send the recording to the speech-to-text model, then type it in.
    fn finish_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(recorder) = self.recorder.take() else {
            return;
        };
        let audio = recorder.stop();
        let Some(route) = self.asr.clone() else {
            return;
        };
        self.transcribing = true;
        self.dictation_id += 1;
        let id = self.dictation_id;
        let revision = self.draft_revision;
        let abort = Abort::new();
        self.transcription = Some(abort.clone());
        let session = self.archive.id();
        let (tx, rx) = async_channel::unbounded();
        std::thread::spawn(move || {
            let _ = tx.send_blocking(speech::stt_with_abort(&route.0, &route.1, &audio, &abort, &session));
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = rx.recv().await else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.dictation_id != id { return; }
                this.transcribing = false;
                this.transcription = None;
                match result {
                    Ok(transcript) => {
                        if let Some(warning) = transcript.warning { this.error = Some(warning); }
                        let text = transcript.text.trim().to_string();
                        if !text.is_empty() {
                            if this.draft_revision == revision {
                                this.insert_dictation(text, window, cx);
                            } else {
                                this.delayed_dictation = Some(text);
                            }
                        }
                    }
                    Err(reason) => this.error = Some(reason),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let palette = self.palette;
        let pin = if self.keep_open {
            "icons/pin.svg"
        } else {
            "icons/pin-off.svg"
        };
        let pin_color = if self.keep_open {
            palette.accent
        } else {
            palette.faint
        };
        div()
            .h(px(46.0))
            .flex_none()
            .pl(px(16.0))
            .pr(px(9.0))
            .flex()
            .items_center()
            .gap(px(9.0))
            .window_control_area(WindowControlArea::Drag)
            .child(self.glyph.render(20.0, palette.accent))
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::MEDIUM)
                    .text_size(px(13.5))
                    .child(self.assistant.name.clone()),
            )
            .child(div().flex_1())
            .children(self.notice.clone().map(|text| {
                div()
                    .flex_none()
                    .px(px(8.0))
                    .py(px(2.0))
                    .rounded(px(6.0))
                    .bg(palette.accent_wash)
                    .text_size(px(11.0))
                    .text_color(palette.accent)
                    .child(text)
            }))
            .when(!self.messages.is_empty(), |row| {
                row.child(
                    icon_button(
                        "clear-context",
                        "icons/eraser.svg",
                        palette.faint,
                        palette.selected,
                    )
                    .occlude()
                    .on_click(cx.listener(|this, _, window, cx| this.clear_context(window, cx))),
                )
            })
            .child(media_button("toggle-topmost", if self.topmost { "已置顶" } else { "置顶" }, palette)
                .occlude()
                .on_click(cx.listener(|this, _, _, cx| {
                    let above = if this.topmost { HWND_NOTOPMOST } else { HWND_TOPMOST };
                    if unsafe { SetWindowPos(HWND(this.hwnd as _), above, 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOMOVE) }.is_ok() {
                        this.topmost = !this.topmost;
                        cx.notify();
                    }
                })))
            .when(self.assistant.window.close_on_blur, |row| {
                row.child(
                    icon_button("pin", pin, pin_color, palette.selected)
                        .occlude()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.keep_open = !this.keep_open;
                            cx.notify();
                        })),
                )
            })
            .child(
                icon_button(
                    "history",
                    "icons/clock.svg",
                    palette.faint,
                    palette.selected,
                )
                .occlude()
                .on_click(|_, _, _| crate::events::post(crate::events::UiMsg::Page("history"))),
            )
            .child(
                icon_button("close", "icons/x.svg", palette.muted, palette.selected)
                    .occlude()
                    .on_click(cx.listener(|this, _, window, cx| this.ask_close(window, cx))),
            )
    }

    fn edit_box(&self, index: usize, is_user: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let palette = self.palette;
        let btn = |id: (&'static str, usize), label: &'static str, primary: bool| {
            div()
                .id(id)
                .h(px(26.0))
                .px(px(10.0))
                .rounded(px(7.0))
                .flex()
                .items_center()
                .cursor_pointer()
                .text_size(px(12.0))
                .when(primary, |b| b.bg(palette.primary).text_color(palette.primary_ink))
                .when(!primary, |b| {
                    b.text_color(palette.muted)
                        .border_1()
                        .border_color(palette.hairline)
                        .hover(move |s| s.bg(palette.selected))
                })
                .child(label)
        };
        div()
            .w_full()
            .p(px(10.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(palette.accent)
            .bg(palette.raised)
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(13.5))
                    .child(Textarea::new(&self.edit_input).appearance(false)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(6.0))
                    .child(
                        btn(("edit-cancel", index), "取消", false)
                            .on_click(cx.listener(|this, _, window, cx| this.cancel_edit(window, cx))),
                    )
                    .child(
                        btn(("edit-save", index), "保存", !is_user).on_click(
                            cx.listener(|this, _, window, cx| this.save_edit(false, window, cx)),
                        ),
                    )
                    .when(is_user, |row| {
                        row.child(
                            btn(("edit-resend", index), "保存并重发", true).on_click(
                                cx.listener(|this, _, window, cx| this.save_edit(true, window, cx)),
                            ),
                        )
                    }),
            )
    }

    fn user_row(
        &self,
        index: usize,
        message: &Message,
        viewport_w: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        if self.editing == Some(index) {
            return div().w_full().child(self.edit_box(index, true, cx));
        }
        let palette = self.palette;
        let long = message.text.chars().count() > 260 || message.text.lines().count() > 6;
        let pic_count = message.pictures.len().max(message.thumbs.len());
        let media_block = (pic_count > 0).then(|| {
            let multi = pic_count > 1;
            let (max_w, max_h) = if multi {
                (((viewport_w - 40.0) * 0.42).clamp(110.0, 176.0), 160.0)
            } else {
                (((viewport_w - 40.0) * 0.76).clamp(180.0, 320.0), 260.0)
            };
            let cards = (0..pic_count).map(|pic_idx| {
                match message.thumbs.get(pic_idx).and_then(|thumb| thumb.as_ref()) {
                    Some(media) => imageview::image_card(
                        ("user-img", index * 131 + pic_idx),
                        format!("user-img-{index}-{pic_idx}"),
                        media,
                        max_w,
                        max_h,
                        12.0,
                        palette,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_lightbox_at(GallerySlot::User(index, pic_idx), cx);
                    }))
                    .into_any_element(),
                    None => div()
                        .px(px(11.0))
                        .py(px(7.0))
                        .rounded(px(10.0))
                        .border_1()
                        .border_color(palette.hairline)
                        .bg(palette.raised)
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(px(12.5))
                        .text_color(palette.muted)
                        .child(
                            svg()
                                .path("icons/image.svg")
                                .size(px(14.0))
                                .text_color(palette.faint),
                        )
                        .child("图片")
                        .into_any_element(),
                }
            });
            div()
                .max_w(relative(0.86))
                .flex()
                .flex_wrap()
                .justify_end()
                .items_end()
                .gap(px(6.0))
                .children(cards)
        });
        let text_bubble = (!message.text.is_empty()).then(|| {
            div()
                .id(("user", index))
                .max_w(relative(0.86))
                .px(px(13.0))
                .py(px(9.0))
                .rounded(px(14.0))
                .bg(palette.selected)
                .text_size(px(13.5))
                .line_height(relative(1.55))
                .when(long, |bubble| {
                    bubble
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(message) = this.messages.get_mut(index) {
                                message.expanded = !message.expanded;
                                cx.notify();
                            }
                        }))
                })
                .child(
                    div()
                        .when(long && !message.expanded, |text| {
                            text.text_ellipsis().line_clamp(6)
                        })
                        .child(message.text.clone()),
                )
        });
        let copied = self.copied == Some(index);
        let idle = !self.busy();
        let can_copy = !message.text.is_empty() || message.thumbs.iter().any(Option::is_some);
        let actions = (can_copy || idle).then(|| {
            div()
                .flex()
                .items_center()
                .gap(px(2.0))
                .children(self.quote_action(index, message, cx))
                .when(can_copy, |row| {
                    row.child(
                        icon_button(
                            ("copy-user", index),
                            if copied {
                                "icons/check.svg"
                            } else {
                                "icons/copy.svg"
                            },
                            if copied {
                                palette.accent
                            } else {
                                palette.faint
                            },
                            palette.selected,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.copy(index, cx))),
                    )
                })
                .when(idle, |row| {
                    row.child(
                        icon_button(
                            ("edit-user", index),
                            "icons/pencil.svg",
                            palette.faint,
                            palette.selected,
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_edit(index, window, cx)
                        })),
                    )
                    .child(
                        icon_button(
                            ("retry-user", index),
                            "icons/refresh-cw.svg",
                            palette.faint,
                            palette.selected,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.retry_at(index, cx))),
                    )
                    .child(
                        icon_button(
                            ("delete-user", index),
                            "icons/trash.svg",
                            palette.faint,
                            palette.selected,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.delete_message(index, cx))),
                    )
                })
        });
        div()
            .w_full()
            .flex()
            .flex_col()
            .items_end()
            .gap(px(6.0))
            .children(media_block)
            .children(text_bubble)
            .children((message.receipt.operation > 0 && !self.busy() && message.receipt.status != Status::Complete)
                .then(|| div().text_size(px(11.5)).text_color(palette.muted)
                    .child(format!("{} · {}", message.receipt.model, message.receipt.status.label()))))
            .children((!message.receipt.instruction.is_empty()).then(|| div().text_color(palette.muted).child(message.receipt.instruction.clone())))
            .children(actions)
    }

    fn reply_row(
        &self,
        index: usize,
        message: &Message,
        last: bool,
        viewport_w: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        if self.editing == Some(index) {
            return div().w_full().child(self.edit_box(index, false, cx));
        }
        let palette = self.palette;
        let streaming = last && self.busy();
        let idle = !self.busy();
        let has_media = !message.shots.is_empty() || message.audio.is_some();
        let mut body = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .font(theme::serif())
            .text_size(px(15.0))
            .line_height(relative(1.7));
        if !message.text.is_empty() {
            body = body.children(
                message
                    .view
                    .as_ref()
                    .map(answer_view),
            );
        }
        if !message.shots.is_empty() {
            let hwnd = self.hwnd;
            let shot_max_w = (viewport_w - 40.0).clamp(200.0, 380.0);
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(12.0))
                    .children(message.shots.iter().enumerate().map(|(n, shot)| {
                        let path = shot.path.clone();
                        div()
                            .flex()
                            .flex_col()
                            .items_start()
                            .gap(px(6.0))
                            .children(shot.media.as_ref().map(|media| {
                                imageview::image_card(
                                    ("shot-img", index * 131 + n),
                                    format!("shot-img-{index}-{n}"),
                                    media,
                                    shot_max_w,
                                    320.0,
                                    12.0,
                                    palette,
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_lightbox_at(GallerySlot::Shot(index, n), cx);
                                }))
                            }))
                            .child(div().flex().gap(px(4.0)).children({
                                let mut buttons = Vec::new();
                                for (action, label) in
                                    ["打开", "复制", "文件夹", "改图"].into_iter().enumerate()
                                {
                                    let path = path.clone();
                                    buttons.push(
                                        media_button(
                                            format!("shot-{index}-{n}-{action}"),
                                            label,
                                            palette,
                                        )
                                        .on_click(cx.listener(
                                            move |this, _, window, cx| match action {
                                                0 => win::shell_open(&path),
                                                1 => win::shell_copy_image(hwnd, &path),
                                                2 => win::shell_select(&path),
                                                _ => this.edit_shot(&path, window, cx),
                                            },
                                        ))
                                        .into_any_element(),
                                    );
                                }
                                buttons
                            }))
                    })),
            );
        }
        if let Some(card) = &message.audio {
            body = body.child(self.audio_card(index, card, cx));
        }
        if message.text.is_empty() && !has_media && streaming {
            body = body.child(waiting_dots(palette));
        }
        let copied = self.copied == Some(index);
        let speaking = self.speaking == Some(Playing::Reply(index));
        let can_speak = self.tts.is_some() && !message.text.is_empty();
        let has_content =
            !message.text.is_empty() || !message.shots.is_empty() || message.audio.is_some();
        let can_retry = idle && has_content;
        let can_edit = idle && !message.text.is_empty();
        let can_delete = idle && (has_content || !message.calls.is_empty());
        let actions = (!streaming && (!message.text.is_empty() || can_retry || can_delete)).then(|| {
            div()
                .flex()
                .gap(px(2.0))
                .ml(px(-6.0))
                .when(!message.text.is_empty(), |row| {
                    row.child(
                        icon_button(
                            ("copy", index),
                            if copied {
                                "icons/check.svg"
                            } else {
                                "icons/copy.svg"
                            },
                            if copied {
                                palette.accent
                            } else {
                                palette.faint
                            },
                            palette.selected,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.copy(index, cx))),
                    )
                })
                .children(self.quote_action(index, message, cx))
                .when(can_speak, |row| {
                    row.child(
                        icon_button(
                            ("speak", index),
                            "icons/audio-lines.svg",
                            if speaking {
                                palette.accent
                            } else {
                                palette.faint
                            },
                            palette.selected,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.speak(index, false, cx))),
                    )
                    .child(
                        media_button(
                            ("save-speech", index),
                            if self.saving_speech == Some(index) {
                                "保存中…"
                            } else {
                                "保存音频"
                            },
                            palette,
                        )
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.speak(index, true, cx)),
                        ),
                    )
                })
                .when(can_edit, |row| {
                    row.child(
                        icon_button(
                            ("edit-reply", index),
                            "icons/pencil.svg",
                            palette.faint,
                            palette.selected,
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.start_edit(index, window, cx)
                        })),
                    )
                })
                .when(can_retry, |row| {
                    row.child(
                        icon_button(
                            ("retry", index),
                            "icons/refresh-cw.svg",
                            palette.faint,
                            palette.selected,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.retry_at(index, cx))),
                    )
                })
                .when(can_delete, |row| {
                    row.child(
                        icon_button(
                            ("delete-reply", index),
                            "icons/trash.svg",
                            palette.faint,
                            palette.selected,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.delete_message(index, cx))),
                    )
                })
        });
        let thoughts = (!message.thoughts.is_empty()).then(|| {
            let thinking = streaming && message.thought_for.is_none();
            let label = match message.thought_for {
                _ if thinking => "正在想".to_string(),
                Some(spent) if spent.as_secs() >= 1 => format!("想了 {} 秒", spent.as_secs()),
                _ => "想了一下".to_string(),
            };
            let open = message.thoughts_open;
            let header = div()
                .id(("thoughts", index))
                .flex()
                .items_center()
                .gap(px(5.0))
                .ml(px(-6.0))
                .px(px(6.0))
                .py(px(2.0))
                .rounded(px(7.0))
                .cursor_pointer()
                .text_size(px(12.5))
                .text_color(palette.muted)
                .hover(move |style| style.bg(palette.selected))
                .child(
                    svg()
                        .path("icons/lightbulb.svg")
                        .size(px(13.0))
                        .text_color(palette.faint),
                )
                .child(label)
                .child(
                    svg()
                        .path(if open {
                            "icons/chevron-down.svg"
                        } else {
                            "icons/chevron-right.svg"
                        })
                        .size(px(12.0))
                        .text_color(palette.faint),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(message) = this.messages.get_mut(index) {
                        message.thoughts_open = !message.thoughts_open;
                        cx.notify();
                    }
                }));
            // While it thinks, the newest lines show under the header.
            let shown = if open {
                Some(message.thoughts.trim().to_string())
            } else if thinking {
                let tail: Vec<&str> = message.thoughts.trim().lines().rev().take(2).collect();
                Some(tail.into_iter().rev().collect::<Vec<_>>().join("\n"))
            } else {
                None
            };
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(4.0))
                .child(header)
                .children(shown.map(|text| {
                    div()
                        .w_full()
                        .pl(px(10.0))
                        .border_l_2()
                        .border_color(palette.hairline)
                        .text_size(px(12.5))
                        .line_height(relative(1.6))
                        .text_color(palette.muted)
                        .when(!open, |text| text.line_clamp(2))
                        .child(text)
                }))
        });
        let kit = self.kit.clone();
        let calls = message.calls.iter().enumerate().map(|(n, state)| {
            let label = match &kit {
                Some(kit) => kit.label(&state.call.name),
                None => state.call.name.replace("__", " · "),
            };
            let (status, color) = match state.status {
                CallStatus::Pending => ("排队中", palette.muted),
                CallStatus::Waiting => ("等你确认", palette.accent),
                CallStatus::Review => ("结果待确认", palette.accent),
                CallStatus::Running => ("运行中", palette.muted),
                CallStatus::Done => ("完成", palette.faint),
                CallStatus::Failed => ("失败", palette.accent),
                CallStatus::Denied => ("没有运行", palette.faint),
                CallStatus::Unknown => ("外部结果未知", palette.accent),
            };
            let open = state.open || matches!(state.status, CallStatus::Waiting | CallStatus::Review);
            let header = div()
                .id(("call", index * 131 + n))
                .flex()
                .items_center()
                .gap(px(6.0))
                .cursor_pointer()
                .child(
                    svg()
                        .path("icons/wrench.svg")
                        .size(px(13.0))
                        .flex_none()
                        .text_color(palette.muted),
                )
                .child(
                    div()
                        .min_w(px(0.0))
                        .truncate()
                        .text_color(palette.ink)
                        .child(label),
                )
                .child(div().flex_none().text_color(color).child(status))
                .child(div().flex_1())
                .child(
                    svg()
                        .path(if open {
                            "icons/chevron-down.svg"
                        } else {
                            "icons/chevron-right.svg"
                        })
                        .size(px(12.0))
                        .flex_none()
                        .text_color(palette.faint),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(state) = this
                        .messages
                        .get_mut(index)
                        .and_then(|m| m.calls.get_mut(n))
                    {
                        state.open = !state.open;
                        cx.notify();
                    }
                }));
            let block = |text: String| {
                div()
                    .w_full()
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(px(7.0))
                    .bg(palette.surface)
                    .font(theme::mono())
                    .text_size(px(11.5))
                    .line_height(relative(1.5))
                    .text_color(palette.muted)
                    .child(text)
            };
            let choice = |id: usize, label: &'static str, primary: bool| {
                div()
                    .id(("decide", (index * 131 + n) * 3 + id))
                    .h(px(26.0))
                    .px(px(11.0))
                    .rounded(px(7.0))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_size(px(12.0))
                    .when(primary, |button| {
                        button.bg(palette.primary).text_color(palette.primary_ink)
                    })
                    .when(!primary, |button| {
                        button
                            .border_1()
                            .border_color(palette.hairline)
                            .text_color(palette.muted)
                    })
                    .hover(|style| style.opacity(0.88))
                    .child(label)
            };
            let asking = (state.status == CallStatus::Waiting).then(|| {
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(6.0))
                    .child(div().w_full().child(format!("允许执行，将结果交给 {}。超过 {RESULT_PREVIEW} 字先预览", message.receipt.model)))
                    .child(choice(0, "允许", true).on_click(
                        cx.listener(move |this, _, _, cx| this.decide(index, n, true, false, cx)),
                    ))
                    .child(choice(1, "本段沿用相同工具和参数", false).on_click(
                        cx.listener(move |this, _, _, cx| this.decide(index, n, true, true, cx)),
                    ))
                    .child(choice(2, "拒绝", false).on_click(
                        cx.listener(move |this, _, _, cx| this.decide(index, n, false, false, cx)),
                    ))
            });
            let review = state.review.as_ref().map(|text| {
                let generation = self.generation;
                let count = text.chars().count();
                let excerpt = if state.open { text.clone() } else { text.chars().take(RESULT_PREVIEW).collect() };
                div().flex().flex_col().gap(px(6.0))
                    .child(format!("{} · 待发送 {count} 字，点击标题{}",
                        message.receipt.model, if state.open { "收起" } else { "展开全部" }))
                    .child(div().id(("review-result", index * 131 + n)).max_h(px(160.0)).overflow_y_scroll().child(block(excerpt)))
                    .child(div().flex().flex_wrap().gap(px(5.0))
                        .child(choice(0, "仅发前 1500 字", true).on_click(cx.listener(move |this, _, _, cx| {
                            this.review_result(generation,index,n,RESULT_PREVIEW,cx)
                        })))
                        .child(choice(1, "发送全部保留结果", false).on_click(cx.listener(move |this, _, _, cx| {
                            this.review_result(generation,index,n,MAX_RESULT,cx)
                        })))
                        .child(choice(2, "不发结果", false).on_click(cx.listener(move |this, _, _, cx| {
                            this.review_result(generation,index,n,0,cx)
                        }))))
            });
            div()
                .w_full()
                .px(px(10.0))
                .py(px(7.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(palette.hairline)
                .bg(palette.raised)
                .font(theme::sans())
                .text_size(px(12.5))
                .line_height(relative(1.4))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(header)
                .when(open, |card| {
                    let written = serde_json::from_str::<serde_json::Value>(&state.call.arguments)
                        .ok().and_then(|v| serde_json::to_string_pretty(&v).ok())
                        .unwrap_or_else(|| state.call.arguments.clone());
                    card.child(block(written)).when(!state.result.is_empty(), |card| {
                        card.child(block(state.result.clone()))
                    })
                })
                .children(asking)
                .children(review)
        });
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .children(thoughts)
            .child(body)
            .children(calls)
            .children(self.receipt_row(index, message, streaming, cx))
            .children(actions)
    }

    fn audio_card(
        &self,
        index: usize,
        card: &AudioCard,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let palette = self.palette;
        let playing = self.speaking == Some(Playing::Clip(index));
        let elapsed = card.duration.as_secs();
        let duration = format!("{}:{:02}", elapsed / 60, elapsed % 60);
        let open = card.path.clone();
        let select = card.path.clone();
        div()
            .max_w(px(380.0))
            .p(px(10.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(palette.hairline)
            .bg(palette.raised)
            .font(theme::sans())
            .text_size(px(12.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .text_color(palette.muted)
                    .child(
                        svg()
                            .path("icons/audio-lines.svg")
                            .size(px(15.0))
                            .flex_none()
                            .text_color(palette.accent),
                    )
                    .child(div().flex_none().child(duration))
                    .child(div().min_w(px(0.0)).truncate().child(card.summary.clone())),
            )
            .child(
                div()
                    .flex()
                    .gap(px(3.0))
                    .child(
                        media_button(
                            ("play-clip", index),
                            if playing { "停止" } else { "播放" },
                            palette,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.play_clip(index, cx))),
                    )
                    .child(
                        media_button(("open-clip", index), "打开", palette)
                            .on_click(move |_, _, _| win::shell_open(&open)),
                    )
                    .child(
                        media_button(("show-clip", index), "文件夹", palette)
                            .on_click(move |_, _, _| win::shell_select(&select)),
                    ),
            )
    }

    fn attachments(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        if self.attachments.is_empty() {
            return None;
        }
        let palette = self.palette;
        let images = self
            .attachments
            .iter()
            .enumerate()
            .map(|(index, attachment)| {
                let dims = attachment
                    .media
                    .as_ref()
                    .map_or((0, 0), MediaImage::dimensions);
                let (chip_w, chip_h, img_w, img_h) = imageview::chip_geometry(dims, 56.0, 42.0, 112.0);
                let img_radius = if (chip_w - img_w).abs() < 0.5 && (chip_h - img_h).abs() < 0.5 {
                    8.0
                } else {
                    4.0f32.min(img_w.min(img_h) * 0.25)
                };
                div()
                    .id(("attachment-chip", index))
                    .w(px(chip_w + 2.0))
                    .h(px(chip_h + 2.0))
                    .flex_none()
                    .relative()
                    .rounded(px(9.0))
                    .overflow_hidden()
                    .border_1()
                    .border_color(palette.hairline)
                    .bg(palette.surface)
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |style| style.border_color(palette.accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_attachment_lightbox(index, cx);
                    }))
                    .child(match &attachment.media {
                        Some(media) => img(media.gpui.clone())
                            .w(px(img_w))
                            .h(px(img_h))
                            .rounded(px(img_radius))
                            .object_fit(ObjectFit::Contain)
                            .into_any_element(),
                        None => svg()
                            .path("icons/image.svg")
                            .size(px(20.0))
                            .text_color(palette.muted)
                            .into_any_element(),
                    })
                    .child(
                        div()
                            .id(("remove-reference", index))
                            .absolute()
                            .top(px(3.0))
                            .right(px(3.0))
                            .size(px(18.0))
                            .rounded_full()
                            .border_1()
                            .border_color(palette.hairline)
                            .bg(palette.raised)
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(move |style| style.bg(palette.selected))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if index < this.attachments.len() {
                                    this.attachments.remove(index);
                                    cx.notify();
                                }
                            }))
                            .child(
                                svg()
                                    .path("icons/x.svg")
                                    .size(px(11.0))
                                    .text_color(palette.ink),
                            ),
                    )
            });
        Some(
            div()
                .px(px(4.0))
                .pt(px(3.0))
                .flex()
                .flex_wrap()
                .gap(px(6.0))
                .children(images),
        )
    }

    fn parameter_chips(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let palette = self.palette;
        let mut row = div().flex().flex_wrap().items_center().gap(px(2.0));
        if let Some(spec) = self.image_spec() {
            for parameter in [
                ImageParameter::Size,
                ImageParameter::Resolution,
                ImageParameter::Quality,
                ImageParameter::Format,
            ] {
                let Some(value) = self.image_options.get(parameter) else {
                    continue;
                };
                let label = parameter
                    .choices(&spec)
                    .into_iter()
                    .find(|(wire, _)| *wire == value)
                    .map_or_else(|| value.to_string(), |(_, label)| label);
                let (id, name) = parameter.label();
                let sheet = Sheet::Image(parameter);
                row =
                    row.child(
                        chip(
                            id,
                            None,
                            format!("{name} {label}"),
                            palette,
                            self.sheet == sheet,
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| this.chip_clicked(sheet, window, cx),
                        )),
                    );
            }
        } else if let Some((provider, _)) = self.direct_speech_route() {
            let features = voice_features(provider.api, provider.plugin.as_deref());
            let voice = self.voice_label();
            if features.directory {
                row = row.child(
                    chip(
                        "voice-chip",
                        None,
                        voice,
                        palette,
                        self.sheet == Sheet::Voice,
                    )
                    .max_w(px(150.0))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.chip_clicked(Sheet::Voice, window, cx)
                    })),
                );
            } else {
                row = row.child(
                    div()
                        .px(px(8.0))
                        .max_w(px(150.0))
                        .truncate()
                        .text_size(px(11.5))
                        .text_color(palette.muted)
                        .child(voice),
                );
            }
            for (sheet, id, name) in [
                (Sheet::Speed, "speed-chip", "语速"),
                (Sheet::Stability, "stability-chip", "稳定度"),
                (Sheet::Style, "style-chip", "表现力"),
            ] {
                if (!features.custom_voice && sheet != Sheet::Speed) || (sheet == Sheet::Speed && features.speed[1] <= 0.0) {
                    continue;
                }
                let value = self.speech_parameter(sheet);
                let label = speech_choices(sheet, features)
                    .iter()
                    .find(|(choice, _)| *choice == value)
                    .map_or_else(|| format!("{value:.2}"), |(_, label)| (*label).to_string());
                row =
                    row.child(
                        chip(
                            id,
                            None,
                            format!("{name} {label}"),
                            palette,
                            self.sheet == sheet,
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| this.chip_clicked(sheet, window, cx),
                        )),
                    );
            }
        } else {
            return None;
        }
        Some(row)
    }

    fn composer(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let palette = self.palette;
        let streaming = self.busy();
        // The mic appears only when speech recognition is set up and keyed.
        let mic = self
            .asr
            .is_some()
            .then(|| self.recorder.is_some() || self.transcribing);
        let ready = self.ready(cx);
        let generation = self.generation;
        let send = div()
            .id("send")
            .size(px(30.0))
            .flex_none()
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .on_click(cx.listener(move |this, event: &gpui_kit::ClickEvent, window, cx| {
                if this.generation != generation || event.click_count() > 1 { return; }
                if streaming && this.busy() {
                    this.stop(cx)
                } else if ready && !streaming && !this.busy() {
                    this.submit(window, cx)
                }
            }));
        let send = if streaming {
            send.bg(palette.ink)
                .child(div().size(px(10.0)).rounded(px(2.5)).bg(palette.surface))
        } else {
            let (fill, arrow) = if ready {
                (palette.primary, palette.primary_ink)
            } else {
                (palette.hairline, palette.faint)
            };
            send.bg(fill).child(
                svg()
                    .path("icons/arrow-up.svg")
                    .size(px(16.0))
                    .text_color(arrow),
            )
        };
        let model = self.model_reference().map(|(_, reference)| reference.model);
        let brand = model
            .as_deref()
            .and_then(|model| crate::brand::model(model, palette.ink))
            .map(|image| crate::brand::badge(image, 14.0));
        let (levels, switch_only) = self.reasoning_levels();
        let fitted = self
            .reasoning
            .map(|level| self.route.as_ref().map_or(level, |r| r.display_level(level, &levels)));
        let reasoning = reasoning_label(fitted, switch_only);
        let chips = div()
            .flex_1()
            .min_w(px(0.0))
            .flex()
            .items_center()
            .gap(px(2.0))
            .child(
                chip_with(
                    "model",
                    brand,
                    model.unwrap_or_else(|| "选择模型".into()),
                    palette,
                    self.sheet == Sheet::Models,
                )
                .on_click(
                    cx.listener(|this, _, window, cx| this.chip_clicked(Sheet::Models, window, cx)),
                ),
            )
            .when(!levels.is_empty(), |chips| {
                chips.child(
                    chip(
                        "reasoning",
                        Some("icons/brain.svg"),
                        reasoning.into(),
                        palette,
                        self.sheet == Sheet::Reasoning,
                    )
                    .flex_none()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.chip_clicked(Sheet::Reasoning, window, cx)
                    })),
                )
            });
        div()
            .flex_none()
            .relative()
            .px(px(14.0))
            .pb(px(14.0))
            .pt(px(4.0))
            .children(self.sheet(cx))
            .child(
                div()
                    .rounded(px(18.0))
                    .border_1()
                    .border_color(palette.hairline)
                    .bg(palette.raised)
                    .pl(px(6.0))
                    .pr(px(7.0))
                    .pt(px(5.0))
                    .pb(px(7.0))
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .children(self.attachments(cx))
                    .child(
                        div()
                            .pl(px(2.0))
                            .text_size(px(13.5))
                            .child(Textarea::new(&self.input).appearance(false)),
                    )
                    .children(self.parameter_chips(cx))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(chips)
                            .children(mic.map(|mic| {
                                let seconds = self
                                    .recorder
                                    .as_ref()
                                    .map(|r| r.started.elapsed().as_secs());
                                let label = if self.transcribing {
                                    Some("转写…".to_string())
                                } else {
                                    seconds.map(|s| format!("{s}″"))
                                };
                                div()
                                    .id("mic")
                                    .tooltip(theme::tip("语音输入"))
                                    .h(px(26.0))
                                    .px(px(6.0))
                                    .flex_none()
                                    .rounded(px(8.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(4.0))
                                    .cursor_pointer()
                                    .hover(move |style| style.bg(palette.selected))
                                    .child(
                                        svg()
                                            .path("icons/mic.svg")
                                            .size(px(15.0))
                                            .flex_none()
                                            .text_color(if mic {
                                                palette.accent
                                            } else {
                                                palette.faint
                                            }),
                                    )
                                    .children(label.map(|text| {
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(palette.accent)
                                            .child(text)
                                    }))
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.dictate(window, cx)),
                                    )
                            }))
                            .child(send),
                    ),
            )
    }
}

impl Drop for ChatView {
    fn drop(&mut self) {
        self.release_quick();
        if self.run.is_some() {
            if let Some(abort) = self.abort.take() { abort.abort(); }
            self.interrupt_calls();
            self.drop_empty_reply();
            self.finish(Status::Stopped);
        }
        self.cancel_dictation();
        self.stop_playing();
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let vp = window.viewport_size();
        let viewport = (f32::from(vp.width), f32::from(vp.height));
        if self.quick { return self.quick_result(viewport.0, cx).into_any_element(); }
        let count = self.messages.len();
        let previous = self.scroll.item_count();
        if count != previous {
            self.scroll.splice(previous.min(count)..previous, count.saturating_sub(previous));
        }
        let rows = cx.processor(move |this: &mut Self, index: usize, _, cx| {
            let Some(message) = this.messages.get(index) else { return div().into_any_element() };
            let row = match message.role {
                Role::User => this.user_row(index, message, viewport.0, cx).into_any_element(),
                Role::Assistant => this.reply_row(index, message, index + 1 == count, viewport.0, cx).into_any_element(),
            };
            div().w_full().px(px(20.0)).py(px(8.0)).child(row).into_any_element()
        });
        let list = gpui_kit::list(self.scroll.clone(), rows).flex_1().min_h(px(0.0)).w_full();
        let lightbox = self.lightbox.as_ref().and_then(|lb| {
            imageview::render_lightbox(
                lb,
                palette,
                viewport,
                cx,
                |this: &mut Self| &mut this.lightbox,
                Self::handle_lightbox_action,
            )
        });
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            // A fresh press forgets which sheet the previous one closed.
            .capture_any_mouse_down(cx.listener(|this, _, _, _| this.dismissed = Sheet::None))
            .bg(palette.surface)
            .text_color(palette.ink)
            .font(theme::sans())
            .text_size(px(13.0))
            .child(self.header(cx))
            .child(list)
            .children(self.recovery(cx))
            .child(self.result_actions(cx))
            .child(self.composer(cx))
            .children(lightbox)
            .into_any_element()
    }
}

fn publish_config(dir: &std::path::Path, name: &str, source: &str, mut next: String) -> Result<(), String> {
    if source.starts_with('\u{feff}') && !next.starts_with('\u{feff}') {
        next.insert(0, '\u{feff}');
    }
    edit::publish(dir, &[edit::Change { name, before: Some(source.as_bytes()), after: next.as_bytes() }])
}

fn icon_button(
    id: impl Into<ElementId>,
    icon: &'static str,
    color: Rgba,
    hover: Rgba,
) -> Stateful<Div> {
    let button = div()
        .id(id)
        .size(px(28.0))
        .flex_none()
        .rounded(px(7.0))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(svg().path(icon).size(px(15.0)).text_color(color));
    match icon_hint(icon) {
        Some(hint) => button.tooltip(theme::tip(hint)),
        None => button,
    }
}

/// What a button that is only an icon does, for its tooltip.
fn icon_hint(icon: &str) -> Option<&'static str> {
    Some(match icon {
        "icons/eraser.svg" => "清空上下文",
        "icons/pin-off.svg" => "固定窗口，点别处不关闭",
        "icons/pin.svg" => "取消固定",
        "icons/clock.svg" => "历史",
        "icons/x.svg" => "关闭",
        "icons/copy.svg" => "复制",
        "icons/check.svg" => "已复制",
        "icons/pencil.svg" => "编辑",
        "icons/refresh-cw.svg" => "重新生成",
        "icons/trash.svg" => "删除",
        "icons/audio-lines.svg" => "朗读",
        _ => return None,
    })
}

fn reasoning_label(level: Option<Reasoning>, switch_only: bool) -> &'static str {
    match level {
        None => "默认",
        Some(Reasoning::None) => "关闭",
        Some(_) if switch_only => "开启",
        Some(Reasoning::Minimal) => "极低",
        Some(Reasoning::Low) => "低",
        Some(Reasoning::Medium) => "中",
        Some(Reasoning::High) => "高",
        Some(Reasoning::Xhigh) => "很高",
        Some(Reasoning::Max) => "最高",
    }
}

/// A small button under the input box that opens a sheet.
fn chip(
    id: &'static str,
    icon: Option<&'static str>,
    label: String,
    palette: Palette,
    open: bool,
) -> Stateful<Div> {
    let icon = icon.map(|icon| {
        svg().path(icon).size(px(13.0)).flex_none().text_color(palette.muted).into_any_element()
    });
    chip_with(id, icon, label, palette, open)
}

/// A chip led by any small element, such as a brand icon.
fn chip_with(
    id: &'static str,
    lead: Option<gpui_kit::AnyElement>,
    label: String,
    palette: Palette,
    open: bool,
) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(26.0))
        .min_w(px(0.0))
        .px(px(8.0))
        .rounded(px(8.0))
        .flex()
        .items_center()
        .gap(px(5.0))
        .cursor_pointer()
        .text_size(px(11.5))
        .text_color(palette.muted)
        .when(open, |chip| chip.bg(palette.selected))
        .hover(move |style| style.bg(palette.selected))
        .children(lead)
        .child(div().min_w(px(0.0)).truncate().child(label))
        .child(
            svg()
                .path("icons/chevron-down.svg")
                .size(px(12.0))
                .flex_none()
                .text_color(palette.faint),
        )
}

fn sheet_row(id: impl Into<ElementId>, palette: Palette, picked: bool) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(30.0))
        .flex_none()
        .px(px(9.0))
        .rounded(px(7.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .cursor_pointer()
        .when(picked, |row| row.bg(palette.selected))
        .hover(move |style| style.bg(palette.selected))
}

/// Three dots that take turns lighting up while the reply has not started.
fn waiting_dots(palette: Palette) -> impl IntoElement {
    if !theme::animations() {
        return div().text_size(px(13.)).text_color(palette.muted).child("等待回答");
    }
    div()
        .h(px(24.0))
        .flex()
        .items_center()
        .gap(px(5.0))
        .children((0..3usize).map(|dot| {
            div()
                .size(px(6.0))
                .rounded_full()
                .bg(palette.muted)
                .with_animation(
                    ("waiting", dot),
                    Animation::new(Duration::from_millis(1100)).repeat(),
                    move |element, progress| {
                        let phase = (progress - dot as f32 * 0.16).rem_euclid(1.0);
                        let level = (phase * std::f32::consts::TAU).cos() * 0.5 + 0.5;
                        element.opacity(0.22 + 0.78 * level)
                    },
                )
        }))
}

fn option_row(
    id: impl Into<ElementId>,
    palette: Palette,
    chosen: bool,
    label: impl Into<gpui_kit::SharedString>,
) -> Stateful<Div> {
    sheet_row(id, palette, chosen)
        .child(div().flex_1().min_w(px(0.0)).truncate().child(label.into()))
        .when(chosen, |row| {
            row.child(
                svg()
                    .path("icons/check.svg")
                    .size(px(14.0))
                    .flex_none()
                    .text_color(palette.accent),
            )
        })
}

fn media_button(id: impl Into<ElementId>, label: &'static str, palette: Palette) -> Stateful<Div> {
    div()
        .id(id)
        .px(px(9.0))
        .py(px(3.0))
        .rounded(px(7.0))
        .cursor_pointer()
        .font(theme::sans())
        .text_size(px(12.0))
        .text_color(palette.muted)
        .hover(move |style| style.bg(palette.selected))
        .child(label)
}

fn build_picker_defaults(
    assistant: &Assistant,
    chat_global: Option<&ModelRef>,
    image: Option<&ModelRef>,
    speech: Option<&ModelRef>,
    route: Option<&Route>,
) -> PickerDefaults {
    let assistant_uses_global = assistant
        .model
        .as_deref()
        .is_none_or(|model| model.trim().is_empty() || model.trim() == "default");
    let chat_assistant = if assistant_uses_global {
        chat_global.cloned()
    } else {
        assistant
            .model
            .as_deref()
            .and_then(ModelRef::parse)
            .or_else(|| {
                route.map(|route| ModelRef {
                    provider: route.provider_id.clone(),
                    model: route.model.clone(),
                })
            })
    };
    PickerDefaults {
        assistant_name: assistant.name.clone(),
        assistant_uses_global,
        chat_global: chat_global.cloned(),
        chat_assistant,
        image: image.cloned(),
        speech: speech.cloned(),
    }
}

fn speech_choices(sheet: Sheet, features: VoiceFeatures) -> Vec<(f32, &'static str)> {
    match sheet {
        Sheet::Speed => [
            (0.85, "0.85×"), (1.0, "1.0×"), (1.1, "1.1×"), (1.15, "1.15×"), (1.2, "1.2×"), (1.3, "1.3×")
        ].into_iter().filter(|(v, _)| (features.speed[0]..=features.speed[1]).contains(v)).collect(),
        Sheet::Stability => vec![(0.3, "创意 0.3"), (0.5, "自然 0.5"), (0.8, "稳定 0.8")],
        Sheet::Style => vec![(0.0, "关 0.0"), (0.3, "轻 0.3"), (0.6, "强 0.6")],
        _ => Vec::new(),
    }
}

fn speech_route(
    providers: &[SpeechProvider],
    reference: Option<&str>,
) -> Option<(SpeechProvider, String)> {
    let reference = ModelRef::parse(reference?)?;
    let provider = providers
        .iter()
        .find(|provider| provider.id == reference.provider && provider.enabled)?;
    let stored = secrets::read_in(secrets::NS_SPEECH, &provider.id)?;
    if provider.keys_to_try(&stored, 0).is_empty() {
        return None;
    }
    Some((provider.clone(), reference.model))
}

fn voice_summary(voice: &str, features: VoiceFeatures, options: &speech::TtsOptions) -> String {
    let mut fields = vec![voice.to_string()];
    if features.speed[1] > 0.0 {
        fields.push(format!("语速 {}×", options.speed.unwrap_or(1.0)));
    }
    if features.custom_voice {
        for (label, value) in [
            ("稳定度", options.stability),
            ("相似度", options.similarity_boost),
            ("表现力", options.style),
        ] {
            if let Some(value) = value {
                fields.push(format!("{label} {value}"));
            }
        }
    }
    if features.language && !options.language.is_empty() && options.language != "auto" {
        fields.push(options.language.clone());
    }
    fields.join(" · ")
}

/// What goes to the model for the messages that come before the reply being
/// asked for.
fn outgoing_turns(answered: &[Message]) -> Vec<Turn> {
    let mut turns: Vec<Turn> = Vec::new();
    let Some(latest) = answered.last() else { return turns };
    if latest.receipt.purpose != Some(Purpose::Chat) { return turns; }
    let start = answered.iter().rposition(|m| m.role == Role::User
        && m.receipt.purpose == Some(Purpose::Chat) && m.receipt.new_material).unwrap_or(0);
    for m in &answered[start..] {
        if m.receipt.purpose != Some(Purpose::Chat) || m.receipt.excluded
            || m.receipt.scope != latest.receipt.scope
            || m.receipt.destination != latest.receipt.destination
            || (m.receipt.operation != latest.receipt.operation && m.receipt.status != Status::Complete)
        {
            continue;
        }
        // A reply stopped while the model was still thinking has nothing to
        // send, and strict APIs refuse an empty turn.
        if m.role == Role::Assistant && m.text.is_empty() && m.calls.is_empty() {
            continue;
        }
        // After individual message deletions, skip leading orphan assistant
        // turns and merge consecutive plain same-role turns so strict APIs
        // (Anthropic / Gemini) always receive alternating roles.
        if turns.is_empty() && m.role == Role::Assistant && m.calls.is_empty() {
            continue;
        }
        let calls: Vec<ToolCall> = m.calls.iter().map(|state| state.call.clone()).collect();
        let results: Vec<ToolResult> = m
            .calls
            .iter()
            .map(|state| ToolResult {
                id: state.call.id.clone(),
                name: state.call.name.clone(),
                text: state.result.clone(),
            })
            .collect();
        if calls.is_empty()
            && let Some(prev) = turns
                .last_mut()
                .filter(|prev| prev.role == m.role && prev.calls.is_empty() && prev.results.is_empty())
        {
            if !prev.text.is_empty() && !m.text.is_empty() {
                prev.text.push_str("\n\n");
            }
            prev.text.push_str(&m.text);
            prev.pictures.extend(m.pictures.iter().cloned());
            continue;
        }
        turns.push(Turn {
            calls,
            ..Turn {
                role: m.role,
                text: m.text.clone(),
                pictures: m.pictures.clone(),
                calls: Vec::new(),
                results: Vec::new(),
            }
        });
        if !results.is_empty() {
            turns.push(Turn {
                results,
                ..Turn::user("")
            });
        }
    }
    turns
}

/// The captured content as the opening user message, with decoded media headers.
fn first_turn(content: Content) -> (Turn, Vec<Option<MediaImage>>) {
    match content {
        Content::Text(text) => (Turn::user(text), Vec::new()),
        Content::Files(files) => {
            let list: Vec<String> = files
                .iter()
                .filter_map(|path| path.file_name().map(|name| name.to_string_lossy().into_owned()))
                .collect();
            (Turn::user(list.join("\n")), Vec::new())
        }
        Content::Image(image) => {
            let (mime, bytes) = match image.format {
                ImageFormat::Png => ("image/png", image.bytes),
                ImageFormat::Dib => {
                    let bmp = imageview::dib_to_bmp(&image.bytes).unwrap_or(image.bytes);
                    ("image/bmp", bmp)
                }
            };
            let picture = Picture {
                mime: mime.into(),
                base64: win::base64(&bytes),
            };
            let media = MediaImage::from_bytes(bytes);
            (
                Turn {
                    pictures: vec![picture],
                    ..Turn::user("")
                },
                vec![media],
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    #[test]
    fn first_turn_wraps_raw_dib_into_valid_bmp_for_api_and_preview() {
        let img = ::image::RgbaImage::new(40, 24);
        let mut bmp = Vec::new();
        ::image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut bmp), ::image::ImageFormat::Bmp)
            .unwrap();
        let raw_dib = bmp[14..].to_vec();
        let (turn, thumbs) = first_turn(Content::Image(crate::capture::Image {
            format: ImageFormat::Dib,
            bytes: raw_dib,
        }));
        assert_eq!(turn.pictures.len(), 1);
        assert_eq!(turn.pictures[0].mime, "image/bmp");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&turn.pictures[0].base64)
            .unwrap();
        assert!(decoded.starts_with(b"BM"));
        let media = thumbs[0].as_ref().expect("DIB fallback should produce a renderable MediaImage");
        assert_eq!(media.dimensions(), (40, 24));
    }

    fn message(role: Role, text: &str) -> Message {
        Message {
            original: None,
            receipt: Receipt { purpose: Some(Purpose::Chat), status: Status::Complete, ..Default::default() },
            plan: None,
            role,
            text: text.into(),
            pictures: Vec::new(),
            thumbs: Vec::new(),
            shots: Vec::new(),
            audio: None,
            view: None,
            expanded: false,
            thoughts: String::new(),
            thinking_since: None,
            thought_for: None,
            thoughts_open: false,
            calls: Vec::new(),
        }
    }

    #[test]
    fn removed_selection_releases_the_last_reference_to_original_media() {
        let mut selected = message(Role::User, "");
        let image = Arc::new(ReferenceImage { mime: "image/png".into(), bytes: vec![1, 2, 3] });
        let witness = Arc::downgrade(&image);
        selected.original = Some(Original { image: Some(image), document: None });
        let mut entries = vec![selected];
        let drafts = Default::default();
        assert!(task::original_in(&entries, &drafts).is_some());
        entries.remove(0);
        assert!(task::original_in(&entries, &drafts).is_none());
        assert!(witness.upgrade().is_none());
    }

    #[test]
    fn tool_approval_scopes_use_canonical_objects_with_ordered_arrays() {
        let a = canonical_arguments(r#"{"x":1,"n":{"a":1,"b":2}}"#).unwrap();
        let b = canonical_arguments(r#"{"n":{"b":2,"a":1},"x": 1}"#).unwrap();
        assert_eq!(a, b);
        assert_ne!(a, canonical_arguments(r#"{"x":1,"n":{"a":2,"b":2}}"#).unwrap());
        assert_ne!(canonical_arguments(r#"{"k":[1,2]}"#), canonical_arguments(r#"{"k":[2,1]}"#));
        assert!(canonical_arguments("[").is_err());
        assert!(canonical_arguments("null").is_err());
    }

    #[test]
    fn a_deleted_media_card_does_not_change_permissions_on_the_prompt() {
        let mut speech = message(Role::User, "only for speech");
        speech.receipt.purpose = Some(Purpose::Speech);
        let mut image = message(Role::User, "only for image");
        image.receipt.purpose = Some(Purpose::Images);
        let mut old = message(Role::Assistant, "tool result from A");
        old.receipt.destination = "A".into();
        let mut chat = message(Role::User, "only for B");
        chat.receipt.destination = "B".into();
        assert_eq!(outgoing_turns(&[speech, image, old, chat]), vec![Turn::user("only for B")]);
    }

    #[test]
    fn revising_a_requirement_uses_only_the_material_in_this_scope() {
        let mut old = message(Role::User, "old");
        old.receipt.new_material = true;
        let mut current = message(Role::User, "chosen material");
        current.receipt.new_material = true;
        current.receipt.scope = 5;
        let mut followup = message(Role::User, "why?");
        followup.receipt.scope = 5;
        let mut log = vec![old, current, followup];
        assert_eq!(revision::original_in_scope(&log, 5).unwrap().text, "chosen material");
        log[1].receipt.excluded = true;
        assert!(revision::original_in_scope(&log, 5).is_none());
    }

    #[test]
    fn independent_materials_never_replay_the_previous_ones() {
        let mut log = Vec::new();
        for operation in 1..=10 {
            let mut user = message(Role::User, &format!("item {operation}"));
            user.receipt.new_material = true;
            user.receipt.operation = operation;
            log.push(user);
            assert_eq!(outgoing_turns(&log), vec![Turn::user(format!("item {operation}"))]);
            let mut reply = message(Role::Assistant, &format!("response {operation}"));
            reply.receipt.operation = operation;
            log.push(reply);
        }
        log.push(message(Role::User, "why?"));
        assert_eq!(outgoing_turns(&log), vec![Turn::user("item 10"), Turn::assistant("response 10"), Turn::user("why?")]);
    }

    #[test]
    fn incomplete_and_legacy_items_are_never_replayed() {
        let mut old = message(Role::User, "private");
        old.receipt = Receipt::default();
        let mut partial = message(Role::Assistant, "incomplete");
        partial.receipt.operation = 1;
        partial.receipt.status = Status::Partial;
        let mut current = message(Role::User, "new");
        current.receipt.operation = 2;
        assert_eq!(outgoing_turns(&[old, partial, current]), vec![Turn::user("new")]);
    }

    #[test]
    fn a_reply_that_never_got_past_thinking_is_not_sent_back() {
        let mut stopped = message(Role::Assistant, "");
        stopped.thoughts = "let me see".into();
        let turns = outgoing_turns(&[
            message(Role::User, "first"),
            stopped,
            message(Role::User, "second"),
            message(Role::Assistant, "answer"),
            message(Role::User, "third"),
        ]);
        let sent: Vec<_> = turns.iter().map(|turn| (turn.role, turn.text.as_str())).collect();
        assert_eq!(
            sent,
            [(Role::User, "first\n\nsecond"), (Role::Assistant, "answer"), (Role::User, "third")]
        );
    }
}
