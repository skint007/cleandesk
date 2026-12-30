//! Colors and letters of the pages. They go with those of a session's bar.

use std::sync::Arc;

use eframe::egui::{
    Color32, Context, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Stroke, TextStyle, Theme,
    Ui, Visuals, vec2,
};

/// A little bolder than the rest. For names and headings.
const MEDIUM: &str = "medium";

/// As the font itself says.
pub(crate) const FONT_COPYRIGHT: &str =
    "Copyright 2011 Canonical Ltd. Licensed under the Ubuntu Font Licence 1.0";
pub(crate) const FONT_LICENCE: &str = include_str!("../fonts/LICENCE.txt");

pub(crate) struct Palette {
    pub background: Color32,
    /// Something that lies on the background.
    pub panel: Color32,
    /// Something that is sunk into it, such as a text field.
    pub well: Color32,
    pub line: Color32,
    pub text: Color32,
    pub dim: Color32,
    pub hover: Color32,
    /// What is selected.
    pub on: Color32,
    pub on_text: Color32,
    pub primary: Color32,
    pub primary_hover: Color32,
    pub link: Color32,
    pub online: Color32,
    pub warning: Color32,
    pub danger: Color32,
    button: Color32,
    button_hover: Color32,
    /// A switch that is off.
    pub off: Color32,
}

const fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

const DARK: Palette = Palette {
    background: rgb(0x15171b),
    panel: rgb(0x1b1e23),
    well: rgb(0x101215),
    line: rgb(0x30353d),
    text: rgb(0xe4e7eb),
    dim: rgb(0x969da7),
    hover: rgb(0x272b32),
    on: rgb(0x274364),
    on_text: rgb(0xcfe3ff),
    primary: rgb(0x1d62b8),
    primary_hover: rgb(0x2771cd),
    link: rgb(0x7db5ff),
    online: rgb(0x4cc372),
    warning: rgb(0xf2b84b),
    danger: rgb(0xf0958f),
    button: rgb(0x2a2f37),
    button_hover: rgb(0x363c46),
    off: rgb(0x3a3f48),
};

const LIGHT: Palette = Palette {
    background: rgb(0xf4f5f7),
    panel: rgb(0xffffff),
    well: rgb(0xe9ebef),
    line: rgb(0xd3d7dd),
    text: rgb(0x1b1e23),
    dim: rgb(0x5b636e),
    hover: rgb(0xeceff3),
    on: rgb(0xd7e6fa),
    on_text: rgb(0x123f78),
    primary: rgb(0x1d62b8),
    primary_hover: rgb(0x2771cd),
    link: rgb(0x1a5aaa),
    online: rgb(0x18873e),
    warning: rgb(0xa86a00),
    danger: rgb(0xa8322d),
    button: rgb(0xe6e9ed),
    button_hover: rgb(0xd9dde3),
    off: rgb(0xb9bfc8),
};

impl Palette {
    pub fn of(ui: &Ui) -> &'static Self {
        if ui.visuals().dark_mode { &DARK } else { &LIGHT }
    }

    fn visuals(&self, mut visuals: Visuals) -> Visuals {
        visuals.panel_fill = self.background;
        visuals.window_fill = self.panel;
        visuals.window_stroke = Stroke::new(1.0, self.line);
        visuals.window_corner_radius = CornerRadius::same(10);
        visuals.menu_corner_radius = CornerRadius::same(8);
        visuals.extreme_bg_color = self.well;
        visuals.weak_text_color = Some(self.dim);
        visuals.hyperlink_color = self.link;
        visuals.warn_fg_color = self.warning;
        visuals.error_fg_color = self.danger;
        visuals.selection.bg_fill = self.on;
        visuals.selection.stroke = Stroke::new(1.0, self.on_text);
        let widgets = &mut visuals.widgets;
        for (widget, fill) in [
            (&mut widgets.inactive, self.button),
            (&mut widgets.hovered, self.button_hover),
            (&mut widgets.active, self.button_hover),
            (&mut widgets.open, self.button_hover),
        ] {
            // The first is for the box of a checkbox, which would be hard to see otherwise.
            (widget.bg_fill, widget.weak_bg_fill) = (self.off, fill);
            widget.bg_stroke = Stroke::NONE;
            widget.fg_stroke = Stroke::new(1.0, self.text);
            widget.corner_radius = CornerRadius::same(6);
            widget.expansion = 0.0;
        }
        // Also says which one has the focus.
        widgets.active.bg_stroke = Stroke::new(1.0, self.link);
        widgets.noninteractive.fg_stroke = Stroke::new(1.0, self.text);
        widgets.noninteractive.bg_stroke = Stroke::new(1.0, self.line);
        visuals
    }
}

pub(crate) fn medium(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(MEDIUM.into()))
}

pub(crate) fn apply(ctx: &Context) {
    let mut fonts = FontDefinitions::default();
    let medium_font = FontData::from_static(include_bytes!("../fonts/Ubuntu-Medium.ttf"));
    fonts.font_data.insert(MEDIUM.into(), Arc::new(medium_font));
    // The others have the characters that this one lacks.
    let mut family = vec![MEDIUM.to_owned()];
    family.extend(fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default());
    fonts.families.insert(FontFamily::Name(MEDIUM.into()), family);
    ctx.set_fonts(fonts);

    for (theme, palette, visuals) in
        [(Theme::Dark, &DARK, Visuals::dark()), (Theme::Light, &LIGHT, Visuals::light())]
    {
        ctx.set_visuals_of(theme, palette.visuals(visuals));
    }
    ctx.all_styles_mut(|style| {
        style.spacing.button_padding = vec2(12.0, 6.0);
        style.spacing.item_spacing = vec2(8.0, 8.0);
        style.spacing.interact_size.y = 30.0;
        // Icons are explained this way.
        style.interaction.tooltip_delay = 0.15;
        style.text_styles.insert(TextStyle::Body, FontId::proportional(14.0));
        style.text_styles.insert(TextStyle::Button, FontId::proportional(14.0));
        style.text_styles.insert(TextStyle::Small, FontId::proportional(13.0));
        style.text_styles.insert(TextStyle::Heading, medium(20.0));
    });
}
