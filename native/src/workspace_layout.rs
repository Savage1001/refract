use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
};

const COMPACT_WIDTH: f32 = 1200.;
const MIN_EDITOR_WIDTH: f32 = 300.;
const PDF_CLEARANCE: f32 = 292.;
pub const WORKSPACE_HEADER_HEIGHT: f32 = 42.;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pane {
    Agent,
    Editor,
    Preview,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Divider {
    Sidebar,
    Editor,
    Chat,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct PaneVisibility {
    pub agent: bool,
    pub editor: bool,
    pub preview: bool,
}

impl Default for PaneVisibility {
    fn default() -> Self {
        Self {
            agent: true,
            editor: true,
            preview: true,
        }
    }
}

impl PaneVisibility {
    fn set(&mut self, pane: Pane, visible: bool) {
        match pane {
            Pane::Agent => self.agent = visible,
            Pane::Editor => self.editor = visible,
            Pane::Preview => self.preview = visible,
        }
    }

    pub fn contains(self, pane: Pane) -> bool {
        match pane {
            Pane::Agent => self.agent,
            Pane::Editor => self.editor,
            Pane::Preview => self.preview,
        }
    }

    fn restore_editor_if_empty(&mut self) {
        if !self.agent && !self.editor && !self.preview {
            self.editor = true;
        }
    }

    pub fn read(path: &Path) -> Self {
        PaneSettings::read(path).panes
    }

    pub fn save(self, path: &Path) -> io::Result<()> {
        PaneSettings {
            panes: self,
            compact_preview: false,
        }
        .save(path)
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct PaneSettings {
    #[serde(flatten)]
    pub panes: PaneVisibility,
    compact_preview: bool,
}

impl PaneSettings {
    pub fn read(path: &Path) -> Self {
        let mut settings: Self = File::open(path)
            .ok()
            .and_then(|file| serde_json::from_reader(file.take(1024)).ok())
            .unwrap_or_default();
        settings.panes.restore_editor_if_empty();
        settings
    }

    pub fn save(self, path: &Path) -> io::Result<()> {
        // Pane settings are non-critical UI preferences: atomic
        // temp-file + persist rename, without `fsync`.
        let root = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(root)?;
        let mut stage = tempfile::NamedTempFile::new_in(root)?;
        serde_json::to_writer(stage.as_file_mut(), &self)?;
        stage.as_file_mut().flush()?;
        stage.persist(path).map(|_| ()).map_err(|error| error.error)
    }
}

#[derive(Default)]
pub struct WorkspaceLayout {
    pub panes: PaneVisibility,
    pub sidebar_collapsed: bool,
    compact_preview: bool,
    sidebar_width: Option<f32>,
    editor_width: Option<f32>,
    chat_height: Option<f32>,
}

impl WorkspaceLayout {
    pub fn new(panes: PaneVisibility) -> Self {
        Self {
            panes,
            ..Self::default()
        }
    }

    pub fn from_settings(settings: PaneSettings) -> Self {
        Self {
            panes: settings.panes,
            compact_preview: settings.compact_preview,
            ..Self::default()
        }
    }

    pub fn settings(&self) -> PaneSettings {
        PaneSettings {
            panes: self.panes,
            compact_preview: self.compact_preview,
        }
    }

    pub fn compact(width: f32) -> bool {
        width <= COMPACT_WIDTH
    }

    pub fn visible(&self, width: f32) -> PaneVisibility {
        if !Self::compact(width) {
            self.panes
        } else if self.compact_preview {
            PaneVisibility {
                agent: false,
                editor: false,
                preview: true,
            }
        } else {
            PaneVisibility {
                preview: self.panes.preview && !self.panes.editor && !self.panes.agent,
                ..self.panes
            }
        }
    }

    pub fn toggle(&mut self, pane: Pane, width: f32, displayed: PaneVisibility) {
        if Self::compact(width)
            && (self.compact_preview
                || (pane == Pane::Preview && (self.panes.editor || self.panes.agent)))
        {
            self.compact_preview = pane == Pane::Preview && !displayed.preview;
            if pane != Pane::Preview {
                self.panes.set(pane, true);
            }
        } else {
            self.panes.set(pane, !displayed.contains(pane));
            self.panes.restore_editor_if_empty();
        }
    }

    pub fn reveal(&mut self, pane: Pane, width: f32) {
        match pane {
            Pane::Preview if Self::compact(width) => self.compact_preview = true,
            Pane::Preview => self.panes.preview = true,
            Pane::Agent | Pane::Editor => {
                self.compact_preview = false;
                self.panes.set(pane, true);
            }
        }
    }

    pub fn expand_chat(&mut self, expanded: bool) {
        self.panes.agent = true;
        self.panes.editor = !expanded;
    }

    pub fn sidebar_width(&self, viewport: f32) -> f32 {
        if self.sidebar_collapsed {
            return 56.;
        }
        self.expanded_sidebar_width(viewport)
    }

    pub fn expanded_sidebar_width(&self, viewport: f32) -> f32 {
        let default = if viewport <= 800. {
            180.
        } else if Self::compact(viewport) {
            210.
        } else {
            232.
        };
        // The 150px sidebar minimum must not exceed the viewport itself
        // on very narrow windows.
        let minimum = 150f32.min(viewport.max(0.));
        let maximum = (viewport * 0.4).floor().max(minimum);
        self.sidebar_width
            .unwrap_or(default)
            .clamp(minimum, maximum)
    }

    pub fn editor_width(&self, viewport: f32) -> f32 {
        self.editor_width_at_sidebar(viewport, self.sidebar_width(viewport))
    }

    pub fn editor_width_at_sidebar(&self, viewport: f32, sidebar_width: f32) -> f32 {
        let width = viewport - sidebar_width;
        // The 300px editor minimum must not exceed the width left by
        // the sidebar, or the editor (and its resize divider) is pushed
        // off-screen on narrow windows.
        let minimum = MIN_EDITOR_WIDTH.min(width.max(0.));
        self.editor_width
            .unwrap_or(width * 0.5)
            .clamp(minimum, (width - PDF_CLEARANCE).max(minimum))
    }

    pub fn chat_height(&self, width: f32, height: f32, has_messages: bool) -> f32 {
        let minimum = chat_min_height(height);
        let fraction = if Self::compact(width) { 0.55 } else { 0.65 };
        let maximum = (height * fraction).max(minimum);
        let default = if has_messages {
            380.
        } else if height <= 720. {
            235.
        } else if Self::compact(width) {
            260.
        } else {
            280.
        };
        self.chat_height.unwrap_or(default).clamp(minimum, maximum)
    }

    pub fn resize(&mut self, divider: Divider, length: f32, viewport: f32) {
        match divider {
            Divider::Sidebar => {
                // Match the read-side clamps in
                // `expanded_sidebar_width` so a drag at a tiny viewport
                // cannot store a width the next read must override.
                let minimum = 150f32.min(viewport.max(0.));
                let maximum = (viewport * 0.4).floor().max(minimum);
                self.sidebar_width = Some(length.clamp(minimum, maximum));
            }
            Divider::Editor => {
                let available = viewport - self.sidebar_width(viewport);
                let minimum = MIN_EDITOR_WIDTH.min(available.max(0.));
                let maximum = (available - PDF_CLEARANCE).max(minimum);
                self.editor_width = Some(length.clamp(minimum, maximum));
            }
            Divider::Chat => {
                let minimum = chat_min_height(viewport);
                let maximum = (viewport - 100.).max(minimum);
                self.chat_height = Some(length.clamp(minimum, maximum));
            }
        }
    }
}

fn chat_min_height(viewport_height: f32) -> f32 {
    let minimum: f32 = if viewport_height <= 720. { 190. } else { 220. };
    // On short windows the minimum must leave room for the editor
    // above the chat: at least the 100px reserve `resize` applies at
    // its maximum, and never more than the viewport itself.
    minimum.min((viewport_height - 100.).max(0.))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_wide_workspaces_and_clamps_both_dividers() {
        let mut layout = WorkspaceLayout::default();
        assert_eq!(layout.sidebar_width(1440.), 232.);
        assert_eq!(layout.editor_width(1440.), 604.);
        layout.resize(Divider::Sidebar, 900., 1440.);
        assert_eq!(layout.sidebar_width(1440.), 576.);
        layout.resize(Divider::Editor, 850., 1440.);
        assert_eq!(layout.editor_width(1440.), 572.);
        layout.resize(Divider::Editor, 1., 1440.);
        assert_eq!(layout.editor_width(1440.), 300.);
        layout.sidebar_collapsed = true;
        assert_eq!(layout.sidebar_width(1440.), 56.);
    }

    #[test]
    fn chat_height_matches_desktop_and_compact_breakpoints_until_resized() {
        let mut layout = WorkspaceLayout::default();
        assert_eq!(layout.chat_height(1440., 900., false), 280.);
        assert_eq!(layout.chat_height(1200., 900., false), 260.);
        assert_eq!(layout.chat_height(900., 650., false), 235.);
        assert_eq!(layout.chat_height(1440., 900., true), 380.);
        assert!((layout.chat_height(900., 650., true) - 357.5).abs() < 0.001);
        layout.resize(Divider::Chat, 440., 900.);
        assert_eq!(layout.chat_height(1440., 900., true), 440.);
        assert!((layout.chat_height(900., 650., true) - 357.5).abs() < 0.001);
        layout.resize(Divider::Chat, 40., 650.);
        assert_eq!(layout.chat_height(900., 650., false), 190.);
        layout.resize(Divider::Chat, 10000., 1000.);
        assert_eq!(layout.chat_height(1440., 2000., true), 900.);
    }

    #[test]
    fn compact_preview_switches_without_overwriting_the_desktop_choices() {
        let mut layout = WorkspaceLayout::default();
        let editor = PaneVisibility {
            agent: true,
            editor: true,
            preview: false,
        };
        let preview = PaneVisibility {
            agent: false,
            editor: false,
            preview: true,
        };
        assert_eq!(layout.visible(1200.), editor);
        layout.toggle(Pane::Preview, 1200., editor);
        assert_eq!(layout.visible(1200.), preview);
        assert_eq!(layout.visible(1201.), PaneVisibility::default());
        layout.toggle(Pane::Preview, 1200., preview);
        assert_eq!(layout.visible(1200.), editor);
        layout.toggle(Pane::Preview, 1440., PaneVisibility::default());
        layout.toggle(Pane::Agent, 1440., editor);
        layout.toggle(Pane::Editor, 1440., layout.visible(1440.));
        let editor = PaneVisibility {
            agent: false,
            ..editor
        };
        assert_eq!(layout.visible(1440.), editor);
        layout.reveal(Pane::Preview, 900.);
        layout.reveal(Pane::Editor, 900.);
        assert_eq!(layout.visible(900.), editor);
        assert_eq!(layout.panes, editor);
    }

    #[test]
    fn agent_pane_preserves_legacy_preferences_and_returns_from_compact_preview() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("workspace.json");
        fs::write(&settings, br#"{"editor":true,"preview":true}"#).unwrap();
        let mut layout = WorkspaceLayout::new(PaneVisibility::read(&settings));
        assert!(layout.panes.agent);
        layout.expand_chat(true);
        assert!(!layout.visible(1000.).editor);
        assert!(layout.visible(1000.).agent);
        assert!(!layout.visible(1000.).preview);
        layout.reveal(Pane::Preview, 1000.);
        assert!(!layout.visible(1000.).agent);
        layout.toggle(Pane::Agent, 1000., layout.visible(1000.));
        assert!(layout.visible(1000.).agent);
        assert!(!layout.visible(1000.).editor);
        layout.panes.save(&settings).unwrap();
        assert_eq!(PaneVisibility::read(&settings), layout.panes);
    }

    #[test]
    fn project_settings_preserve_compact_preview_and_desktop_panes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        fs::write(&path, br#"{"editor":true,"preview":false}"#).unwrap();
        let mut layout = WorkspaceLayout::from_settings(PaneSettings::read(&path));
        assert!(layout.panes.agent);
        assert!(!layout.panes.preview);
        layout.reveal(Pane::Preview, 900.);
        layout.settings().save(&path).unwrap();
        let restored = WorkspaceLayout::from_settings(PaneSettings::read(&path));
        assert!(restored.visible(900.).preview);
        assert_eq!(restored.visible(1440.), layout.panes);
    }

    #[test]
    fn small_viewports_keep_minimum_panes_inside_the_window() {
        // The sidebar minimum is capped at the viewport width itself.
        let mut layout = WorkspaceLayout::default();
        assert_eq!(layout.sidebar_width(120.), 120.);
        layout.resize(Divider::Sidebar, 900., 120.);
        assert_eq!(layout.sidebar_width(120.), 120.);

        // The editor minimum is capped at the width the sidebar leaves.
        let layout = WorkspaceLayout::default();
        assert_eq!(layout.editor_width_at_sidebar(400., 300.), 100.);
        let mut layout = WorkspaceLayout::default();
        layout.resize(Divider::Editor, 10000., 400.);
        assert_eq!(layout.editor_width(400.), 240.);

        // The chat minimum leaves at least 100px for the editor, even
        // on windows far shorter than the usual breakpoints.
        let mut layout = WorkspaceLayout::default();
        assert_eq!(layout.chat_height(900., 250., false), 150.);
        assert_eq!(layout.chat_height(900., 250., true), 150.);
        layout.resize(Divider::Chat, 10000., 250.);
        assert_eq!(layout.chat_height(900., 250., true), 150.);
        assert!((layout.chat_height(900., 90., false) - 49.5).abs() < 0.001);
    }
}
