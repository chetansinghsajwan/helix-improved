//! The git panel: the shared `git-panel` (tuikit/crates/git-panel) as a
//! popup, like the pickers. Same bridge as `pick.rs`: helix keys are converted
//! for the panel, which draws into a ratatui buffer that is copied onto the
//! helix surface; colors, sizes and borders come from the shared `ui` tokens.

use super::pick::{copy, to_crossterm};
use crate::compositor::{Component, Context, Event, EventResult};
use helix_view::graphics::{CursorKind, Rect};
use ratatui::buffer::Buffer as RBuffer;
use ratatui::layout::Rect as RRect;
use std::path::Path;
use tui::buffer::Buffer as Surface;

pub struct GitPanelComponent {
    panel: git_panel::Panel,
    theme: tui_design::Theme,
    help: Option<tui_design::components::help::Help>,
}

impl GitPanelComponent {
    /// The panel for the repository containing `path`; `None` if there is none.
    pub fn new(path: &Path) -> Option<Self> {
        Some(GitPanelComponent { panel: git_panel::Panel::new(path)?, theme: tui_design::Theme::load(), help: None })
    }
}

impl Component for GitPanelComponent {
    fn dims_background(&self) -> bool {
        true
    }

    fn handle_event(&mut self, event: &Event, _cx: &mut Context) -> EventResult {
        let Event::Key(key) = event else {
            return EventResult::Ignored(None);
        };
        let Some(ev) = to_crossterm(key) else {
            return EventResult::Consumed(None);
        };
        if let Some(help) = &mut self.help {
            if !help.key(&ev) {
                self.help = None;
            }
            return EventResult::Consumed(None);
        }
        match self.panel.handle_event(&ratatui::crossterm::event::Event::Key(ev)) {
            git_panel::Outcome::Help => {
                self.help = Some(tui_design::components::help::Help::default());
                EventResult::Consumed(None)
            }
            git_panel::Outcome::None | git_panel::Outcome::Changed | git_panel::Outcome::Palette | git_panel::Outcome::Command(_) => EventResult::Consumed(None),
            git_panel::Outcome::Close => EventResult::Consumed(Some(Box::new(|compositor, _| {
                compositor.pop();
            }))),
            git_panel::Outcome::Open(path) => EventResult::Consumed(Some(Box::new(move |compositor, cx| {
                compositor.pop();
                if let Err(e) = cx.editor.open(&path, helix_view::editor::Action::Replace) {
                    cx.editor.set_error(format!("Failed to open {}: {e}", path.display()));
                }
            }))),
        }
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, _cx: &mut Context) {
        // A popup over the editor, sized by the shared `popup_percent` token.
        let full = RRect::new(area.x, area.y, area.width, area.height);
        let p = tui_design::components::popup::Popup::room(&tui_design::Context::still(&self.theme), full);
        let popup = Rect::new(p.x, p.y, p.width, p.height);
        let r = RRect::new(0, 0, popup.width, popup.height);
        let mut buf = RBuffer::empty(r);
        self.panel.render(r, &mut buf, &tui_design::Context::still(&self.theme));
        if let Some(help) = &mut self.help {
            help.render(r, &mut buf, &tui_design::Context::still(&self.theme), "Keys", &self.panel.keys_rows());
        }
        copy(&buf, popup, surface);
    }

    fn cursor(&self, _area: Rect, _editor: &helix_view::Editor) -> (Option<helix_core::Position>, CursorKind) {
        (None, CursorKind::Hidden)
    }
}
