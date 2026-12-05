use crate::compositor::{Component, Context};
use helix_view::graphics::{Color, Margin, Modifier, Rect};
use helix_view::info::Info;
use ratatui::buffer::Buffer as RBuffer;
use ratatui::layout::Rect as RRect;
use ratatui::style::Modifier as RModifier;
use tui::buffer::Buffer as Surface;
use tui::text::Text;
use tui::widgets::{Block, Paragraph, Widget};

impl Component for Info {
    fn render(&mut self, viewport: Rect, surface: &mut Surface, cx: &mut Context) {
        let design = tui_design::Theme::load();
        let mut text_style = cx.editor.theme.get("ui.text.info");
        let mut popup_style = cx.editor.theme.get("ui.popup.info");
        // Transparent chrome: no solid background, the terminal's own shows through.
        if design.chrome.transparent {
            text_style = text_style.bg(Color::Reset);
            popup_style = popup_style.bg(Color::Reset);
        }

        // The popup sits in the centre of the viewport.
        // What is behind the popup is dimmed.
        super::dim::dim(surface, viewport);

        // A fixed size (the shared Quick Keys size), so the popup does not jump between levels.
        let width = tui_design::components::menu::WIDTH.min(viewport.width);
        let height = tui_design::components::menu::height(viewport.height);
        let area = viewport.intersection(Rect::new(
            viewport.width.saturating_sub(width) / 2,
            viewport.height.saturating_sub(height) / 2,
            width,
            height,
        ));
        surface.clear_with(area, popup_style);

        // The frame is the shared pane (rounded border, padded title, focused color),
        // drawn by `ui::Pane` like every other panel and copied onto the surface.
        if area.width >= 2 && area.height >= 2 {
            let theme = &design;
            let local = RRect::new(0, 0, area.width, area.height);
            let mut buf = RBuffer::empty(local);
            let title: &str = self.title.as_ref();
            let ui_cx = tui_design::Context::still(theme);
            tui_design::Pane::new().title(title).focused(true).draw(&ui_cx, local, &mut buf);
            let (w, h) = (area.width, area.height);
            for y in 0..h {
                for x in 0..w {
                    if x == 0 || y == 0 || x == w - 1 || y == h - 1 {
                        let src = &buf[(x, y)];
                        if let Some(dst) = surface.get_mut(area.x + x, area.y + y) {
                            dst.set_symbol(src.symbol());
                            dst.fg = super::pick::color(src.fg);
                            if src.modifier.contains(RModifier::BOLD) {
                                dst.modifier.insert(Modifier::BOLD);
                            }
                        }
                    }
                }
            }
        }

        let margin = Margin::horizontal(1);
        let inner = Block::bordered().inner(area).inner(margin);

        Paragraph::new(&Text::from(self.text.as_str()))
            .style(text_style)
            .render(inner, surface);
    }
}
