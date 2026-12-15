use super::{
    AttachmentPreviews, ConversationPane, ExternalDropPreview, Library, Palette, PendingPrompt,
    Provider, RunningTurn, WriteLane, chat_button,
};
use gpui::{
    AnyElement, App, BoxShadow, ClipboardEntry, Context, DragMoveEvent, Entity, EntityInputHandler,
    ExternalPaths, FocusHandle, Focusable, ImageFormat, KeyBinding, PathPromptOptions,
    SharedString, Subscription, Task, TestSupportExt as _, Window, canvas, div, point, prelude::*,
    px, rgb, rgba, svg,
};
use gpui_component::{
    Sizable, Size, WindowExt,
    input::{Enter, InputEvent, Paste, Textarea, TextareaState},
    tooltip::Tooltip,
};
use refract_native::conversation::{
    Attachment, ConversationDraft, ConversationId, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENTS,
    attach_conversation_files, attach_conversation_image,
    partition_supported_conversation_attachments, save_conversation_draft,
    supported_attachment_extension,
};
use std::{
    cell::Cell,
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

/// Hysteresis deadband (px) for the soft-wrap two-row latch: once
/// stacked, a draft only returns to the single row when its
/// unwrapped width fits the single-row budget with this much to
/// spare, so widths in the dead zone between the single-row and
/// full-width budgets cannot flip-flop the layout every repaint.
const SOFT_WRAP_HYSTERESIS_PX: f32 = 16.;

/// Horizontal space the textarea itself consumes around its text:
/// `Size::XSmall` editor padding is `input_px() == 4px` per side in
/// gpui-component 0.11.0, and gpui-base reserves a further 10px
/// right margin (`RIGHT_MARGIN`) that the wrap width subtracts.
const TEXTAREA_HORIZONTAL_INSET_PX: f32 = 18.;

/// Assumed model-picker + send/stop width before the first paint
/// probes it. Slightly above the ~131px observed with the default
/// model so a restored long draft stacks immediately instead of
/// crushing for a frame; borderline drafts self-correct once the
/// measured width lands.
const FALLBACK_CONTROLS_WIDTH_PX: f32 = 160.;

/// Pure soft-wrap latch decision. `text_width` is the draft shaped
/// on one line; entering needs it past the single-row budget (or
/// the laid-out `wrapped` fallback, consulted only while currently
/// single-row). Exiting a latched state additionally requires
/// fresh painted measurements, so a stale or missing probe can
/// hold the stack but never release it.
///
/// The `wrapped` fallback only counts inside the hysteresis
/// deadband (`text_width > budget - hysteresis`). Entered that way
/// it cannot immediately release next frame, because releasing
/// requires `text_width <= budget - hysteresis`, and outside the
/// deadband it never enters at all — so estimator disagreement
/// beyond the deadband settles in the single row instead of
/// recreating the oscillation, and identical inputs always reach
/// a fixed point.
fn soft_wrap_stacked(
    was_latched: bool,
    text_width: f32,
    single_row_text_budget: f32,
    wrapped_in_single_row: bool,
    measurements_ready: bool,
) -> bool {
    let exit_threshold = (single_row_text_budget - SOFT_WRAP_HYSTERESIS_PX).max(0.);
    if was_latched {
        !(measurements_ready && text_width <= exit_threshold)
    } else {
        text_width > single_row_text_budget
            || (wrapped_in_single_row && text_width > exit_threshold)
    }
}

pub(super) struct Composer {
    pub(super) input: Entity<TextareaState>,
    pub(super) attachments: Vec<Attachment>,
    attachment_focus: HashMap<String, FocusHandle>,
    attach_focus: FocusHandle,
    focus_scope: FocusHandle,
    pub(super) dirty: bool,
    save_timer: Option<Task<()>>,
    _subscriptions: [Subscription; 5],
    /// Focus-border ease: `focus_mix` runs 0 (resting rim) → 1 (accent)
    /// over `workspace_motion::LAYOUT_DURATION` on focus in/out.
    focus_active: Cell<bool>,
    focus_mix: Cell<f32>,
    focus_from: Cell<f32>,
    focus_start: Cell<Option<Instant>>,
    /// Latched two-row state for single-paragraph soft-wrapped
    /// drafts; see `soft_wrap_stacked`. Unconditional triggers
    /// (explicit newlines, narrow panes, permission cards) never
    /// touch it.
    two_row_latched: Cell<bool>,
    /// Last painted width of the `#chat-composer` capsule, reported
    /// by an absolute canvas probe during paint.
    capsule_width: Rc<Cell<Option<f32>>>,
    /// Last painted width of the controls row (model picker +
    /// send/stop), which renders in both capsule layouts.
    controls_width: Rc<Cell<Option<f32>>>,
    /// Stop ↔ Send/Steer morph for the primary button while a turn runs:
    /// `morph_mix` runs 0 (red Stop) → 1 (accent Steer) over
    /// `workspace_motion::LAYOUT_DURATION` as the composer fills/empties.
    pub(super) morph_active: Cell<bool>,
    pub(super) morph_mix: Cell<f32>,
    pub(super) morph_from: Cell<f32>,
    pub(super) morph_start: Cell<Option<Instant>>,
}

pub(crate) fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new(
        "shift-enter",
        Enter {
            secondary: true,
            shift: true,
        },
        Some("RefractChat > Input"),
    )]);
}

impl Composer {
    pub(super) fn new(
        draft: ConversationDraft,
        window: &mut Window,
        cx: &mut Context<ConversationPane>,
    ) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 6)
                .placeholder("Ask anything…")
                .default_value(draft.text)
        });
        let events = cx.subscribe(&input, |pane, input, event: &InputEvent, cx| {
            let is_current = pane
                .composer
                .as_ref()
                .is_some_and(|composer| composer.input == input);
            if is_current && matches!(event, InputEvent::Change) {
                pane.schedule_draft_save(cx);
                cx.notify();
            }
        });
        let input_focus = input.read(cx).focus_handle(cx);
        let focus_scope = cx.focus_handle();
        let mut composer = Self {
            input,
            attachments: draft.attachments,
            attachment_focus: HashMap::new(),
            attach_focus: cx.focus_handle().tab_stop(true).tab_index(1),
            focus_scope: focus_scope.clone(),
            dirty: false,
            save_timer: None,
            focus_active: Cell::new(false),
            focus_mix: Cell::new(0.),
            focus_from: Cell::new(0.),
            focus_start: Cell::new(None),
            two_row_latched: Cell::new(false),
            capsule_width: Rc::new(Cell::new(None)),
            controls_width: Rc::new(Cell::new(None)),
            morph_active: Cell::new(false),
            morph_mix: Cell::new(0.),
            morph_from: Cell::new(0.),
            morph_start: Cell::new(None),
            _subscriptions: [
                events,
                cx.on_focus(&input_focus, window, |_, _, cx| cx.notify()),
                cx.on_blur(&input_focus, window, |_, _, cx| cx.notify()),
                cx.on_focus_in(&focus_scope, window, |_, _, cx| cx.notify()),
                cx.on_focus_out(&focus_scope, window, |_, _, _, cx| cx.notify()),
            ],
        };
        composer.sync_attachment_focus(cx);
        composer
    }

    pub(super) fn sync_attachment_focus(&mut self, cx: &App) {
        self.attachment_focus
            .retain(|token, _| self.attachments.iter().any(|item| &item.token == token));
        for item in &self.attachments {
            self.attachment_focus
                .entry(item.token.clone())
                .or_insert_with(|| cx.focus_handle().tab_stop(true).tab_index(1));
        }
    }

    pub(super) fn focus(&self, window: &mut Window, cx: &mut App) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    pub(super) fn draft(&self, provider: Option<Provider>, cx: &App) -> ConversationDraft {
        ConversationDraft {
            text: self.input.read(cx).value().to_string(),
            attachments: self.attachments.clone(),
            provider: provider.map(|provider| provider.as_str().into()),
        }
    }
}

impl ConversationPane {
    /// Keep the composer placeholder in step with the turn state:
    /// steering is available while a turn runs, and the stopping text
    /// while a Stop is in flight.
    pub(super) fn sync_composer_placeholder(&self, window: &mut Window, cx: &mut Context<Self>) {
        let text = match &self.running {
            Some(running) if running.is_stopping() => "Stopping turn…",
            Some(_) => "Steer the agent while it works…",
            None => "Ask anything…",
        };
        if let Some(composer) = &self.composer {
            composer
                .input
                .update(cx, |input, cx| input.set_placeholder(text, window, cx));
        }
    }

    /// Debounced draft save. Runs on the pane entity: typing notifies
    /// only the pane, and the flush bridges to the Library (which owns
    /// the project paths and sidebar list refresh).
    pub(super) fn schedule_draft_save(&mut self, cx: &mut Context<Self>) {
        let Some(composer) = &mut self.composer else {
            return;
        };
        composer.dirty = true;
        let delay = cx.background_executor().timer(Duration::from_millis(350));
        // The flush bridges straight to the owner: routing it through a
        // pane update would hold the pane lock while Library flush tries
        // to update the same pane.
        let owner = self.owner.clone();
        composer.save_timer = Some(cx.spawn(async move |_pane, cx| {
            delay.await;
            if let Some(owner) = owner {
                let _ = owner.update(cx, |library, cx| {
                    library.flush_chat_draft(cx);
                });
            }
        }));
    }
}

/// Why one rejected dropped file cannot be attached, in a single line
/// for the bottom-right toast.
fn agent_drop_rejection_message(path: &Path) -> String {
    let name = crate::external_drop::dropped_file_name(path);
    if path.is_dir() {
        return format!("Cannot attach “{name}”: only individual files can be attached.");
    }
    let extension = path.extension().and_then(|value| value.to_str());
    let supported = supported_attachment_extension(path).is_some();
    if !supported {
        return match extension {
            Some(value) => format!(
                "Unsupported file type (.{value}). Agent accepts images, PDF, TeX, BibTeX, \
                 Markdown, text, CSV, and DOCX."
            ),
            None => {
                "Unsupported file type (no extension). Agent accepts images, PDF, TeX, BibTeX, \
                 Markdown, text, CSV, and DOCX."
                    .into()
            }
        };
    }
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.len() > MAX_ATTACHMENT_BYTES => {
            format!("Cannot attach “{name}”: it is larger than 20 MiB.")
        }
        Ok(_) => format!("Cannot attach “{name}”."),
        Err(_) => format!("Cannot attach “{name}”: the file could not be read."),
    }
}

/// One-line summary of the files a mixed drop skipped.
fn dropped_skipped_message(unsupported: &[PathBuf], limit_skipped: usize) -> String {
    let mut parts = Vec::new();
    if !unsupported.is_empty() {
        parts.push(crate::external_drop::skipped_unsupported_message(
            unsupported,
        ));
    }
    if limit_skipped > 0 {
        parts.push(format!(
            "Skipped {limit_skipped} supported file{}: attachment limit reached.",
            if limit_skipped == 1 { "" } else { "s" }
        ));
    }
    parts.join(" ")
}

impl ConversationPane {
    /// Track an external (OS) file drag moving over the sheet. The
    /// paths do not change during one drag, so an unchanged set keeps
    /// its fade-in start instead of restarting the animation; the
    /// attachment count and composer readiness are part of the
    /// cache key so a preview cannot go stale if either changes
    /// mid-drag. A modal dialog suppresses the preview entirely:
    /// GPUI dispatches drag moves by bounds, including under modals.
    pub(super) fn update_external_drop_preview(
        &mut self,
        event: &DragMoveEvent<ExternalPaths>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            if self.external_drop.borrow_mut().take().is_some() {
                cx.notify();
            }
            return;
        }
        if !event.bounds.contains(&event.event.position) {
            if self.external_drop.borrow_mut().take().is_some() {
                cx.notify();
            }
            return;
        }
        let paths = event.drag(cx).paths().to_vec();
        let (ready, current) = self.external_drop_readiness();
        if self.external_drop.borrow().as_ref().is_some_and(|preview| {
            preview.paths == paths && preview.ready == ready && preview.current == current
        }) {
            return;
        }
        let mut preview = self.external_drop_preview_for(paths, cx);
        if let Some(existing) = self.external_drop.borrow().as_ref() {
            preview.started = existing.started;
        }
        *self.external_drop.borrow_mut() = Some(preview);
        cx.notify();
    }

    /// Whether the composer can accept attachments right now (it
    /// exists and no conversation load is in flight) and how many
    /// attachments it currently holds.
    fn external_drop_readiness(&self) -> (bool, usize) {
        match &self.composer {
            Some(composer) => (self.load_task.is_none(), composer.attachments.len()),
            None => (false, 0),
        }
    }

    fn external_drop_preview_for(&self, paths: Vec<PathBuf>, cx: &App) -> ExternalDropPreview {
        let (ready, current) = self.external_drop_readiness();
        let remaining = MAX_ATTACHMENTS.saturating_sub(current);
        let (valid_paths, _) = partition_supported_conversation_attachments(&paths);
        let droppable = valid_paths.len().min(remaining);
        let valid = ready && droppable > 0;
        let label = if self.load_task.is_some() {
            "Chat is still loading".into()
        } else if self.composer.is_none() {
            "Chat isn’t ready for attachments".into()
        } else if valid {
            if droppable == 1 {
                format!(
                    "Drop {} to attach",
                    crate::external_drop::dropped_file_name(&valid_paths[0])
                )
            } else {
                format!("Drop {droppable} files to attach")
            }
        } else if remaining == 0 {
            "Maximum attachments reached".into()
        } else if !paths.is_empty() && paths.iter().all(|path| path.is_dir()) {
            "Folders can’t be attached".into()
        } else if !paths.is_empty()
            && paths.iter().all(|path| {
                supported_attachment_extension(path).is_some()
                    && std::fs::metadata(path).is_ok_and(|metadata| {
                        metadata.is_file() && metadata.len() > MAX_ATTACHMENT_BYTES
                    })
            })
        {
            "File exceeds 20 MiB limit".into()
        } else {
            "Unsupported file type".into()
        };
        ExternalDropPreview {
            paths,
            ready,
            current,
            valid,
            label: label.into(),
            show_badge: ready && (valid || remaining == 0),
            started: cx.background_executor().now(),
        }
    }

    /// Hand dropped paths to the owning Library (deferred, like the
    /// paperclip button, so the Library's draft flush cannot re-enter
    /// this pane while it is borrowed by the drop listener).
    pub(super) fn drop_external_files(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A modal on top of the sheet owns the drop surface; files
        // released over it must not attach underneath (and must not
        // toast — the dialog is the user's current context).
        if window.has_active_dialog(cx) {
            if self.external_drop.borrow_mut().take().is_some() {
                cx.notify();
            }
            return;
        }
        self.external_drop.borrow_mut().take();
        if let Some(owner) = self.owner.clone() {
            window.defer(cx, move |window, app| {
                let _ = owner.update(app, |library, cx| {
                    library.attach_dropped_files(paths, window, cx)
                });
            });
        }
        cx.notify();
    }

    /// The Option A drag-over overlay: a tinted inset frame in the
    /// accent (droppable) or error (rejected) rim with a centered
    /// pill naming the file(s) and the attachment count.
    pub(super) fn external_drop_overlay(
        &self,
        palette: Palette,
        window: &mut Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let preview = self.external_drop.borrow().clone()?;
        let opacity = if cx.reduce_motion() {
            1.
        } else if let Some(progress) = crate::workspace_motion::layout_progress(
            preview.started,
            cx.background_executor().now(),
        ) {
            if window.is_visible() {
                window.request_animation_frame();
            }
            progress
        } else {
            1.
        };
        let rim = if preview.valid {
            palette.accent
        } else {
            palette.error
        };
        let tint = if preview.valid {
            rgb(palette.sheet_bg).opacity(0.75)
        } else {
            rgb(palette.error_surface).opacity(0.88)
        };
        let mut pill = div()
            .id("agent-drop-pill")
            .debug_selector(|| "agent-drop-pill".into())
            .flex()
            .items_center()
            .gap(px(8.))
            .min_w(px(0.))
            .max_w_full()
            .max_w(px(420.))
            .rounded_full()
            .bg(rgb(palette.capsule_bg))
            .border_1()
            .border_color(rgb(rim))
            .shadow(vec![BoxShadow {
                inset: false,
                color: rgba(palette.shadow).into(),
                offset: point(px(0.), px(4.)),
                blur_radius: px(16.),
                spread_radius: px(0.),
            }])
            .px(px(14.))
            .py(px(7.))
            .child(
                svg()
                    .path(if preview.valid {
                        "refract/attach.svg"
                    } else {
                        "refract/alert.svg"
                    })
                    .size(px(16.))
                    .text_color(rgb(rim)),
            )
            .child(
                div()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(px(12.5))
                    .text_color(rgb(palette.text))
                    .child(preview.label.clone()),
            );
        if preview.show_badge {
            pill = pill.child(
                div()
                    .id("agent-drop-badge")
                    .debug_selector(|| "agent-drop-badge".into())
                    .flex_none()
                    .rounded_full()
                    .bg(rgb(palette.selection))
                    .px(px(6.))
                    .py(px(1.))
                    .font_family(crate::monospace_font())
                    .text_size(px(10.5))
                    .text_color(rgb(palette.muted))
                    .child(format!("{}/{MAX_ATTACHMENTS}", preview.current)),
            );
        }
        Some(
            div()
                .id("agent-drop-overlay")
                .debug_selector(|| "agent-drop-overlay".into())
                .absolute()
                .inset_0()
                .p(px(10.))
                .opacity(opacity)
                .child(
                    div()
                        .w_full()
                        .h_full()
                        .rounded(px(10.))
                        .border(px(1.5))
                        .border_color(rgb(rim))
                        .bg(tint)
                        .flex()
                        .items_center()
                        .justify_center()
                        .px(px(12.))
                        .child(pill),
                )
                .into_any_element(),
        )
    }
}

impl Library {
    pub(crate) fn flush_chat_draft(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(selection) = &self.selection else {
            return true;
        };
        let pane_entity = selection.conversation.clone();
        let draft = pane_entity.update(cx, |pane, cx| {
            let Some(composer) = &mut pane.composer else {
                return None;
            };
            composer.save_timer = None;
            if !composer.dirty {
                return None;
            }
            let mut draft = composer.draft(pane.provider, cx);
            // While a turn runs, unsent text lives in the pending prompt
            // and any not-yet-persisted steers; saving the draft must
            // carry all of it, in chronological order, so closing or
            // crashing the app never loses typed text.
            let mut recovery: Vec<PendingPrompt> = Vec::new();
            if let Some(running) = &pane.running {
                if let Some(pending) = &running.pending {
                    recovery.push(pending.clone());
                }
                for steer in running.steers.iter().filter(|steer| !steer.persisted) {
                    recovery.push(steer.prompt.clone());
                }
            }
            for prompt in recovery.into_iter().rev() {
                prompt.prepend_to(&mut draft);
            }
            Some(draft)
        });
        let Some(draft) = draft else {
            return true;
        };
        let active = pane_entity.read(cx).active.clone();
        match save_conversation_draft(&self.projects_dir, &selection.project, &active, &draft) {
            Ok(()) => {
                pane_entity.update(cx, |pane, _| {
                    if let Some(composer) = &mut pane.composer {
                        composer.dirty = false;
                    }
                });
                let (sidebar_open, list_busy) = {
                    let pane = pane_entity.read(cx);
                    (pane.sidebar_open, pane.list_task.is_some())
                };
                if sidebar_open {
                    let updated = !list_busy
                        && self
                            .projects_dir
                            .join(&selection.project.id)
                            .canonicalize()
                            .is_ok_and(|root| {
                                pane_entity
                                    .update(cx, |pane, cx| pane.update_draft_row(&root, &draft, cx))
                            });
                    if !updated {
                        self.refresh_conversation_list(cx);
                    }
                    cx.notify();
                }
                true
            }
            Err(error) => {
                pane_entity.update(cx, |pane, cx| {
                    pane.error = Some(format!("Couldn’t save chat draft. {error}"));
                    cx.notify();
                });
                cx.notify();
                false
            }
        }
    }

    /// Land an attachment result (paperclip picker, clipboard paste,
    /// or external drop) on the conversation it started from, unless
    /// the project or chat changed meanwhile. Picker/paste failures
    /// keep the pane's inline error; dropped-file failures surface as
    /// a toast so every drag-and-drop failure lands in the
    /// bottom-right stack.
    #[allow(clippy::too_many_arguments)]
    fn finish_conversation_attach(
        &mut self,
        result: Result<Vec<Attachment>, String>,
        id: &ConversationId,
        sequence: u64,
        error_as_toast: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.entry_write_task = None;
        if self.project_open_sequence == sequence
            && let Some(selection) = &self.selection
            && selection.conversation.read(cx).active == *id
        {
            let pane_entity = selection.conversation.clone();
            let attached = match result {
                Ok(files) if !files.is_empty() => pane_entity.update(cx, |pane, cx| {
                    if let Some(composer) = &mut pane.composer {
                        composer.attachments.extend(files);
                        composer.sync_attachment_focus(cx);
                        composer.dirty = true;
                        cx.notify();
                        true
                    } else {
                        false
                    }
                }),
                Ok(_) => false,
                Err(error) => {
                    if error_as_toast {
                        self.show_toast(
                            format!("Couldn’t attach files. {error}"),
                            true,
                            window,
                            cx,
                        );
                    } else {
                        pane_entity.update(cx, |pane, cx| {
                            pane.error = Some(format!("Couldn’t attach files. {error}"));
                            cx.notify();
                        });
                    }
                    false
                }
            };
            if attached {
                self.flush_chat_draft(cx);
            }
        }
        self.resume_after_write(window, cx);
    }

    fn attach_to_conversation(
        &mut self,
        screenshot: Option<Vec<u8>>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy(WriteLane::PROJECT_READY) || self.has_pending_navigation() {
            return;
        }
        let Some(selection) = &self.selection else {
            return;
        };
        let pane_entity = selection.conversation.clone();
        let pane = pane_entity.read(cx);
        let Some(composer) = &pane.composer else {
            return;
        };
        let remaining = MAX_ATTACHMENTS.saturating_sub(composer.attachments.len());
        if remaining == 0 || pane.load_task.is_some() {
            return;
        }
        let id = pane.active.clone();
        let project = selection.project.clone();
        pane_entity.update(cx, |pane, _| pane.error = None);
        let sequence = self.project_open_sequence;
        let path = self.projects_dir.clone();
        let executor = cx.background_executor().clone();
        let picker = screenshot.is_none().then(|| {
            cx.prompt_for_paths(PathPromptOptions {
                files: true,
                directories: false,
                multiple: true,
                prompt: Some("Upload files & photos".into()),
            })
        });
        self.entry_write_task = Some(cx.spawn_in(window, async move |library, cx| {
            let result = if let Some(image) = screenshot {
                executor
                    .spawn(async move {
                        attach_conversation_image(&path, &project, &image).map(|image| vec![image])
                    })
                    .await
                    .map_err(|error| error.to_string())
            } else {
                match picker
                    .expect("an attachment picker when no image was pasted")
                    .await
                {
                    Ok(Ok(Some(files))) => executor
                        .spawn(async move {
                            attach_conversation_files(&path, &project, &files, remaining)
                        })
                        .await
                        .map_err(|error| error.to_string()),
                    Ok(Err(error)) => Err(error.to_string()),
                    _ => Ok(Vec::new()),
                }
            };
            let _ = library.update_in(cx, |library, window, cx| {
                library.finish_conversation_attach(result, &id, sequence, false, window, cx);
            });
        }));
        cx.notify();
    }

    /// Attach files dropped from the OS onto the floating sheet.
    /// Mirrors the paperclip picker's async background path (same
    /// write-lane and project/chat sequence guards,
    /// `sync_attachment_focus`, and draft flush); unsupported files
    /// never reach `attach_conversation_files` and are reported as
    /// toasts instead.
    pub(super) fn attach_dropped_files(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() || window.has_active_dialog(cx) {
            return;
        }
        let Some(selection) = &self.selection else {
            return;
        };
        let pane_entity = selection.conversation.clone();
        let extracted = {
            let pane = pane_entity.read(cx);
            pane.composer.as_ref().map(|composer| {
                (
                    MAX_ATTACHMENTS.saturating_sub(composer.attachments.len()),
                    pane.load_task.is_some(),
                    pane.active.clone(),
                    selection.project.clone(),
                )
            })
        };
        let Some((remaining, loading, id, project)) = extracted else {
            self.show_toast(
                "Couldn’t attach files. Wait for the chat to finish loading.",
                true,
                window,
                cx,
            );
            return;
        };
        if remaining == 0 {
            self.show_toast(
                format!("Maximum of {MAX_ATTACHMENTS} attachments reached."),
                true,
                window,
                cx,
            );
            return;
        }
        if loading || self.busy(WriteLane::PROJECT_READY) || self.has_pending_navigation() {
            self.show_toast(
                "Couldn’t attach files. Wait for the current project operation to finish.",
                true,
                window,
                cx,
            );
            return;
        }
        let (valid_all, unsupported) = partition_supported_conversation_attachments(&paths);
        let droppable = valid_all.len().min(remaining);
        let limit_skipped = valid_all.len() - droppable;
        if droppable == 0 {
            let message = if unsupported.len() > 1 {
                crate::external_drop::rejected_all_message("attach", "", &unsupported)
            } else {
                let first = unsupported.first().unwrap_or(&paths[0]);
                agent_drop_rejection_message(first)
            };
            self.show_toast(message, true, window, cx);
            return;
        }
        if !unsupported.is_empty() || limit_skipped > 0 {
            self.show_toast(
                dropped_skipped_message(&unsupported, limit_skipped),
                true,
                window,
                cx,
            );
        }
        let valid = valid_all[..droppable].to_vec();
        pane_entity.update(cx, |pane, _| pane.error = None);
        let sequence = self.project_open_sequence;
        let path = self.projects_dir.clone();
        let executor = cx.background_executor().clone();
        self.entry_write_task = Some(cx.spawn_in(window, async move |library, cx| {
            let result = executor
                .spawn(async move { attach_conversation_files(&path, &project, &valid, remaining) })
                .await
                .map_err(|error| error.to_string());
            let _ = library.update_in(cx, |library, window, cx| {
                library.finish_conversation_attach(result, &id, sequence, true, window, cx);
            });
        }));
        cx.notify();
    }

    fn remove_draft_attachment(
        &mut self,
        token: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = &self.selection else {
            return;
        };
        let token = token.to_owned();
        let removed = selection.conversation.update(cx, |pane, cx| {
            let Some(composer) = &mut pane.composer else {
                return false;
            };
            let Some(index) = composer
                .attachments
                .iter()
                .position(|item| item.token == token)
            else {
                return false;
            };
            composer.attachments.remove(index);
            if composer
                .attachment_focus
                .remove(&token)
                .is_some_and(|focus| focus.is_focused(window))
            {
                let next = index.min(composer.attachments.len().saturating_sub(1));
                let focus = composer
                    .attachments
                    .get(next)
                    .and_then(|item| composer.attachment_focus.get(&item.token))
                    .unwrap_or(&composer.attach_focus)
                    .clone();
                window.focus(&focus, cx);
            }
            composer.dirty = true;
            cx.notify();
            true
        });
        if !removed {
            return;
        }
        self.flush_chat_draft(cx);
        cx.notify();
    }
}

impl ConversationPane {
    // GPUI render helper: layout inputs come straight from the parent
    // render pass, so a parameter struct would add churn without reuse.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn composer_view(
        &self,
        composer: &Composer,
        previews: &AttachmentPreviews<'_>,
        palette: Palette,
        window: &Window,
        cx: &Context<Self>,
        entry_write_busy: bool,
        idle_busy: bool,
    ) -> impl IntoElement {
        let remaining = composer.attachments.len() < MAX_ATTACHMENTS;
        let disabled = self.load_task.is_some() || entry_write_busy || !remaining;
        let can_send = !composer.input.read(cx).value().trim().is_empty();
        let permission_pending = self
            .running
            .as_ref()
            .and_then(RunningTurn::pending_permission)
            .is_some();
        let focus_within =
            composer.focus_scope.contains_focused(window, cx) || self.model_menu.is_some();
        let editor_shown = self.editor_shown.get();
        // Ease the capsule border between its resting rim and the accent
        // on focus in/out (200ms layout ease, executor clock). The resting
        // rim is the stronger input border in Light mode, where
        // `sheet_rim` on white capsule/sheet surfaces nearly vanishes.
        let resting_border = if (palette.sheet_bg >> 16) & 0xff > 0x80 {
            palette.input_border
        } else {
            palette.sheet_rim
        };
        let border = {
            let mut mix = composer.focus_mix.get();
            if composer.focus_active.get() != focus_within {
                composer.focus_active.set(focus_within);
                composer.focus_from.set(mix);
                composer.focus_start.set(if cx.reduce_motion() {
                    None
                } else {
                    Some(cx.background_executor().now())
                });
                if cx.reduce_motion() {
                    mix = if focus_within { 1. } else { 0. };
                    composer.focus_mix.set(mix);
                }
            }
            if let Some(start) = composer.focus_start.get() {
                let target = if focus_within { 1. } else { 0. };
                if cx.reduce_motion() {
                    composer.focus_start.set(None);
                    mix = target;
                } else if let Some(progress) =
                    crate::workspace_motion::layout_progress(start, cx.background_executor().now())
                {
                    if window.is_visible() {
                        window.request_animation_frame();
                    }
                    let from = composer.focus_from.get();
                    mix = from + (target - from) * progress;
                } else {
                    composer.focus_start.set(None);
                    mix = target;
                }
                composer.focus_mix.set(mix);
            }
            crate::palette::mix_color(resting_border, palette.accent, mix)
        };
        // An external file drag over the sheet takes the rim over:
        // accent when the drop would attach, error when it would not.
        let border = match self.external_drop.borrow().as_ref() {
            Some(preview) if preview.valid => palette.accent,
            Some(_) => palette.error,
            None => border,
        };
        let tooltip = if remaining {
            "Upload files & photos"
        } else {
            "Maximum of 10 attachments"
        };
        // Pending attachments stack inside the top of the capsule. While
        // a permission card is up they stay capped (and scrollable) so
        // the stop control always remains visible in short panes.
        let attachments_block = (!composer.attachments.is_empty()).then(|| {
            div()
                .id("chat-draft-fields")
                .debug_selector(|| "chat-draft-fields".into())
                .flex_none()
                .flex()
                .flex_wrap()
                .gap_2()
                .px(px(12.))
                .pt(px(10.))
                .when(permission_pending, |block| {
                    block.max_h(px(36.)).overflow_y_scroll()
                })
                .children(composer.attachments.iter().map(|item| {
                    let token = item.token.clone();
                    let tooltip = format!("Remove {}", item.name);
                    div()
                        .id(SharedString::from(item.token.clone()))
                        .relative()
                        .flex_none()
                        .child(previews.render(item, palette, &cx.weak_entity()))
                        .child(
                            chat_button(
                                "remove-attachment",
                                palette,
                                cx,
                                move |pane, window, cx| {
                                    if let Some(owner) = pane.owner.clone() {
                                        let token = token.clone();
                                        window.defer(cx, move |window, app| {
                                            let _ = owner.update(app, |library, cx| {
                                                library.remove_draft_attachment(&token, window, cx)
                                            });
                                        });
                                    }
                                },
                            )
                            .track_focus(&composer.attachment_focus[&item.token])
                            .aria_label(tooltip.clone())
                            .absolute()
                            .top(px(-5.))
                            .right(px(-5.))
                            .size(px(20.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .tooltip(move |window, cx| {
                                Tooltip::new(tooltip.clone()).build(window, cx)
                            })
                            .child(
                                svg()
                                    .path("refract/close.svg")
                                    .size(px(14.))
                                    .text_color(rgb(palette.muted)),
                            ),
                        )
                }))
        });
        // Two-row capsule degradation: once the draft wraps to a second
        // visual line, or the pane itself is narrow, the single-row
        // layout would crush the textarea between the paperclip and a
        // long model label. Stack the input on top and keep the actions
        // on their own row inside the same capsule.
        //
        // The soft-wrap case cannot be read back from the laid-out
        // height statelessly: stacking widens the textarea, so a
        // draft that wrapped narrow can report one line (or, with
        // the height check alone, flip between two and three lines)
        // at the wide width — deciding from that height oscillates
        // on every repaint (cursor blink, mouse move, focus
        // animation, typing) and clips a line on single-row frames.
        // Instead the decision compares the draft shaped on one line
        // against the width the single row would give it, latched
        // with a hysteresis deadband (`soft_wrap_stacked`).
        let two_row = {
            let input_state = composer.input.read(cx);
            let text = input_state.value();
            let explicit_lines = text.matches('\n').count() + 1;
            let viewport_width = f32::from(window.viewport_size().width);
            let pane_width = self
                .owner
                .as_ref()
                .and_then(|owner| {
                    owner
                        .read_with(cx, |library, _| {
                            let sidebar = library.workspace_layout.sidebar_width(viewport_width);
                            // Mirror the workspace split: the agent sits in
                            // the `editor_width` left column whenever a
                            // preview or a tool pane splits the workspace,
                            // regardless of whether the editor itself is
                            // shown. (A tool forces `preview` off in
                            // `displayed_panes`, so it needs its own arm.)
                            match library.selection.as_ref() {
                                Some(selection)
                                    if library
                                        .displayed_panes(selection, viewport_width)
                                        .preview
                                        || selection.tool.is_some() =>
                                {
                                    library.workspace_layout.editor_width(viewport_width)
                                }
                                _ => (viewport_width - sidebar).max(0.),
                            }
                        })
                        .ok()
                })
                .unwrap_or(viewport_width);
            if permission_pending {
                // While a permission card is up the input and
                // attachments are height-capped so the stop control
                // stays visible in short panes; stacking a second
                // row would defeat the cap. The soft-wrap latch is
                // left untouched so it resumes correctly afterwards.
                false
            } else if explicit_lines >= 2 || pane_width < 480. {
                // Unconditional stacking; the latch is not consulted
                // or modified on this path.
                true
            } else if text.is_empty() {
                composer.two_row_latched.set(false);
                false
            } else {
                let was_latched = composer.two_row_latched.get();
                let capsule_measured = composer.capsule_width.get();
                let controls_measured = composer.controls_width.get();
                // The capsule probe fills the padding box inside the
                // 1px border, so a measured width already excludes
                // the border; the fallback is the outer width, which
                // still has to subtract it.
                let (capsule_w, border_px) = match capsule_measured {
                    Some(width) => (width, 0.),
                    None if editor_shown => ((pane_width - 32.).max(0.), 2.),
                    None => ((pane_width - 32.).clamp(0., 600.), 2.),
                };
                let controls_w = controls_measured.unwrap_or(FALLBACK_CONTROLS_WIDTH_PX);
                // Width available for text in single-row mode:
                // capsule minus border, the row's `px(8.)` padding,
                // the 28px attach button, the two `gap(px(6.))`
                // gaps, the controls, and the textarea inset.
                let single_row_text_budget = (capsule_w
                    - border_px
                    - 16.
                    - 28.
                    - 12.
                    - controls_w
                    - TEXTAREA_HORIZONTAL_INSET_PX)
                    .max(0.);
                // Unwrapped width at the textarea's 13px text size.
                // Drafts far too long for the budget skip shaping
                // (the textarea shapes them on layout anyway) and
                // simply count as over budget. The cutoff scales
                // with the budget — as a heuristic, at 3px per
                // character most glyphs cannot fit more on one line
                // — because split mode has no 600px capsule cap, so
                // a flat byte limit could condemn a draft that fits
                // a wide pane. The byte-length pre-check keeps the
                // character count off huge pastes. Zero-width and
                // combining characters count toward the limit while
                // adding no width, so a draft made mostly of them
                // may stack unnecessarily; it stays stable and
                // releases as soon as it is shortened.
                let max_single_line_chars = (single_row_text_budget / 3.).ceil().max(256.) as usize;
                let over_fast_path = text.len() > max_single_line_chars.saturating_mul(4)
                    || text.chars().count() > max_single_line_chars;
                let text_width = if over_fast_path {
                    f32::INFINITY
                } else {
                    let run = window.text_style().to_run(text.len());
                    f32::from(
                        window
                            .text_system()
                            .shape_line(text, px(13.), &[run], None)
                            .width,
                    )
                };
                // Belt-and-suspenders entry trigger from the last
                // layout: `content_height_f64()` reports
                // lines × line height (verified in gpui-base
                // 0.11.0: 20/40/60px for 1/2/3 lines at the laid-out
                // 20px line height, 19.5/39px at the nominal 19.5px),
                // so 1.5 × line height separates one line from two
                // or more. The previous extra `> 40.` floor missed
                // every exactly-two-line wrap. Consulted only to
                // enter from single-row mode, and there only inside
                // the hysteresis deadband (see `soft_wrap_stacked`);
                // the widened two-row height never decides the exit.
                let wrapped = match input_state.line_height() {
                    Some(line_height) if f32::from(line_height) > 0. => {
                        input_state.content_height_f64() > f64::from(f32::from(line_height)) * 1.5
                    }
                    _ => false,
                };
                let stacked = soft_wrap_stacked(
                    was_latched,
                    text_width,
                    single_row_text_budget,
                    wrapped,
                    capsule_measured.is_some() && controls_measured.is_some(),
                );
                composer.two_row_latched.set(stacked);
                stacked
            }
        };
        let input_field = div()
            .id("chat-input")
            .flex_1()
            .min_w(px(0.))
            .debug_selector(|| "chat-input".into())
            .key_context("RefractChat")
            .capture_action({
                let input = composer.input.clone();
                cx.listener(move |pane, action: &Enter, window, cx| {
                    if input.update(cx, |input, cx| {
                        input.marked_text_range(window, cx).is_some()
                    }) {
                        cx.stop_propagation();
                        return;
                    }
                    if !action.secondary {
                        cx.stop_propagation();
                        if let Some(owner) = pane.owner.clone() {
                            window.defer(cx, move |window, app| {
                                let _ = owner.update(app, |library, cx| {
                                    library.send_assistant_turn(window, cx)
                                });
                            });
                        }
                    }
                })
            })
            .capture_action(cx.listener(|pane, _: &Paste, window, cx| {
                if let Some(item) = cx.read_from_clipboard()
                    && let Some(ClipboardEntry::Image(image)) = item.entries().iter().find(
                        |entry| matches!(entry, ClipboardEntry::Image(image) if image.format == ImageFormat::Png)
                    )
                {
                    cx.stop_propagation();
                    if let Some(owner) = pane.owner.clone() {
                        let bytes = image.bytes.clone();
                        window.defer(cx, move |window, app| {
                            let _ = owner.update(app, |library, cx| {
                                library.attach_to_conversation(Some(bytes), window, cx)
                            });
                        });
                    }
                }
            }))
            .child(
                Textarea::new(&composer.input)
                    .aria_label("Ask anything")
                    .appearance(false)
                    .bordered(false)
                    .with_size(Size::XSmall)
                    .min_h(px(36.))
                    .max_h(px(if permission_pending { 36. } else { 120. }))
                    .py(px(4.))
                    .text_size(px(13.))
                    .line_height(gpui::relative(1.5)),
            );
        let attach_button = chat_button("attach", palette, cx, move |pane, window, cx| {
            if !disabled && let Some(owner) = pane.owner.clone() {
                window.defer(cx, move |window, app| {
                    let _ = owner.update(app, |library, cx| {
                        library.attach_to_conversation(None, window, cx)
                    });
                });
            }
        })
        .track_focus(&composer.attach_focus)
        .size(px(28.))
        .flex_none()
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .tab_stop(!disabled)
        .when(disabled, |button| button.cursor_default().opacity(0.5))
        .tooltip(move |window, cx| Tooltip::new(tooltip).build(window, cx))
        .child(
            svg()
                .path("refract/attach.svg")
                .size(px(18.))
                .text_color(rgb(palette.muted)),
        );
        // The canvas probe reports this row's painted width for the
        // next frame's single-row budget. It is absolutely
        // positioned inside the relative container, paints nothing,
        // and is not hit-testable, so it cannot affect layout. A
        // changed width schedules one deferred re-render so the
        // budget never stays stale until an unrelated repaint;
        // neither probed width depends on `two_row`, so that
        // follow-up frame cannot oscillate.
        let view = cx.weak_entity();
        let controls = div()
            .flex_none()
            .relative()
            .child({
                let controls_width = composer.controls_width.clone();
                let view = view.clone();
                canvas(
                    move |bounds, window, cx| {
                        let width = f32::from(bounds.size.width);
                        if width > 0.
                            && controls_width
                                .get()
                                .is_none_or(|old| (old - width).abs() > 0.5)
                        {
                            controls_width.set(Some(width));
                            let view = view.clone();
                            window.defer(cx, move |_, cx| {
                                let _ = view.update(cx, |_, cx| cx.notify());
                            });
                        }
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .inset_0()
            })
            .child(self.assistant_controls(can_send, palette, window, cx, idle_busy));
        let body = if two_row {
            div()
                .flex()
                .flex_col()
                .child(div().flex().px(px(12.)).pt(px(6.)).child(input_field))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(8.))
                        .pb(px(8.))
                        .child(attach_button)
                        .child(div().flex_1())
                        .child(controls),
                )
        } else {
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .px(px(8.))
                .py(px(4.))
                .child(attach_button)
                .child(input_field)
                .child(controls)
        };
        // Floating rim-lit capsule docked as a flex-none footer: the
        // message list and empty state always end cleanly above it. The
        // capsule is a single row first (paperclip, auto-growing text,
        // model picker + send/stop), switching to two rows inside the
        // same capsule when the draft wraps or the pane is narrow (see
        // `two_row` above). Centered to the 600px reading column in
        // expanded mode and full-width in split mode.
        div()
            .flex_none()
            .px(px(16.))
            .pt(px(6.))
            .pb(px(12.))
            .flex()
            .justify_center()
            .child(
                div()
                    .id("chat-composer")
                    .debug_selector(|| "chat-composer".into())
                    .test_support()
                    .track_focus(&composer.focus_scope)
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .w_full()
                    .when(!editor_shown, |capsule| capsule.max_w(px(600.)))
                    .rounded(px(16.))
                    .border_1()
                    .border_color(rgb(border))
                    .bg(rgb(palette.capsule_bg))
                    .shadow(vec![BoxShadow {
                        inset: false,
                        color: rgba(palette.shadow).into(),
                        offset: point(px(0.), px(4.)),
                        blur_radius: px(16.),
                        spread_radius: px(0.),
                    }])
                    // Painted-width probe for the soft-wrap budget;
                    // absolutely positioned, paints nothing, sits
                    // behind the capsule content, and schedules a
                    // deferred re-render when the width changes.
                    .child({
                        let capsule_width = composer.capsule_width.clone();
                        let view = view.clone();
                        canvas(
                            move |bounds, window, cx| {
                                let width = f32::from(bounds.size.width);
                                if width > 0.
                                    && capsule_width
                                        .get()
                                        .is_none_or(|old| (old - width).abs() > 0.5)
                                {
                                    capsule_width.set(Some(width));
                                    let view = view.clone();
                                    window.defer(cx, move |_, cx| {
                                        let _ = view.update(cx, |_, cx| cx.notify());
                                    });
                                }
                            },
                            |_, (), _, _| {},
                        )
                        .absolute()
                        .inset_0()
                    })
                    .children(attachments_block)
                    .child(body),
            )
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::initialize_app;
    use gpui::{ClipboardItem, Image, Modifiers, TestAppContext, VisualTestContext};
    use refract_native::{
        conversation::{ConversationId, load_conversation_draft},
        create_project,
    };
    use std::io::Cursor;

    /// Open a fresh project at desktop width with its composer
    /// painted. The caller keeps the returned temp profile alive
    /// (and, on Windows, the `pdf_worker_test_lock` guard) through
    /// its last assertion.
    fn open_composer_fixture(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        std::path::PathBuf,
        refract_native::Project,
        Entity<Library>,
        &mut VisualTestContext,
        Entity<ConversationPane>,
    ) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_project(project.clone(), window, cx);
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        let pane = conversation_pane(cx, &library);
        (profile, projects, project, library, cx, pane)
    }

    fn conversation_pane(
        cx: &mut VisualTestContext,
        library: &Entity<Library>,
    ) -> Entity<ConversationPane> {
        cx.update(|_, app| {
            library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .clone()
        })
    }

    fn set_composer_draft(cx: &mut VisualTestContext, pane: &Entity<ConversationPane>, text: &str) {
        let text = text.to_owned();
        cx.update(|window, app| {
            pane.clone().update(app, |pane, cx| {
                pane.composer
                    .as_ref()
                    .unwrap()
                    .input
                    .update(cx, |input, cx| {
                        input.set_value(text, window, cx);
                    });
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
    }

    fn refresh_cycles(cx: &mut VisualTestContext, cycles: usize) {
        for _ in 0..cycles {
            cx.refresh().unwrap();
            cx.run_until_parked();
        }
        cx.refresh().unwrap();
    }

    fn assert_composer_two_row(cx: &mut VisualTestContext, context: &str) {
        let input = cx.debug_bounds("chat-input").unwrap();
        let attach = cx.debug_bounds("attach").unwrap();
        let send = cx.debug_bounds("send").unwrap();
        assert!(
            input.bottom() <= attach.top() + px(1.),
            "{context}: composer must stay in two-row layout: input {input:?} attach {attach:?}"
        );
        assert_eq!(
            attach.center().y,
            send.center().y,
            "{context}: attach and send must share the action row: attach {attach:?} send {send:?}"
        );
    }

    fn assert_composer_single_row(cx: &mut VisualTestContext, context: &str) {
        let input = cx.debug_bounds("chat-input").unwrap();
        let attach = cx.debug_bounds("attach").unwrap();
        assert!(
            input.top() < attach.bottom() && attach.top() < input.bottom(),
            "{context}: composer must be in single-row layout: input {input:?} attach {attach:?}"
        );
    }

    #[test]
    fn soft_wrap_hysteresis_enters_over_budget_and_stays_in_deadband() {
        // Budget 300px, deadband 16px: exit only at or below 284px.
        assert!(!soft_wrap_stacked(false, 300., 300., false, true));
        assert!(soft_wrap_stacked(false, 301., 300., false, true));
        // The wrapped fallback enters only inside the deadband,
        // where it cannot release again under identical inputs.
        assert!(soft_wrap_stacked(false, 290., 300., true, true));
        assert!(!soft_wrap_stacked(false, 100., 300., true, true));
        assert!(soft_wrap_stacked(true, 290., 300., false, true));
        assert!(!soft_wrap_stacked(true, 284., 300., false, true));
        assert!(soft_wrap_stacked(true, 400., 300., false, true));
        // Without fresh painted measurements a latch can hold but
        // never release, even for a draft that now fits easily.
        assert!(soft_wrap_stacked(true, 100., 300., false, false));
        // The wrapped fallback never holds a latch open by itself:
        // exiting is decided by width against the deadband.
        assert!(!soft_wrap_stacked(true, 100., 300., true, true));
    }

    #[gpui::test]
    fn composer_stacks_two_rows_for_multiline_drafts_and_narrow_panes(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let (_profile, _projects, _project, library, cx, _pane) = open_composer_fixture(cx);

        // Single line at desktop width: every control shares the input center.
        let input = cx.debug_bounds("chat-input").unwrap();
        let send = cx.debug_bounds("send").unwrap();
        let attach = cx.debug_bounds("attach").unwrap();
        let picker = cx.debug_bounds("model-picker-trigger").unwrap();
        for control in [attach, picker, send] {
            assert_eq!(control.center().y, input.center().y);
        }
        assert_eq!(attach.size, send.size);
        assert_eq!(input.left() - attach.right(), send.left() - picker.right());
        assert_eq!(
            cx.debug_bounds("new-chat").unwrap().center().y,
            cx.debug_bounds("expand-chat").unwrap().center().y
        );

        // A second visual line stacks the input above the action row.
        cx.update(|window, app| {
            let pane = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .clone();
            pane.update(app, |pane, cx| {
                pane.composer
                    .as_ref()
                    .unwrap()
                    .input
                    .update(cx, |input, cx| {
                        input.set_value("first line\nsecond line", window, cx);
                    });
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        let input = cx.debug_bounds("chat-input").unwrap();
        let attach = cx.debug_bounds("attach").unwrap();
        assert_eq!(
            attach.center().y,
            cx.debug_bounds("send").unwrap().center().y
        );
        assert!(
            input.bottom() <= attach.top() + px(1.),
            "multiline composer must stack input above actions: input {input:?} attach {attach:?}"
        );

        // Back to one line the capsule returns to its single row.
        cx.update(|window, app| {
            let pane = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .clone();
            pane.update(app, |pane, cx| {
                pane.composer
                    .as_ref()
                    .unwrap()
                    .input
                    .update(cx, |input, cx| input.set_value("", window, cx));
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();
        let input = cx.debug_bounds("chat-input").unwrap();
        let attach = cx.debug_bounds("attach").unwrap();
        assert!(
            input.top() < attach.bottom() && attach.top() < input.bottom(),
            "single-line draft must return to one row: input {input:?} attach {attach:?}"
        );
        let _ = library;
    }

    /// Regression: the narrow-pane estimate only recognised the split
    /// left column while a PDF preview was displayed. With a tool pane
    /// open (which forces the preview off) — or with the preview shown
    /// but the editor hidden — it fell back to the full content width,
    /// so a narrow agent column kept the single-row capsule and crushed
    /// the textarea between the paperclip and the model picker.
    #[gpui::test]
    fn composer_stacks_two_rows_when_a_tool_narrows_the_agent_column(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let (_profile, _projects, _project, library, cx, _pane) = open_composer_fixture(cx);

        // Narrow the left column, then open Versions: with no preview
        // displayed, the agent pane is still that narrow column.
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.workspace_layout.resize(
                    refract_native::workspace_layout::Divider::Editor,
                    320.,
                    1440.,
                );
                view.select_workspace_tool(crate::WorkspaceTool::Versions, window, cx);
                cx.notify();
            });
        });
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(selection.tool, Some(crate::WorkspaceTool::Versions));
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();

        let input = cx.debug_bounds("chat-input").unwrap();
        let attach = cx.debug_bounds("attach").unwrap();
        assert!(
            input.bottom() <= attach.top() + px(1.),
            "composer must stack in a narrow split column with a tool open: input {input:?} attach {attach:?}"
        );

        // Same split column with the preview back and the editor hidden:
        // the agent pane is still the narrow left column.
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                view.close_workspace_tools(cx);
                view.workspace_layout.panes.editor = false;
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.refresh().unwrap();

        let input = cx.debug_bounds("chat-input").unwrap();
        let attach = cx.debug_bounds("attach").unwrap();
        assert!(
            input.bottom() <= attach.top() + px(1.),
            "composer must stack in a narrow split column with only the preview shown: input {input:?} attach {attach:?}"
        );
    }

    #[gpui::test]
    fn pastes_and_removes_a_screenshot_without_losing_draft_text(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let (_profile, projects, project, library, cx, _pane) = open_composer_fixture(cx);
        let input = cx.debug_bounds("chat-input").unwrap();
        assert_eq!(input.size.height, px(36.));
        cx.simulate_click(input.center(), Modifiers::none());
        cx.simulate_input("Continue the draft");
        let mut bytes = Cursor::new(Vec::new());
        image::RgbaImage::new(2, 2)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let image = Image::from_bytes(ImageFormat::Png, bytes.into_inner());
        cx.write_to_clipboard(ClipboardItem::new_image(&image));
        cx.update(|window, app| window.dispatch_action(Box::new(Paste), app));
        cx.run_until_parked();
        cx.refresh().unwrap();
        let id = ConversationId::default();
        let draft = load_conversation_draft(&projects, &project, &id).unwrap();
        assert_eq!(draft.text, "Continue the draft");
        assert_eq!(draft.attachments[0].name, "Pasted screenshot.png");

        cx.run_until_parked();
        cx.refresh().unwrap();
        let thumbnail = cx.debug_bounds("preview-attachment").unwrap();
        assert_eq!(thumbnail.size, gpui::size(px(92.), px(66.)));
        cx.simulate_click(thumbnail.center(), Modifiers::none());
        cx.run_until_parked();
        cx.update(|window, app| assert!(window.has_active_dialog(app)));
        cx.refresh().unwrap();
        let viewport = cx.update(|window, _| window.viewport_size());
        let dialog = cx.debug_bounds("dialog-0").unwrap();
        assert!((dialog.size.width - viewport.width * 0.9).abs() <= px(1.));
        let full = cx.debug_bounds("chat-image-full").unwrap();
        assert_eq!(full.size, gpui::size(px(2.), px(2.)));
        let close = cx.debug_bounds("chat-image-close").unwrap();
        assert_eq!(close.size, gpui::size(px(40.), px(32.)));
        assert!((close.origin.y - dialog.origin.y - px(6.)).abs() <= px(1.));
        assert!((dialog.right() - close.right() - px(9.)).abs() <= px(1.));

        cx.simulate_click(full.center(), Modifiers::none());
        cx.update(|window, app| assert!(window.has_active_dialog(app)));
        cx.simulate_click(dialog.center(), Modifiers::none());
        cx.update(|window, app| assert!(!window.has_active_dialog(app)));
        cx.refresh().unwrap();

        cx.simulate_click(thumbnail.center(), Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|window, app| assert!(window.has_active_dialog(app)));
        cx.simulate_keystrokes("enter");
        cx.update(|window, app| assert!(!window.has_active_dialog(app)));
        cx.refresh().unwrap();

        cx.simulate_click(thumbnail.center(), Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|window, app| assert!(window.has_active_dialog(app)));
        cx.simulate_keystrokes("escape");
        cx.update(|window, app| assert!(!window.has_active_dialog(app)));
        cx.refresh().unwrap();

        cx.update(|window, app| {
            let composer = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .read(app)
                .composer
                .as_ref()
                .unwrap();
            let remove = composer.attachment_focus[&draft.attachments[0].token].clone();
            window.focus(&remove, app);
        });
        cx.simulate_keystrokes("enter");
        cx.update(|window, app| {
            let composer = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .read(app)
                .composer
                .as_ref()
                .unwrap();
            assert!(composer.attach_focus.is_focused(window));
        });
        let draft = load_conversation_draft(&projects, &project, &id).unwrap();
        assert_eq!(draft.text, "Continue the draft");
        assert!(draft.attachments.is_empty());
    }

    /// Regression for the layout oscillation: a long single-paragraph
    /// draft (no explicit newline) soft-wraps in the single-row slot,
    /// stacks to two rows, reflows narrower there, and must not flip
    /// back on the next repaint. The pre-fix height check missed
    /// exactly-two-line wraps (`content_height` 40px at a 20px line
    /// height in this test font, and 39px at the nominal 19.5px),
    /// so the capsule flip-flopped between layouts on every repaint
    /// (cursor blink, mouse move, focus animation, typing).
    #[gpui::test]
    fn composer_soft_wrapped_long_draft_stays_two_rows_without_flip_flopping(
        cx: &mut TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let (_profile, _projects, _project, _library, cx, pane) = open_composer_fixture(cx);

        // ~215 characters, one paragraph: the exact reported case.
        let draft = "word ".repeat(43);
        assert_eq!(draft.len(), 215);
        assert!(!draft.contains('\n'));
        set_composer_draft(cx, &pane, &draft);

        // At least four consecutive repaints must all stay stacked;
        // assert after each single refresh so an alternating
        // layout cannot hide between observations.
        for pass in 0..4 {
            cx.refresh().unwrap();
            cx.run_until_parked();
            assert_composer_two_row(cx, &format!("long draft pass {pass}"));
        }
    }

    /// Dead-zone draft: wide enough to wrap to two visual lines in
    /// the single-row slot but narrow enough to fit one line at
    /// full two-row width. Deciding from the widened two-row height
    /// would exit two-row mode and wrap again next frame; the
    /// latched decision must stay stacked.
    #[gpui::test]
    fn composer_dead_zone_draft_stays_two_rows_without_oscillating(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let (_profile, _projects, _project, _library, cx, pane) = open_composer_fixture(cx);

        // In this window the capsule paints 550px wide, leaving
        // ~343px for text in single-row mode and ~506px in two-row
        // mode; 60 test-font characters shape to 468px, between the
        // two. No explicit newline, so only the soft-wrap path can
        // stack the composer.
        let draft = "word ".repeat(12);
        assert_eq!(draft.len(), 60);
        assert!(!draft.contains('\n'));
        set_composer_draft(cx, &pane, &draft);

        // Assert after each single refresh, as in the long-draft
        // regression test, so no alternating frame is skipped.
        for pass in 0..4 {
            cx.refresh().unwrap();
            cx.run_until_parked();
            assert_composer_two_row(cx, &format!("dead-zone draft pass {pass}"));
        }

        // Self-verify the dead zone: at two-row width the draft
        // must fit on a single visual line, which is exactly the
        // shape that oscillated when the widened height fed the
        // exit decision.
        let (content_height, line_height) = cx.update(|_, app| {
            let input = pane.read(app).composer.as_ref().unwrap().input.read(app);
            (
                input.content_height_f64(),
                input.line_height().expect("textarea must have laid out"),
            )
        });
        assert!(
            content_height <= f64::from(f32::from(line_height)) * 1.5,
            "dead-zone draft must fit one line at two-row width: content {content_height} line_height {line_height:?}"
        );

        // The probes feeding the budget must report the painted
        // geometry: the capsule probe fills the padding box inside
        // the 1px border, and the controls probe spans the picker,
        // the 6px gap, and the send button.
        let (capsule_w, controls_w) = cx.update(|_, app| {
            let composer = pane.read(app).composer.as_ref().unwrap();
            (composer.capsule_width.get(), composer.controls_width.get())
        });
        let capsule = cx.debug_bounds("chat-composer").unwrap();
        assert_eq!(
            capsule_w,
            Some(f32::from(capsule.size.width) - 2.),
            "capsule probe must report the width inside its border"
        );
        let picker_w = f32::from(cx.debug_bounds("model-picker-trigger").unwrap().size.width);
        let send_w = f32::from(cx.debug_bounds("send").unwrap().size.width);
        assert_eq!(
            controls_w,
            Some(picker_w + 6. + send_w),
            "controls probe must span picker, gap, and send button"
        );
    }

    /// The soft-wrap latch is not sticky forever: shortening the
    /// draft past the hysteresis deadband, or clearing it, returns
    /// the composer to its single row.
    #[gpui::test]
    fn composer_soft_wrap_latch_releases_on_shorten_and_clear(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let (_profile, _projects, _project, _library, cx, pane) = open_composer_fixture(cx);

        // Enter the latched two-row state first.
        let draft = "word ".repeat(12);
        set_composer_draft(cx, &pane, &draft);
        refresh_cycles(cx, 2);
        assert_composer_two_row(cx, "latched draft");

        // Shortening back to a short string releases the latch,
        // because it fits the single row with room to spare.
        set_composer_draft(cx, &pane, "short");
        refresh_cycles(cx, 2);
        assert_composer_single_row(cx, "shortened draft");

        // Re-entering and then clearing the draft also releases it.
        set_composer_draft(cx, &pane, &draft);
        refresh_cycles(cx, 2);
        assert_composer_two_row(cx, "re-latched draft");
        set_composer_draft(cx, &pane, "");
        refresh_cycles(cx, 2);
        assert_composer_single_row(cx, "cleared draft");
    }

    /// Regression for the stale-probe bug: the painted capsule
    /// width only reaches the next render, so without a deferred
    /// re-render on probe change a resize left the composer
    /// deciding from the previous frame's budget until some
    /// unrelated event repainted. Widening the window must settle
    /// the layout on its own — no extra edit, no manual refresh.
    #[gpui::test]
    fn composer_settles_to_single_row_after_widening_resize(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let (_profile, _projects, _project, _library, cx, pane) = open_composer_fixture(cx);

        // The dead-zone draft stacks two-row at the fixture width
        // (capsule paints 550px there; see the dead-zone test).
        let draft = "word ".repeat(12);
        set_composer_draft(cx, &pane, &draft);
        for pass in 0..2 {
            cx.refresh().unwrap();
            cx.run_until_parked();
            assert_composer_two_row(cx, &format!("before resize pass {pass}"));
        }
        let capsule_before = cx
            .update(|_, app| {
                pane.read(app)
                    .composer
                    .as_ref()
                    .unwrap()
                    .capsule_width
                    .get()
            })
            .expect("capsule probe must have painted");
        let capsule_bounds = cx.debug_bounds("chat-composer").unwrap();
        assert_eq!(
            capsule_before,
            f32::from(capsule_bounds.size.width) - 2.,
            "capsule probe must report the width inside its border"
        );

        // Widen the window: the split editor column (and with it
        // the capsule) grows, single-row budget now fits the
        // draft with the hysteresis deadband to spare.
        cx.simulate_resize(gpui::size(px(2200.), px(900.)));
        cx.run_until_parked();

        // No refresh or edit since the resize: the deferred probe
        // notification alone must have re-rendered and released
        // the latch into the single row.
        assert_composer_single_row(cx, "after widening resize");
        let capsule_after = cx
            .update(|_, app| {
                pane.read(app)
                    .composer
                    .as_ref()
                    .unwrap()
                    .capsule_width
                    .get()
            })
            .expect("capsule probe must have repainted");
        assert!(
            capsule_after > capsule_before + 100.,
            "capsule probe must report the widened width: before {capsule_before} after {capsule_after}"
        );
        let capsule_bounds = cx.debug_bounds("chat-composer").unwrap();
        assert_eq!(
            capsule_after,
            f32::from(capsule_bounds.size.width) - 2.,
            "capsule probe must report the widened width inside its border"
        );

        // And it stays settled, frame after frame.
        for pass in 0..3 {
            cx.refresh().unwrap();
            cx.run_until_parked();
            assert_composer_single_row(cx, &format!("after resize pass {pass}"));
        }
    }

    fn write_dropped_png(path: &std::path::Path) {
        let mut bytes = Cursor::new(Vec::new());
        image::RgbaImage::new(2, 2)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        std::fs::write(path, bytes.into_inner()).unwrap();
    }

    fn composer_attachment_names(cx: &TestAppContext, library: &Entity<Library>) -> Vec<String> {
        cx.update(|app| {
            library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .read(app)
                .composer
                .as_ref()
                .unwrap()
                .attachments
                .iter()
                .map(|attachment| attachment.name.clone())
                .collect()
        })
    }

    /// Drive the same Library handler the sheet's
    /// `on_drop::<ExternalPaths>` listener calls; the simulated
    /// OS-drag test below covers the listener wiring itself.
    #[gpui::test]
    fn dropped_valid_files_attach_in_docked_and_expanded_modes(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_project(project.clone(), window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let tex = profile.path().join("notes.tex");
        std::fs::write(&tex, "Draft notes").unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.attach_dropped_files(vec![tex.clone()], window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert_eq!(composer_attachment_names(&cx.cx, &library), ["notes.tex"]);
        assert!(cx.debug_bounds("chat-draft-fields").is_some());
        let id = ConversationId::default();
        let draft = load_conversation_draft(&projects, &project, &id).unwrap();
        assert_eq!(draft.attachments.len(), 1);
        assert_eq!(draft.attachments[0].name, "notes.tex");
        cx.update(|_, app| assert!(library.read(app).toasts.is_empty()));

        // Expanded (Clean Flush) mode: the editor is hidden and the
        // same drop path attaches into the same composer.
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                view.workspace_layout.panes.editor = false;
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        let png = profile.path().join("figure.png");
        write_dropped_png(&png);
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.attach_dropped_files(vec![png.clone()], window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert_eq!(
            composer_attachment_names(&cx.cx, &library),
            ["notes.tex", "figure.png"]
        );
        let draft = load_conversation_draft(&projects, &project, &id).unwrap();
        assert_eq!(draft.attachments.len(), 2);
        assert_eq!(draft.attachments[1].name, "figure.png");
    }

    #[gpui::test]
    fn dropped_unsupported_files_toast_and_mixed_batches_skip_rejects(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let dmg = profile.path().join("installer.dmg");
        std::fs::write(&dmg, b"disk image").unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.attach_dropped_files(vec![dmg.clone()], window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(composer_attachment_names(&cx.cx, &library).is_empty());
        cx.update(|_, app| {
            let toasts = &library.read(app).toasts;
            assert_eq!(toasts.len(), 1);
            assert!(toasts[0].error);
            assert!(
                toasts[0].message.contains("Unsupported file type (.dmg)"),
                "unexpected toast: {}",
                toasts[0].message
            );
        });

        // Mixed batch: the valid file attaches, the reject is one toast.
        cx.update(|_, app| {
            library.update(app, |view, _| view.toasts.clear());
        });
        let tex = profile.path().join("chapter.tex");
        std::fs::write(&tex, "Chapter").unwrap();
        let mp4 = profile.path().join("clip.mp4");
        std::fs::write(&mp4, b"movie").unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.attach_dropped_files(vec![tex.clone(), mp4.clone()], window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert_eq!(composer_attachment_names(&cx.cx, &library), ["chapter.tex"]);
        cx.update(|_, app| {
            let toasts = &library.read(app).toasts;
            assert_eq!(toasts.len(), 1);
            assert!(toasts[0].error);
            assert!(
                toasts[0]
                    .message
                    .contains("Skipped unsupported file: clip.mp4"),
                "unexpected toast: {}",
                toasts[0].message
            );
        });
    }

    #[gpui::test]
    fn simulated_os_drag_shows_preview_exit_clears_and_submit_attaches(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let tex = profile.path().join("simulated.tex");
        std::fs::write(&tex, "Simulated").unwrap();
        let center = cx.debug_bounds("conversation").unwrap().center();
        let entered = gpui::FileDropEvent::Entered {
            position: center,
            paths: gpui::ExternalPaths(vec![tex.clone()].into()),
        };
        cx.simulate_event(entered.clone());
        cx.refresh().unwrap();
        assert!(
            cx.debug_bounds("agent-drop-overlay").is_some(),
            "dragging over the sheet must show the drop overlay"
        );
        assert!(cx.debug_bounds("agent-drop-pill").is_some());

        cx.simulate_event(gpui::FileDropEvent::Exited);
        cx.refresh().unwrap();
        assert!(
            cx.debug_bounds("agent-drop-overlay").is_none(),
            "leaving the window must clear the preview"
        );
        assert!(composer_attachment_names(&cx.cx, &library).is_empty());

        cx.simulate_event(entered);
        cx.simulate_event(gpui::FileDropEvent::Submit { position: center });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert_eq!(
            composer_attachment_names(&cx.cx, &library),
            ["simulated.tex"]
        );
        assert!(cx.debug_bounds("agent-drop-overlay").is_none());
    }

    #[gpui::test]
    fn dropped_files_respect_the_attachment_limit(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let paths: Vec<_> = (0..MAX_ATTACHMENTS + 1)
            .map(|index| {
                let path = profile.path().join(format!("file{index}.tex"));
                std::fs::write(&path, "x").unwrap();
                path
            })
            .collect();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.attach_dropped_files(paths.clone(), window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert_eq!(
            composer_attachment_names(&cx.cx, &library).len(),
            MAX_ATTACHMENTS
        );
        cx.update(|_, app| {
            let toasts = &library.read(app).toasts;
            assert_eq!(toasts.len(), 1);
            assert!(toasts[0].error);
            assert!(
                toasts[0].message.contains("attachment limit"),
                "unexpected toast: {}",
                toasts[0].message
            );
        });
    }

    #[gpui::test]
    fn dialog_blocks_agent_preview_and_drop(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let tex = profile.path().join("modal.tex");
        std::fs::write(&tex, "Modal").unwrap();
        let center = cx.debug_bounds("conversation").unwrap().center();
        let entered = gpui::FileDropEvent::Entered {
            position: center,
            paths: gpui::ExternalPaths(vec![tex.clone()].into()),
        };
        cx.simulate_event(entered.clone());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("agent-drop-overlay").is_some());

        // A modal opening mid-drag clears the preview on render...
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_create_entry_dialog("", window, cx)
            });
        });
        cx.update(|window, app| assert!(window.has_active_dialog(app)));
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("agent-drop-overlay").is_none());

        // ...further drag moves under the modal stay suppressed...
        cx.simulate_event(entered);
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("agent-drop-overlay").is_none());

        // ...and releasing (or directly dropping) under it neither
        // attaches nor toasts.
        cx.simulate_event(gpui::FileDropEvent::Submit { position: center });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(composer_attachment_names(&cx.cx, &library).is_empty());
        cx.update(|window, app| {
            let pane = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .clone();
            pane.update(app, |pane, cx| {
                pane.drop_external_files(vec![tex.clone()], window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(composer_attachment_names(&cx.cx, &library).is_empty());
        cx.update(|_, app| assert!(library.read(app).toasts.is_empty()));
    }

    #[gpui::test]
    fn drop_without_composer_toasts_and_preview_says_not_ready(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let tex = profile.path().join("early.tex");
        std::fs::write(&tex, "Early").unwrap();
        let pane = cx.update(|_, app| {
            library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .clone()
        });
        pane.update(&mut cx.cx, |pane, cx| {
            pane.composer = None;
            let preview = pane.external_drop_preview_for(vec![tex.clone()], cx);
            assert!(!preview.valid);
            assert!(!preview.show_badge);
            assert_eq!(preview.label, "Chat isn’t ready for attachments");
            pane.load_task = Some(cx.background_executor().spawn(async {}));
            let loading = pane.external_drop_preview_for(vec![tex.clone()], cx);
            assert_eq!(loading.label, "Chat is still loading");
            pane.load_task = None;
        });

        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.attach_dropped_files(vec![tex.clone()], window, cx)
            });
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            let toasts = &library.read(app).toasts;
            assert_eq!(toasts.len(), 1);
            assert!(toasts[0].error);
            assert!(
                toasts[0]
                    .message
                    .contains("Wait for the chat to finish loading"),
                "unexpected toast: {}",
                toasts[0].message
            );
        });
    }

    #[gpui::test]
    fn agent_preview_labels_match_the_reason_and_badge_stays_at_limit(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let tex = profile.path().join("small.tex");
        std::fs::write(&tex, "Small").unwrap();
        let folder = profile.path().join("chapter");
        std::fs::create_dir(&folder).unwrap();
        let oversize = profile.path().join("huge.png");
        std::fs::File::create(&oversize)
            .unwrap()
            .set_len(21 * 1024 * 1024)
            .unwrap();
        let pane = cx.update(|_, app| {
            library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .clone()
        });
        pane.update(&mut cx.cx, |pane, cx| {
            let folder_preview = pane.external_drop_preview_for(vec![folder.clone()], cx);
            assert!(!folder_preview.valid && !folder_preview.show_badge);
            assert_eq!(folder_preview.label, "Folders can’t be attached");

            let oversize_preview = pane.external_drop_preview_for(vec![oversize.clone()], cx);
            assert!(!oversize_preview.valid && !oversize_preview.show_badge);
            assert_eq!(oversize_preview.label, "File exceeds 20 MiB limit");

            let composer = pane.composer.as_mut().unwrap();
            for index in 0..MAX_ATTACHMENTS {
                composer.attachments.push(Attachment {
                    token: format!("token{index}.tex"),
                    name: format!("file{index}.tex"),
                });
            }
            let limit_preview = pane.external_drop_preview_for(vec![tex.clone()], cx);
            assert!(!limit_preview.valid);
            assert_eq!(limit_preview.label, "Maximum attachments reached");
            assert_eq!(limit_preview.current, MAX_ATTACHMENTS);
            assert!(limit_preview.show_badge);
        });
    }

    #[gpui::test]
    fn dropped_multiple_unsupported_files_toast_plural_summary(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let paths: Vec<_> = ["a.dmg", "b.mp4", "c.zip"]
            .iter()
            .map(|name| {
                let path = profile.path().join(name);
                std::fs::write(&path, b"x").unwrap();
                path
            })
            .collect();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.attach_dropped_files(paths.clone(), window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(composer_attachment_names(&cx.cx, &library).is_empty());
        cx.update(|_, app| {
            let toasts = &library.read(app).toasts;
            assert_eq!(toasts.len(), 1);
            assert!(toasts[0].error);
            assert_eq!(
                toasts[0].message,
                "Couldn’t attach 3 unsupported files: a.dmg, b.mp4, and 1 more."
            );
        });
    }
}
