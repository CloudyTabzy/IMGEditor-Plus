use crate::archive::{ExportStatus, SortColumn};
use crate::sort::SortDirection;
use iced::widget::{
    Column, Container, Float, Row, Scrollable, Space, button, canvas, checkbox, column, container,
    image, mouse_area, opaque, pane_grid, pick_list, progress_bar, responsive, row, stack,
    text_input, tooltip,
};
use iced::{Alignment, Border, Color, Element, Length, Rectangle, Vector};

use crate::i18n::t;
use crate::inspector::animation::ClipId;
use crate::inspector::scene3d::camera::BaseOrientation;
use crate::inspector::scene3d::pipeline::RenderFlags;
use crate::parser::{DuplicatePolicy, EntryInspection, ImgVersion};
use crate::ui::app::{
    App, EntryAction, InspectorTab, Message, Pane, RippleTarget, TextureSnapshot,
    is_animation_group_name, renderable_model_kind,
};
use crate::ui::design::Design;
use crate::ui::fonts;
use crate::ui::icons;
use crate::ui::interaction;
use crate::ui::loading_indicator::LoadingSpinner;
use crate::ui::viewer3d_widget::SceneOriginMode;
use crate::ui::widgets as w;

static LOGO_HANDLE: std::sync::LazyLock<image::Handle> = std::sync::LazyLock::new(|| {
    image::Handle::from_bytes(include_bytes!("../../asset/logo/IMGEditorLogo.png").to_vec())
});

fn logo_element() -> Element<'static, Message> {
    container(
        image(LOGO_HANDLE.clone())
            .width(Length::Fixed(96.0))
            .height(Length::Fixed(96.0))
            .content_fit(iced::ContentFit::Contain),
    )
    .width(Length::Shrink)
    .align_x(Alignment::Center)
    .into()
}

/// Height (px) of a single entry row. Must stay in sync with the `height(Length::Fixed(ROW_HEIGHT))`
/// applied in `build_entry_row`; virtualization math depends on it.
pub(crate) const ROW_HEIGHT: f32 = 32.0;
/// Maximum accent travel used by the selected-row pulse.
/// Peak colour travel of the selected-row pulse. Raised so the pulse
/// reads clearly against the resting selection tint.
const SELECTION_PULSE_BACKGROUND_MAX: f32 = 0.62;
/// Keep the success tint visible without moving a dark-theme status label into
/// the low-contrast middle of a light green background.
const TOAST_BACKGROUND_MAX: f32 = 0.35;
/// Height (px) of the fixed column-header row.
const HEADER_HEIGHT: f32 = 32.0;
/// Number of rows to keep rendered above and below the scroll viewport. 10 rows ≈ 320 px of
/// over-render — negligible cost, eliminates any chance of a blank band at the edges.
const OVERSCAN_ROWS: i32 = 10;
/// Keep the table scrollbar away from the pane-grid resize hit region. With
/// an 8 px resize leeway, the hit region reaches 4 px into the table pane;
/// this inset leaves a 2 px pointer-safe gap.
const ENTRY_TABLE_SCROLLBAR_INSET: f32 = 6.0;
const PANE_SPLIT_RESIZE_LEEWAY: f32 = 8.0;
/// Keep texture slot labels on one line, including the selected marker and
/// three-digit indices. Every slot in a strip uses the same cell width so
/// labels never shift when the index crosses 10, 100, or another digit
/// boundary.
const TEXTURE_SLOT_WIDTH: f32 = 54.0;
const TEXTURE_SLOT_HEIGHT: f32 = 30.0;
const TEXTURE_SLOT_RAIL_HEIGHT: f32 = 38.0;

/// Playback speed presets offered by the animation dock.
const SPEED_CHOICES: [f64; 6] = [0.25, 0.5, 1.0, 1.5, 2.0, 4.0];

fn speed_label(speed: f64) -> String {
    let rendered = format!("{speed}");
    format!("{rendered}×")
}

fn speed_from_label(label: &str) -> f64 {
    label
        .trim_end_matches('×')
        .trim()
        .parse::<f64>()
        .map(|speed| speed.clamp(0.05, 8.0))
        .unwrap_or(1.0)
}

/// Session snapshot read once per frame for the animation dock.
struct DockData {
    clips: Vec<(ClipId, String)>,
    current: Option<String>,
    capability: String,
    playable: bool,
    playing: bool,
    speed: f64,
    loop_repeat: bool,
    in_place: bool,
    follow_root: bool,
    show_skeleton: bool,
    show_motion_path: bool,
    crossfade: bool,
    ground_clip: bool,
    shown: f64,
    duration: f64,
    frame: u64,
    total_frames: u64,
    step_rate: f64,
    rate_from_source: bool,
    last_marker: Option<String>,
}

/// The original editor enabled ImGui's alternating table rows. Use the
/// design surface rather than a hard-coded color so the separation remains
/// restrained in both light and dark themes.
fn alternate_entry_row_background(design: &Design) -> Color {
    let base = design.page();
    let contrast = if design.is_dark {
        design.surface_subtle()
    } else {
        design.border()
    };
    let strength = if design.is_dark { 0.25 } else { 0.55 };

    iced::theme::palette::mix(base, contrast, strength)
}

impl App {
    pub(crate) fn build_entry_table(&self) -> Element<'_, Message> {
        let Some(archive_index) = self.editor.selected_archive() else {
            return Space::new().width(Length::Fill).height(Length::Fill).into();
        };
        let Some(archive) = self.editor.archives().get(archive_index) else {
            return Space::new().width(Length::Fill).height(Length::Fill).into();
        };

        let design = self.design();

        let name_label = sort_label(
            &t::table_name(),
            archive.sort.column == SortColumn::Name,
            archive.sort.direction,
        );
        let type_label = archive.sort.type_header_label.clone();
        let size_label = sort_label(
            &t::table_size(),
            archive.sort.column == SortColumn::Size,
            archive.sort.direction,
        );

        let headers = row![
            container(w::styled_tooltip(
                button(fonts::header(name_label))
                    .on_press(Message::SortBy(SortColumn::Name))
                    .width(Length::Fill)
                    .style(button::text),
                fonts::caption(sort_tooltip_text(
                    SortColumn::Name,
                    archive.sort.column == SortColumn::Name,
                    archive.sort.direction,
                    archive.primary_type_label(),
                )),
                tooltip::Position::Bottom,
            ))
            .width(Length::FillPortion(6)),
            container(w::styled_tooltip(
                button(fonts::header(type_label))
                    .on_press(Message::SortBy(SortColumn::Type))
                    .width(Length::Fill)
                    .style(button::text),
                fonts::caption(sort_tooltip_text(
                    SortColumn::Type,
                    archive.sort.column == SortColumn::Type,
                    archive.sort.direction,
                    archive.primary_type_label(),
                )),
                tooltip::Position::Bottom,
            ))
            .width(Length::FillPortion(2)),
            container(w::styled_tooltip(
                button(fonts::header(size_label))
                    .on_press(Message::SortBy(SortColumn::Size))
                    .width(Length::Fill)
                    .style(button::text),
                fonts::caption(sort_tooltip_text(
                    SortColumn::Size,
                    archive.sort.column == SortColumn::Size,
                    archive.sort.direction,
                    archive.primary_type_label(),
                )),
                tooltip::Position::Bottom,
            ))
            .width(Length::FillPortion(2)),
        ]
        .spacing(8)
        .padding(6)
        .height(Length::Fixed(HEADER_HEIGHT));

        let header_bg = design.surface();
        let headers = Container::new(headers).width(Length::Fill).style(move |_| {
            iced::widget::container::Style {
                background: Some(iced::Background::Color(header_bg)),
                ..Default::default()
            }
        });

        if archive.selected_indices.is_empty() {
            return column![headers, w::hairline(design.divider()), empty_state()]
                .width(Length::Fill)
                .height(Length::Fill)
                .into();
        }

        let total = archive.selected_indices.len();
        let total_height = total as f32 * ROW_HEIGHT;
        let scroll_y = self.scroll_y.max(0.0);

        // Compatibility verdicts by entry index, rebuilt each frame as a
        // dense table so the row styling below is an indexed read, not a
        // hash probe. Skipped entirely when highlighting is off.
        let compat_verdicts: Vec<Option<crate::compat::games::Verdict>> =
            if self.compat_highlight_enabled {
                let mut worst = vec![None; archive.entries.len()];
                if let Some(report) = archive.compat_report.as_ref() {
                    for verdict in &report.entry_verdicts {
                        if verdict.entry_index < worst.len() {
                            worst[verdict.entry_index] = Some(verdict.worst);
                        }
                    }
                }
                worst
            } else {
                Vec::new()
            };

        // Window of visible rows, with an overscan to cover any tall viewport.
        let raw_first = ((scroll_y / ROW_HEIGHT) as i32) - OVERSCAN_ROWS;
        let last_inclusive = ((scroll_y / ROW_HEIGHT) as i32) + 64;
        let mut first = raw_first.max(0) as usize;
        let mut last = (last_inclusive as usize + 1).min(total);

        // Always render the renaming row so its text_input never disappears.
        if let Some(rename_row) = renaming_display_row(archive) {
            if rename_row < first {
                first = rename_row;
            } else if rename_row >= last {
                last = (rename_row + 1).min(total);
            }
        }

        let top_pad_rows = first;
        let bottom_pad_rows = total - last;
        let top_pad_height = top_pad_rows as f32 * ROW_HEIGHT;
        let bottom_pad_height = bottom_pad_rows as f32 * ROW_HEIGHT;

        let content = responsive(move |size| {
            let name_width = name_column_text_width(size.width);
            let mut content = Column::new().spacing(0).width(Length::Fill);
            if top_pad_rows > 0 {
                content = content.push(Space::new().height(Length::Fixed(top_pad_height)));
            }
            for display_row in first..last {
                let Some(entry_index) = archive.selected_indices.get(display_row).copied() else {
                    continue;
                };
                let Some(entry) = archive.entries.get(entry_index) else {
                    continue;
                };
                content = content.push(self.build_entry_row(
                    archive_index,
                    entry_index,
                    display_row,
                    entry,
                    compat_verdicts.get(entry_index).copied().flatten(),
                    name_width,
                ));
            }
            if bottom_pad_rows > 0 {
                content = content.push(Space::new().height(Length::Fixed(bottom_pad_height)));
            }
            content.height(Length::Fixed(total_height)).into()
        });

        let scrollable = Scrollable::new(content)
            .id(iced::widget::Id::new("entry_table"))
            .height(Length::Fill)
            .auto_scroll(self.context_menu.is_none())
            .direction(iced::widget::scrollable::Direction::Vertical(
                iced::widget::scrollable::Scrollbar::new().scroller_width(16.0),
            ))
            .style(entry_table_scrollbar_style)
            .on_scroll(|viewport| Message::ScrollOffsetChanged {
                y: viewport.absolute_offset().y,
                max_y: (viewport.content_bounds().height - viewport.bounds().height).max(0.0),
                viewport_height: viewport.bounds().height,
            });

        // Context menu overlay sits above the scrollable but below the rest of
        // the UI. It is anchored to the right-clicked row's position within
        // the table pane (so we don't need the absolute cursor coordinates,
        // which Iced 0.14's MouseArea doesn't expose).
        let mut layers: Vec<Element<'_, Message>> = Vec::new();
        layers.push(scrollable.into());

        if let Some((entry_index, display_row)) = self.context_menu
            && let Some(overlay) = build_context_menu(
                archive,
                entry_index,
                display_row,
                scroll_y,
                design.divider(),
            )
        {
            layers.push(overlay);
        }

        // Keep this wrapper and its base Scrollable present regardless of
        // autoscroll state. Iced retains Scrollable offsets by widget-tree
        // position, so inserting a different root on MMB would reset it.
        // The pane-grid divider's resize leeway overlaps the outer edge of a
        // child pane. Insetting the whole table surface leaves a real gap
        // between that hit region and the scrollbar, so a scrollbar drag can
        // never start a pane resize.
        let table_body = container(
            mouse_area(stack(layers).width(Length::Fill).height(Length::Fill))
                .on_enter(Message::EntryTableHoverChanged(true))
                .on_exit(Message::EntryTableHoverChanged(false)),
        )
        .padding(iced::Padding {
            right: ENTRY_TABLE_SCROLLBAR_INSET,
            ..Default::default()
        })
        .width(Length::Fill)
        .height(Length::Fill);

        column![headers, w::hairline(design.divider()), table_body]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    /// Size cell for an entry row. Entries living in the archive derive
    /// their size from the on-disk sector count; entries carrying patched
    /// or generated bytes (imports produced by the converter, replace and
    /// normalize overrides) show the real byte size instead of a stale
    /// sector count.
    fn entry_size_label(entry: &crate::archive::EntryInfo) -> String {
        if let Some(bytes) = &entry.override_bytes {
            return crate::ui::app::format_byte_count(bytes.len() as u64);
        }
        t::table_size_kb(entry.sector * 2)
    }

    fn build_entry_row<'a>(
        &'a self,
        archive_index: usize,
        entry_index: usize,
        display_row: usize,
        entry: &'a crate::archive::EntryInfo,
        compat_verdict: Option<crate::compat::games::Verdict>,
        name_width: f32,
    ) -> Element<'a, Message> {
        use std::borrow::Cow;

        let row_interactive = !self.autoscroll;
        let is_renaming = entry.rename && row_interactive;
        let is_selected = entry.selected;
        // Use the visible-row position so filtering and sorting preserve a
        // stable zebra pattern instead of making stripes appear to jump.
        let design = self.design();
        let alternate_background =
            (display_row % 2 == 1).then(|| alternate_entry_row_background(&design));
        let literal_types = self.config.literal_file_types;

        // Render display strings on demand for the visible row only. Pre-caching
        // these for every filtered entry caused thousands of allocations each
        // time the filter or selection changed.
        //
        // No cursor glyph prefix: the "▶ " marker indented the selected row
        // against every other row (and read as a play button). Selection is
        // already carried by the background and pulse.
        let full_name = entry.file_name.to_string();
        // Long, unbroken names used to run across the Type and Size
        // columns; clamp them to the cell and reveal the full name in a
        // tooltip when clipped.
        let shown_name = ellipsize_in(&full_name, name_width);
        let name_truncated = shown_name != full_name;
        let file_name: Cow<'_, str> = Cow::Owned(shown_name);
        let file_type =
            crate::archive::file_type_display(entry.display_file_type(literal_types).as_str());
        let size_kb = Cow::Owned(Self::entry_size_label(entry));

        let entry_key = (archive_index, entry_index);
        let selection_pulse = self.entry_selection_pulse(entry_key);
        let icon_nudge = self.entry_icon_nudge(entry_key);
        let text_nudge = self.entry_text_nudge(entry_key);
        // The pulse micro-motion renders the name and icon through a
        // `Float` overlay, which does NOT inherit the row container's
        // text color — without an explicit color the overlay text falls
        // back to the theme default and flashes white in themes whose
        // resting text isn't white. Compute the same color the row
        // style applies and pin it onto both widgets.
        let theme = self.theme();
        let extended = theme.extended_palette();
        let row_text_color = if is_selected {
            let peak_background = iced::theme::palette::mix(
                extended.primary.weak.color,
                extended.primary.strong.color,
                SELECTION_PULSE_BACKGROUND_MAX,
            );
            w::stable_readable_text_color(
                extended.primary.weak.color,
                peak_background,
                extended.primary.weak.text,
            )
        } else if let Some(background) = alternate_background {
            w::readable_text_color(background, extended.background.base.text)
        } else {
            extended.background.base.text
        };
        let icon_scale = if self.config.icon_micro_motion_enabled {
            1.0 + selection_pulse * 0.10
        } else {
            1.0
        };
        let file_type_icon =
            icons::file_type(&entry.file_name).style(text_color_fn(row_text_color));
        let file_icon: Element<'_, Message> = if icon_nudge.abs() > f32::EPSILON || icon_scale > 1.0
        {
            Float::new(file_type_icon.size(16))
                .scale(icon_scale)
                .translate(move |_, _| Vector::new(icon_nudge, 0.0))
                .into()
        } else {
            file_type_icon.size(16).into()
        };

        let name_widget: Element<'_, Message> = if is_renaming {
            text_input("", &self.rename_buffer)
                .id(iced::widget::Id::new("rename_input"))
                .on_input(Message::RenameInputChanged)
                .on_submit(Message::CommitRename)
                .width(Length::Fill)
                .into()
        } else {
            let label = if is_selected {
                fonts::strong(file_name)
            } else {
                fonts::body(file_name)
            };
            label
                .style(text_color_fn(row_text_color))
                .width(Length::Fill)
                .into()
        };

        let name_widget: Element<'_, Message> = if !is_renaming && text_nudge.abs() > f32::EPSILON {
            Float::new(name_widget)
                .translate(move |_, _| Vector::new(text_nudge, 0.0))
                .into()
        } else {
            name_widget
        };
        let name_widget: Element<'_, Message> = if name_truncated && !is_renaming {
            // The tooltip must stay a self-contained box: a bounded,
            // glyph-wrapping text so long unbroken names wrap inside it
            // instead of running across the table.
            let hint =
                container(fonts::caption_wrapped(full_name.clone())).width(Length::Fixed(380.0));
            w::styled_tooltip(name_widget, hint, tooltip::Position::Top).into()
        } else {
            name_widget
        };
        let name_cell = w::icon_label(file_icon, name_widget).width(Length::FillPortion(6));

        let row_content: Element<'_, Message> = row![
            name_cell,
            if is_selected {
                fonts::strong(file_type).width(Length::FillPortion(2))
            } else {
                fonts::body(file_type).width(Length::FillPortion(2))
            },
            if is_selected {
                fonts::strong(size_kb).width(Length::FillPortion(2))
            } else {
                fonts::body(size_kb).width(Length::FillPortion(2))
            },
        ]
        .spacing(8)
        .padding(6)
        .into();

        // Compatibility highlight for this row, when a per-target
        // validation has been run on this archive.
        let compat_row = compat_verdict;

        let cell = Container::new(row_content)
            .height(Length::Fixed(ROW_HEIGHT))
            .style(move |theme: &iced::Theme| {
                if is_selected {
                    let palette = theme.extended_palette();
                    let peak_background = iced::theme::palette::mix(
                        palette.primary.weak.color,
                        palette.primary.strong.color,
                        SELECTION_PULSE_BACKGROUND_MAX,
                    );
                    let background = iced::theme::palette::mix(
                        palette.primary.weak.color,
                        palette.primary.strong.color,
                        selection_pulse * SELECTION_PULSE_BACKGROUND_MAX,
                    );
                    iced::widget::container::Style {
                        background: Some(background.into()),
                        text_color: Some(w::stable_readable_text_color(
                            palette.primary.weak.color,
                            peak_background,
                            palette.primary.weak.text,
                        )),
                        ..Default::default()
                    }
                } else if let Some(verdict) = compat_row {
                    compat_row_style(verdict)
                } else if let Some(background) = alternate_background {
                    iced::widget::container::Style {
                        background: Some(background.into()),
                        text_color: Some(row_text_color),
                        ..Default::default()
                    }
                } else {
                    iced::widget::container::Style::default()
                }
            });

        let cell: Element<'_, Message> = if let Some(ripple) =
            self.ripple_visual(RippleTarget::Entry {
                archive_index,
                entry_index: entry_key.1,
            }) {
            stack(vec![
                cell.into(),
                interaction::ripple_overlay::<Message>(ripple)
                    .width(Length::Fill)
                    .height(Length::Fixed(ROW_HEIGHT))
                    .into(),
            ])
            .width(Length::Fill)
            .height(Length::Fixed(ROW_HEIGHT))
            .clip(true)
            .into()
        } else {
            cell.into()
        };

        if row_interactive {
            // Per-row mouse_area so the click is attributed to this exact row.
            // Iced 0.14's MouseArea only carries a Message (no position), so the
            // right-click absolute position is captured separately by a global
            // event subscription and read by the context menu.
            mouse_area(cell)
                .on_press(Message::EntryClicked(display_row))
                .on_double_click(Message::EntryDoubleClicked(display_row))
                .on_right_press(Message::EntryRightClicked(display_row))
                .into()
        } else {
            // Let the native Scrollable receive the stopping click before a
            // row can react, matching browser autoscroll behavior.
            cell
        }
    }

    pub(crate) fn build_info_panel(&self) -> Element<'_, Message> {
        // The pane grid owns the inspector width. Keeping this adaptive lets
        // the preview use the entire pane instead of leaving a fixed-width
        // column stranded on the left with a large blank region beside it.
        let width = Length::Fill;

        let export_tab = self.build_export_tab();
        let model_tab = self.build_model_tab();
        let texture_tab = self.build_texture_tab();

        let bold_text = iced::Font {
            family: iced::font::Family::default(),
            weight: iced::font::Weight::Bold,
            ..iced::Font::default()
        };
        let selected_tab = self.selected_inspector_tab;
        let tab_pulse = self.inspector_tab_selection_pulse(selected_tab);
        let tab_bar = iced_aw::widget::tab_bar::TabBar::new(Message::Viewer3dSelectTab)
            .push(
                InspectorTab::Export,
                iced_aw::TabLabel::Text(t::tab_export()),
            )
            .push(
                InspectorTab::Model3D,
                iced_aw::TabLabel::Text(t::tab_3d_view()),
            )
            .push(
                InspectorTab::Texture,
                iced_aw::TabLabel::Text(t::tab_texture()),
            )
            .set_active_tab(&selected_tab)
            .tab_width(Length::FillPortion(1))
            .style(move |theme, status| {
                let mut style = iced_aw::style::tab_bar::primary(theme, status);
                let mut background = match style.tab_label_background {
                    iced::Background::Color(color) => color,
                    _ => theme.extended_palette().background.base.color,
                };
                if status == iced_aw::style::Status::Active && tab_pulse > 0.0 {
                    background = iced::theme::palette::mix(
                        background,
                        theme.extended_palette().primary.strong.color,
                        tab_pulse * 0.38,
                    );
                    style.tab_label_background = background.into();
                }
                let foreground = w::readable_text_color(
                    background,
                    theme.extended_palette().background.base.text,
                );
                style.text_color = foreground;
                style.icon_color = foreground;
                style
            })
            .text_size(13.0)
            .text_font(bold_text)
            .height(Length::Fixed(32.0))
            .width(width);

        let tab_bar: Element<'_, Message> =
            if let Some(ripple) = self.ripple_visual(RippleTarget::InspectorTab(selected_tab)) {
                stack(vec![
                    tab_bar.into(),
                    interaction::ripple_overlay::<Message>(ripple)
                        .width(width)
                        .height(Length::Fixed(32.0))
                        .into(),
                ])
                .width(width)
                .height(Length::Fixed(32.0))
                .clip(true)
                .into()
            } else {
                tab_bar.into()
            };

        let tab_bar = Container::new(tab_bar)
            .width(width)
            .height(Length::Fixed(32.0))
            .style({
                let chrome = self.design().chrome();
                move |_| iced::widget::container::Style {
                    background: Some(iced::Background::Color(chrome)),
                    ..Default::default()
                }
            });

        let active_content: Element<'_, Message> = match selected_tab {
            InspectorTab::Export => export_tab,
            InspectorTab::Model3D => model_tab,
            InspectorTab::Texture => texture_tab,
        };

        column![
            tab_bar,
            Container::new(active_content)
                .width(width)
                .height(Length::Fill),
        ]
        .width(width)
        .height(Length::Fill)
        .into()
    }

    fn build_export_tab(&self) -> Element<'_, Message> {
        let Some(archive) = self
            .editor
            .archives()
            .get(self.editor.selected_archive().unwrap_or(0))
        else {
            return Space::new().width(Length::Fill).height(Length::Fill).into();
        };

        let design = self.design();

        let version_text = version_label(archive.version);
        let total = archive.entries.len();
        let visible = archive.selected_indices.len();
        let raw_progress = archive.progress.percentage();
        let in_use = archive.progress.in_use();
        let progress = self
            .animator
            .get_or(crate::ui::app::ANIM_PROGRESS, raw_progress);
        let display_progress = if in_use { progress } else { raw_progress };
        let progress_label = t::export_progress();
        let percent_text = if in_use {
            format!("{:.0}%", display_progress * 100.0)
        } else {
            match archive.export_status {
                ExportStatus::Ready => t::export_ready(),
                ExportStatus::Done => "100%".to_string(),
                _ => format!("{:.0}%", progress * 100.0),
            }
        };

        let progress_widget: Element<'_, Message> = if in_use && self.config.motion_enabled {
            stack(vec![
                progress_bar(0.0..=1.0, display_progress).into(),
                interaction::shimmer_overlay::<Message>(self.shimmer_phase, display_progress)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into(),
            ])
            .width(Length::Fill)
            .into()
        } else {
            progress_bar(0.0..=1.0, display_progress).into()
        };

        // Where companion files (IDE, textures, animations) are resolved
        // from; File > Set game folder… overrides the automatic guess.
        let game_folder = match archive.path.as_deref() {
            Some(path) => match self.config.archive_game_root(path) {
                Some(root) => root.display().to_string(),
                None => crate::config::automatic_game_root(path)
                    .map(|root| t::export_game_folder_automatic(root.display().to_string()))
                    .unwrap_or_else(t::export_game_folder_none),
            },
            None => t::export_game_folder_unsaved(),
        };

        let mut col = column![
            label_value_owned(t::export_format(), version_text),
            label_value(t::export_entries(), t::export_entries_value(total, visible)),
            label_value(t::export_game_folder(), game_folder),
            w::hairline(design.divider()),
            label_value(progress_label, percent_text),
            progress_widget,
        ]
        .spacing(6)
        .padding(8)
        .width(Length::Fill);

        if in_use {
            col = col.push(
                button(w::icon_label(
                    icons::close().size(14),
                    fonts::body(t::button_cancel()),
                ))
                .on_press(Message::CancelActive),
            );
        }

        if let Some(_folder) = archive.last_export_folder.as_ref()
            && !in_use
        {
            col = col.push(
                button(w::icon_label(
                    icons::open_archive().size(14),
                    fonts::body(t::export_open_folder()),
                ))
                .on_press(Message::OpenLastExportFolder),
            );
        }

        col = col.push(w::hairline(design.divider()));

        if let Some((index, inspection)) = self.inspected_entry.as_ref()
            && archive.entries.get(*index).is_some()
        {
            col = col.push(row![
                fonts::header(t::export_selected_entry()),
                Space::new().width(Length::Fill),
                copy_button(t::button_copy(), Message::CopySelectedEntryDetails),
            ]);
            col = col.push(Self::build_inspection_panel(
                inspection,
                self.config.literal_file_types,
            ));
            col = col.push(w::hairline(design.divider()));
        }

        col = col.push(row![
            fonts::header(t::export_logs()),
            Space::new().width(Length::Fill),
            copy_button(t::button_copy(), Message::CopyLogs),
        ]);

        let logs: Vec<String> = archive.logs.iter().rev().take(50).cloned().collect();
        let log_widget = Column::with_children(logs.into_iter().map(|m| fonts::caption(m).into()));
        let log_bg = design.page();
        let log_border = design.divider();
        col = col.push(
            Container::new(log_widget)
                .width(Length::Fill)
                .padding(6)
                .style(move |_| iced::widget::container::Style {
                    background: Some(iced::Background::Color(log_bg)),
                    border: iced::Border {
                        color: log_border,
                        width: 1.0,
                        radius: 4.0.into(),
                    },
                    ..Default::default()
                }),
        );

        if !archive.recent_exports.is_empty() {
            col = col.push(w::hairline(design.divider()));
            col = col.push(fonts::header(t::export_recent()));
            let exports: Vec<String> = archive
                .recent_exports
                .iter()
                .rev()
                .take(8)
                .cloned()
                .collect();
            let exports_widget =
                Column::with_children(exports.into_iter().map(|m| fonts::caption(m).into()));
            col = col.push(exports_widget);
        }

        Scrollable::new(col)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn build_model_tab(&self) -> Element<'_, Message> {
        if self.viewer3d_handle.has_animation_session() {
            return self.build_animation_tab();
        }
        let Some(archive) = self
            .editor
            .archives()
            .get(self.editor.selected_archive().unwrap_or(0))
        else {
            return container(
                column![
                    fonts::caption(t::viewer_no_archive()),
                    button(fonts::caption(t::viewer_try_demo()))
                        .on_press(Message::AnimationDemoStart),
                ]
                .spacing(8)
                .align_x(Alignment::Center),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::Center)
            .into();
        };
        let Some(entry_index) = self.editor.selected_entry() else {
            return container(
                column![
                    fonts::caption_wrapped(t::viewer_select_model()),
                    button(fonts::caption(t::viewer_try_demo()))
                        .on_press(Message::AnimationDemoStart),
                ]
                .spacing(8)
                .align_x(Alignment::Center),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::Center)
            .into();
        };
        let Some(entry) = archive.entries.get(entry_index) else {
            return container(fonts::caption(t::toast_entry_unavailable()))
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::Center)
                .align_y(Alignment::Center)
                .into();
        };
        let entry_lower = entry.file_name.to_ascii_lowercase();
        let is_model = renderable_model_kind(&entry.file_name).is_some()
            || is_animation_group_name(&entry.file_name);
        let scene_matches = self.viewer_scene_matches_selection();
        let loading = self.viewer_load_matches_selection();
        let gpu_error = scene_matches
            .then(|| self.viewer3d_handle.with(|inner| inner.gpu_error.clone()))
            .flatten();

        let toolbar = self.build_viewer3d_toolbar(is_model, scene_matches, loading);
        let stats = self.build_viewer3d_stats(scene_matches);

        let body: Element<'_, Message> = if let Some(error) = gpu_error {
            container(
                column![
                    fonts::header(t::viewer_gpu_unavailable()),
                    fonts::caption(error),
                    fonts::caption_wrapped(t::viewer_gpu_hint()),
                    button(fonts::body(t::viewer_clear_error())).on_press(Message::Viewer3dClear),
                ]
                .spacing(8)
                .align_x(Alignment::Center),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::Center)
            .padding(16)
            .into()
        } else if scene_matches {
            let widget =
                crate::ui::viewer3d_widget::Scene3dWidget::new(self.viewer3d_handle.clone());
            widget.into()
        } else if loading {
            let entry_name = self
                .viewer_loading_entry_name()
                .map(str::to_string)
                .unwrap_or_else(t::viewer_selected_model);
            container(
                column![
                    canvas::Canvas::new(LoadingSpinner::new(self.viewer_load_phase))
                        .width(Length::Fixed(48.0))
                        .height(Length::Fixed(48.0)),
                    fonts::header(t::viewer_preparing()),
                    fonts::body(entry_name),
                    fonts::caption(t::viewer_preparing_detail()),
                    fonts::caption(t::viewer_preparing_cache_note()),
                ]
                .spacing(8)
                .align_x(Alignment::Center),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::Center)
            .padding(16)
            .into()
        } else if is_model {
            container(fonts::caption(t::viewer_ready()))
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::Center)
                .align_y(Alignment::Center)
                .padding(16)
                .into()
        } else {
            container(fonts::caption_wrapped(t::viewer_unsupported_entry(
                entry_lower.as_str(),
            )))
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::Center)
            .into()
        };

        let prompt: Element<'_, Message> = if loading {
            Space::new().height(Length::Fixed(0.0)).into()
        } else if !scene_matches && is_model {
            fonts::caption_wrapped(t::viewer_load_selected_hint()).into()
        } else if !scene_matches {
            fonts::caption_wrapped(t::viewer_right_click_hint()).into()
        } else {
            Space::new().height(Length::Fixed(0.0)).into()
        };

        let mut col = column![toolbar]
            .spacing(4)
            .padding(4)
            .width(Length::Fill)
            .height(Length::Fill);
        col = col.push(body);
        col = col.push(stats);
        col = col.push(prompt);
        col.into()
    }

    fn build_animation_tab(&self) -> Element<'_, Message> {
        // While an AGR load (initial or model switch) is in flight, show the
        // same spinner + notice the static 3D preview uses instead of the
        // previous scene.
        let pending = self
            .agr_playback
            .as_ref()
            .is_some_and(|playback| playback.pending);
        let pending_label = if pending {
            self.agr_playback
                .as_ref()
                .map(|playback| playback.pending_label.clone())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let toolbar = self.build_viewer3d_toolbar(true, true, false);
        let body: Element<'_, Message> = if pending {
            container(
                column![
                    canvas::Canvas::new(LoadingSpinner::new(self.viewer_load_phase))
                        .width(Length::Fixed(48.0))
                        .height(Length::Fixed(48.0)),
                    fonts::header(t::anim_preparing()),
                    fonts::body(pending_label.clone()),
                    fonts::caption(t::anim_preparing_detail()),
                    fonts::caption(t::anim_preparing_cache_note()),
                ]
                .spacing(8)
                .align_x(Alignment::Center),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::Center)
            .padding(16)
            .into()
        } else {
            crate::ui::viewer3d_widget::Scene3dWidget::new(self.viewer3d_handle.clone()).into()
        };
        let dock = self.build_animation_dock();
        let stats: Element<'_, Message> = if pending {
            container(fonts::caption(t::anim_preparing_label(
                pending_label.as_str(),
            )))
            .width(Length::Fill)
            .height(Length::Fixed(20.0))
            .align_x(Alignment::Center)
            .padding(2)
            .into()
        } else {
            self.build_viewer3d_stats(true)
        };
        column![toolbar, body, dock, stats]
            .spacing(4)
            .padding(4)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn build_animation_dock(&self) -> Element<'_, Message> {
        use crate::inspector::animation::pose::RootMotionPolicy;
        use crate::inspector::animation::transport::LoopMode;

        let Some(data) = self.viewer3d_handle.animation_session(|session| DockData {
            clips: session
                .library
                .clips
                .iter()
                .map(|clip| (clip.id, clip.name.clone()))
                .collect(),
            current: session.clip_name().map(str::to_string),
            capability: session.capability.badge(),
            playable: session.capability.is_playable(),
            playing: session.is_playing(),
            speed: session.transport.speed(),
            loop_repeat: session.transport.loop_mode() == LoopMode::Repeat,
            in_place: session.root_policy == RootMotionPolicy::InPlace,
            follow_root: session.panel.follow_root,
            show_skeleton: session.panel.show_skeleton,
            show_motion_path: session.panel.show_motion_path,
            crossfade: session.panel.crossfade,
            ground_clip: session.panel.ground_clip,
            shown: session.transport.shown_time(),
            duration: session.transport.duration(),
            frame: session.transport.shown_frame(),
            total_frames: session.transport.total_frames(),
            step_rate: session.transport.step_rate(),
            rate_from_source: session.transport.rate_from_source(),
            last_marker: session.last_marker.as_ref().map(|(label, _)| label.clone()),
        }) else {
            return Space::new().height(Length::Fixed(0.0)).into();
        };

        let demo = self.animation_demo_active();
        let enabled = data.playable;
        let press = move |message: Message| enabled.then_some(message);
        // iced's Button parks content at the top-left padding origin; an
        // opt-in Fill + center alignment is what actually centers a glyph
        // inside a fixed-size square button.
        let centered = |icon: iced::widget::Text<'static>| -> iced::widget::Text<'static> {
            icon.width(Length::Fill).height(Length::Fill).center()
        };

        let loop_toggle = w::styled_tooltip(
            button(centered(icons::repeat().size(14)))
                .on_press_maybe(press(Message::AnimationSetLoop(if data.loop_repeat {
                    LoopMode::Once
                } else {
                    LoopMode::Repeat
                })))
                .width(Length::Fixed(28.0))
                .height(Length::Fixed(28.0))
                .padding(0.0)
                .style(move |theme, status| {
                    animation_toggle_style(theme, status, data.loop_repeat)
                }),
            fonts::caption(t::anim_loop()),
            tooltip::Position::Top,
        );
        let speed_labels: Vec<String> = SPEED_CHOICES
            .iter()
            .map(|speed| speed_label(*speed))
            .collect();
        let speed_picker = pick_list(speed_labels, Some(speed_label(data.speed)), |label| {
            Message::AnimationSetSpeed(speed_from_label(&label))
        })
        .text_size(12.0);
        let speed_row = row![fonts::caption(t::anim_speed()), speed_picker]
            .spacing(6)
            .align_y(Alignment::Center);

        let capability_badge = container(fonts::caption(data.capability.clone()))
            .padding([2, 6])
            .style(move |theme| {
                let design = crate::ui::design::design_for_theme(theme);
                container::Style {
                    background: Some(design.surface_subtle().into()),
                    border: Border {
                        color: design.divider(),
                        width: 1.0,
                        radius: 4.0.into(),
                    },
                    ..Default::default()
                }
            });

        let marker_chip: Element<'static, Message> = match &data.last_marker {
            Some(marker) => container(
                row![icons::flag().size(11), fonts::caption(marker.clone())]
                    .spacing(4)
                    .align_y(Alignment::Center),
            )
            .padding([2, 6])
            .style(|theme: &iced::Theme| {
                let design = crate::ui::design::design_for_theme(theme);
                container::Style {
                    background: Some(design.surface_subtle().into()),
                    text_color: Some(design.warning()),
                    border: Border {
                        color: design.divider(),
                        width: 1.0,
                        radius: 4.0.into(),
                    },
                    ..Default::default()
                }
            })
            .into(),
            None => Space::new().width(Length::Fixed(0.0)).into(),
        };

        let mut header = Row::new().spacing(8).align_y(Alignment::Center);
        header = header.push(icons::animation().size(15));
        header = header.push(fonts::header(if demo {
            t::anim_title_demo()
        } else {
            t::anim_title()
        }));
        if demo {
            header = header.push(muted_caption(t::anim_demo_note()));
        }
        // Binding badge and event marker live here so the transport row
        // keeps enough width for its readout without reflowing.
        header = header.push(capability_badge);
        header = header.push(marker_chip);
        header = header.push(Space::new().width(Length::Fill));
        header = header.push(loop_toggle);
        header = header.push(speed_row);
        if demo {
            header = header.push(
                button(
                    w::icon_label(icons::close().size(13), fonts::caption(t::anim_exit_demo()))
                        .height(Length::Fill),
                )
                .on_press(Message::AnimationDemoExit)
                .height(Length::Fixed(28.0))
                .padding([0.0, 10.0])
                .style(animation_subtle_button_style),
            );
        }

        let clip_names: Vec<String> = data.clips.iter().map(|(_, name)| name.clone()).collect();
        let clip_map: crate::collections::HashMap<String, ClipId> = data
            .clips
            .iter()
            .map(|(id, name)| (name.clone(), *id))
            .collect();
        let clip_map = std::sync::Arc::new(clip_map);
        // Clip libraries run into the hundreds of entries: cap the dropdown
        // so it scrolls instead of covering the viewer, but let short lists
        // size to their content instead of leaving an empty box.
        let clip_menu_height = if data.clips.len() <= 13 {
            Length::Shrink
        } else {
            Length::Fixed(360.0)
        };
        let clip_picker = pick_list(clip_names, data.current.clone(), move |name| {
            Message::AnimationSelectClip(clip_map[&name])
        })
        .text_size(12.0)
        .menu_height(clip_menu_height)
        .width(Length::Fixed(250.0));

        // IFP pack picker: lets the user swap animation packs while the
        // model stays loaded. Only shown for GTA IFP playback where the
        // archive carries multiple .ifp entries.
        let ifp_picker: Option<Element<'_, Message>> =
            self.agr_playback.as_ref().and_then(|playback| {
                if playback.available_ifps.len() < 2 {
                    return None;
                }
                let current = playback.agr_entry.and_then(|idx| {
                    playback
                        .available_ifps
                        .iter()
                        .find(|(entry, _)| *entry == idx)
                        .map(|(_, name)| name.clone())
                });
                let ifp_map: crate::collections::HashMap<String, usize> = playback
                    .available_ifps
                    .iter()
                    .map(|(entry, name)| (name.clone(), *entry))
                    .collect();
                let ifp_map = std::sync::Arc::new(ifp_map);
                let names: Vec<String> = playback
                    .available_ifps
                    .iter()
                    .map(|(_, name)| name.clone())
                    .collect();
                let picker = pick_list(names, current, move |name| {
                    if let Some(&entry) = ifp_map.get(&name) {
                        Message::AnimationSelectIfp(entry)
                    } else {
                        Message::Noop
                    }
                })
                .text_size(12.0)
                .menu_height(Length::Fixed(360.0))
                .width(Length::Fixed(140.0));
                Some(
                    w::styled_tooltip(
                        row![icons::film().size(13), picker]
                            .spacing(4)
                            .align_y(Alignment::Center),
                        fonts::caption(t::anim_pack()),
                        tooltip::Position::Bottom,
                    )
                    .into(),
                )
            });

        // Compact model picker: re-play the retained AGR clip set on another
        // catalog-associated model. Icon + name only (with a tooltip) so it
        // rides inside the clip row instead of taking its own line.
        let model_picker: Option<Element<'_, Message>> = if demo {
            None
        } else {
            self.agr_playback.as_ref().and_then(|playback| {
                if playback.models.is_empty() {
                    return None;
                }
                let mut models = playback.models.clone();
                if !models
                    .iter()
                    .any(|(entry, _)| *entry == playback.model_entry)
                    && let Some(entry) = self
                        .editor
                        .archives()
                        .get(playback.archive_index)
                        .and_then(|archive| archive.entries.get(playback.model_entry))
                {
                    models.push((playback.model_entry, entry.file_name.to_string()));
                    models.sort_by(|left, right| {
                        left.1
                            .to_ascii_lowercase()
                            .cmp(&right.1.to_ascii_lowercase())
                    });
                }
                let names: Vec<String> = models.iter().map(|(_, name)| name.clone()).collect();
                let current = models
                    .iter()
                    .find(|(entry, _)| *entry == playback.model_entry)
                    .map(|(_, name)| name.clone());
                let model_map = std::sync::Arc::new(
                    models
                        .iter()
                        .map(|(entry, name)| (name.clone(), *entry))
                        .collect::<crate::collections::HashMap<String, usize>>(),
                );
                let menu_height = if models.len() <= 13 {
                    Length::Shrink
                } else {
                    Length::Fixed(360.0)
                };
                let picker = pick_list(names, current, move |name| {
                    Message::AnimationSelectModel(model_map[&name])
                })
                .text_size(12.0)
                .menu_height(menu_height)
                .width(Length::Fixed(140.0));
                Some(
                    // Tooltip on the icon only: wrapping the picker would pop
                    // the tooltip over the open dropdown list.
                    row![
                        w::styled_tooltip(
                            icons::person().size(13),
                            fonts::caption(t::anim_model_tip()),
                            tooltip::Position::Top,
                        ),
                        picker,
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center)
                    .into(),
                )
            })
        };

        let mut clip_row = row![
            w::styled_tooltip(
                icons::film().size(13),
                fonts::caption(t::anim_clip()),
                tooltip::Position::Top,
            ),
            clip_picker,
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        if let Some(ifp_picker) = ifp_picker {
            clip_row = clip_row.push(ifp_picker);
        }
        if let Some(model_picker) = model_picker {
            clip_row = clip_row.push(model_picker);
        }

        let transport_button =
            |icon: iced::widget::Text<'static>, message: Message, tip: String| {
                w::styled_tooltip(
                    button(centered(icon.size(14)))
                        .on_press_maybe(press(message))
                        .width(Length::Fixed(28.0))
                        .height(Length::Fixed(28.0))
                        .padding(0.0)
                        .style(move |theme, status| {
                            animation_icon_button_style(theme, status, enabled)
                        }),
                    fonts::caption(tip),
                    tooltip::Position::Top,
                )
            };
        let (play_icon, play_tip) = if data.playing {
            (icons::pause(), t::anim_pause())
        } else {
            (icons::play(), t::anim_play())
        };
        let play_button = w::styled_tooltip(
            button(centered(play_icon.size(14)))
                .on_press_maybe(press(Message::AnimationTogglePlay))
                .width(Length::Fixed(28.0))
                .height(Length::Fixed(28.0))
                .padding(0.0)
                .style(move |theme, status| {
                    if enabled {
                        animation_primary_button_style(theme, status)
                    } else {
                        animation_icon_button_style(theme, status, false)
                    }
                }),
            fonts::caption(play_tip),
            tooltip::Position::Top,
        );
        let transport_group = container(
            row![
                transport_button(
                    icons::skip_back(),
                    Message::AnimationJumpToStart,
                    t::anim_jump_start()
                ),
                transport_button(
                    icons::step_back(),
                    Message::AnimationStep(-1),
                    t::anim_step_back()
                ),
                play_button,
                transport_button(
                    icons::step_forward(),
                    Message::AnimationStep(1),
                    t::anim_step_forward()
                ),
                transport_button(
                    icons::skip_forward(),
                    Message::AnimationJumpToEnd,
                    t::anim_jump_end()
                ),
                transport_button(icons::stop(), Message::AnimationStop, t::anim_stop()),
            ]
            .spacing(2)
            .align_y(Alignment::Center),
        )
        .padding(3)
        .style(animation_group_surface);

        let rate = if data.rate_from_source {
            t::anim_rate_source(format!("{:.0}", data.step_rate))
        } else {
            t::anim_rate_preview(format!("{:.0}", data.step_rate))
        };
        // Fixed-width, padded monospace readout: ticking digits must never
        // reflow the transport row, so both lines keep a constant character
        // count and the column reserves its widest case.
        let time_width = format!("{:.2}", data.duration).len();
        let frame_width = data.total_frames.to_string().len();
        let readout = w::styled_tooltip(
            column![
                iced::widget::text(format!(
                    "{:>width$.2}/{:.2}s",
                    data.shown,
                    data.duration,
                    width = time_width
                ))
                .size(11.0)
                .font(iced::Font::MONOSPACE)
                .wrapping(iced::widget::text::Wrapping::None),
                container(
                    iced::widget::text(format!(
                        "{:0>width$}/{} · {:.0}fps",
                        data.frame,
                        data.total_frames,
                        data.step_rate,
                        width = frame_width
                    ))
                    .size(11.0)
                    .font(iced::Font::MONOSPACE)
                    .wrapping(iced::widget::text::Wrapping::None),
                )
                .style(|theme: &iced::Theme| {
                    let design = crate::ui::design::design_for_theme(theme);
                    container::Style {
                        text_color: Some(design.text_muted()),
                        ..Default::default()
                    }
                }),
            ]
            .spacing(1)
            .width(Length::Fixed(104.0))
            .align_x(Alignment::End),
            fonts::caption(rate),
            tooltip::Position::Top,
        );

        // The spacer keeps the transport group against the right edge while
        // the pickers stay on the left at their fixed widths.
        let transport_row = row![
            clip_row,
            Space::new().width(Length::Fill),
            transport_group,
            readout,
        ]
        .spacing(10)
        .align_y(Alignment::Center);

        let frame_button = |label: String, message: Message, tip: String| {
            w::styled_tooltip(
                button(
                    fonts::caption(label)
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .center(),
                )
                .on_press_maybe(press(message))
                .height(Length::Fixed(24.0))
                .padding([0.0, 10.0])
                .style(move |theme, status| animation_icon_button_style(theme, status, enabled)),
                fonts::caption(tip),
                tooltip::Position::Top,
            )
        };
        let framing = container(
            row![
                fonts::caption(t::anim_frame()),
                frame_button(
                    t::anim_frame_rest(),
                    Message::AnimationFrameRest,
                    t::anim_frame_rest_tip()
                ),
                frame_button(
                    t::anim_frame_pose(),
                    Message::AnimationFramePose,
                    t::anim_frame_pose_tip()
                ),
                frame_button(
                    t::anim_frame_motion(),
                    Message::AnimationFrameMotion,
                    t::anim_frame_motion_tip()
                ),
            ]
            .spacing(2)
            .align_y(Alignment::Center),
        )
        .padding(3)
        .style(animation_group_surface);

        let overlay_toggle = |icon: fn() -> iced::widget::Text<'static>,
                              active: bool,
                              tip: String,
                              message: Message| {
            w::styled_tooltip(
                button(centered(icon().size(14)))
                    .on_press_maybe(press(message))
                    .width(Length::Fixed(28.0))
                    .height(Length::Fixed(28.0))
                    .padding(0.0)
                    .style(move |theme, status| animation_toggle_style(theme, status, active)),
                fonts::caption(tip),
                tooltip::Position::Top,
            )
        };
        let toggles = row![
            overlay_toggle(
                icons::person,
                data.in_place,
                t::anim_in_place_tip(),
                Message::AnimationSetRootPolicy(if data.in_place {
                    RootMotionPolicy::Source
                } else {
                    RootMotionPolicy::InPlace
                }),
            ),
            overlay_toggle(
                icons::follow,
                data.follow_root,
                t::anim_follow_tip(),
                Message::AnimationToggleFollowRoot(!data.follow_root),
            ),
            overlay_toggle(
                icons::skeleton,
                data.show_skeleton,
                t::anim_skeleton_tip(),
                Message::AnimationToggleSkeleton(!data.show_skeleton),
            ),
            overlay_toggle(
                icons::route,
                data.show_motion_path,
                t::anim_motion_path_tip(),
                Message::AnimationToggleMotionPath(!data.show_motion_path),
            ),
            overlay_toggle(
                icons::chevrons_down,
                data.ground_clip,
                t::anim_ground_tip(),
                Message::AnimationToggleGroundClip(!data.ground_clip),
            ),
            overlay_toggle(
                icons::crossfade,
                data.crossfade,
                t::anim_crossfade_tip(),
                Message::AnimationToggleCrossfade(!data.crossfade),
            ),
        ]
        .spacing(4)
        .align_y(Alignment::Center);

        let bottom_row = row![
            framing,
            Space::new().width(Length::Fill),
            toggles,
            animation_vdivider(),
            muted_caption(t::anim_keys_hint()),
        ]
        .spacing(10)
        .align_y(Alignment::Center);

        let timeline = crate::ui::animation_timeline::timeline(self.viewer3d_handle.clone());

        let dock = column![header, transport_row, timeline, bottom_row]
            .spacing(10)
            .padding([10, 12]);

        container(dock)
            .width(Length::Fill)
            .style(animation_dock_surface)
            .into()
    }

    fn build_viewer3d_stats(&self, scene_matches: bool) -> Element<'_, Message> {
        let (triangles, vertices, textures, has_scene, w, h, orientation, origin_mode) =
            self.viewer3d_handle.with(|i| {
                let w = i.camera.viewport.width.max(1);
                let h = i.camera.viewport.height.max(1);
                let orient = i
                    .scene
                    .as_ref()
                    .filter(|_| scene_matches)
                    .map(|s| s.base_orientation)
                    .unwrap_or(BaseOrientation::Yup);
                (
                    i.scene
                        .as_ref()
                        .filter(|_| scene_matches)
                        .map(|s| s.total_triangles())
                        .unwrap_or(0),
                    i.scene
                        .as_ref()
                        .filter(|_| scene_matches)
                        .map(|s| s.total_vertices())
                        .unwrap_or(0),
                    i.scene
                        .as_ref()
                        .filter(|_| scene_matches)
                        .map(|s| s.textured_mesh_count())
                        .unwrap_or(0),
                    scene_matches && i.scene.is_some(),
                    w,
                    h,
                    orient,
                    i.origin_mode,
                )
            });
        let orient_label = match orientation {
            BaseOrientation::Yup => "Y-up",
            BaseOrientation::Zup => "Z-up",
            BaseOrientation::Xup => "X-up",
        };
        let origin_label = match origin_mode {
            SceneOriginMode::Centered => t::viewer_origin_centered(),
            SceneOriginMode::World => t::viewer_origin_world(),
        };
        let line = if has_scene {
            t::viewer_stats(
                vertices,
                triangles,
                textures,
                w,
                h,
                orient_label,
                origin_label,
            )
        } else if let Some(entry_name) = self.viewer_loading_entry_name() {
            t::viewer_preparing_entry(entry_name)
        } else {
            t::viewer_no_scene()
        };
        container(fonts::caption(line))
            .width(Length::Fill)
            .height(Length::Fixed(20.0))
            .align_x(Alignment::Center)
            .padding(2)
            .into()
    }
    fn build_texture_tab(&self) -> Element<'_, Message> {
        let archive_index = self.editor.selected_archive().unwrap_or(0);
        let Some(archive) = self.editor.archives().get(archive_index) else {
            return container(fonts::caption(t::texture_no_archive()))
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::Center)
                .align_y(Alignment::Center)
                .into();
        };
        let Some(selected_entry) = self.editor.selected_entry() else {
            return container(fonts::caption_wrapped(t::texture_select_entry()))
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::Center)
                .align_y(Alignment::Center)
                .into();
        };
        // While an AGR re-plays on a picked model, this tab follows that
        // model: the dock's model picker then swaps the previews shown here
        // together with the animated viewport.
        let following_model = self.agr_texture_follow(archive_index, selected_entry);
        let entry_index = following_model.unwrap_or(selected_entry);
        let Some(entry) = archive.entries.get(entry_index) else {
            return container(fonts::caption_wrapped(t::texture_select_entry()))
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::Center)
                .align_y(Alignment::Center)
                .into();
        };
        let entry_name = entry.file_name.to_string();
        let lower = entry_name.to_ascii_lowercase();
        let is_txd = lower.ends_with(".txd");
        let is_nft = lower.ends_with(".nft");
        let is_nif = lower.ends_with(".nif");
        let is_dff = lower.ends_with(".dff");
        if !is_txd && !is_nft && !is_nif && !is_dff {
            return container(fonts::caption_wrapped(t::texture_not_container(
                entry_name.as_str(),
            )))
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::Center)
            .into();
        }
        let textures = archive.texture_cache.get(&entry_index);
        let Some(textures) = textures else {
            if following_model.is_some() {
                return container(fonts::caption_wrapped(t::texture_no_companions(
                    entry_name.as_str(),
                )))
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::Center)
                .align_y(Alignment::Center)
                .into();
            }
            if is_nif || is_dff {
                return column![
                    fonts::caption_wrapped(t::texture_load_model_hint()),
                    button(w::icon_label(
                        icons::model().size(14),
                        fonts::body(t::texture_load_model()),
                    ))
                    .on_press(Message::Viewer3dLoadSelected),
                ]
                .spacing(6)
                .align_x(Alignment::Center)
                .padding(8)
                .into();
            }
            let kind = if is_nft { "NFT" } else { "TXD" };
            return column![
                fonts::caption_wrapped(t::texture_not_decoded(kind, entry_name.as_str())),
                button(w::icon_label(
                    icons::texture().size(14),
                    fonts::body(t::texture_load_textures(kind)),
                ))
                .on_press(Message::TextureDecodeRequested),
            ]
            .spacing(4)
            .align_x(Alignment::Center)
            .padding(8)
            .into();
        };
        if textures.is_empty() {
            return container(fonts::caption(t::texture_none_decodable()))
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::Center)
                .align_y(Alignment::Center)
                .into();
        }
        let tex_idx = self.selected_texture.min(textures.len() - 1);
        let tex = &textures[tex_idx];
        let mut col = Column::new()
            .spacing(6)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(8);
        if following_model.is_some() {
            col = col.push(muted_caption(t::texture_animation_model(
                entry_name.as_str(),
            )));
        }
        let mut action_row = Row::new()
            .spacing(6)
            .width(Length::Fill)
            .align_y(Alignment::Center);
        if (is_nif || is_dff) && following_model.is_none() && !self.viewer_scene_matches_selection()
        {
            action_row = action_row.push(
                button(w::icon_label(
                    icons::model().size(14),
                    fonts::body(t::texture_load_model()),
                ))
                .on_press(Message::Viewer3dLoadSelected),
            );
        }
        action_row = action_row.push(
            button(w::icon_label(
                icons::export().size(14),
                fonts::body(t::texture_export(textures.len())),
            ))
            .on_press(Message::TextureExport),
        );
        col = col.push(action_row);
        if textures.len() > 1 {
            let mut sel_row = Row::new()
                .spacing(4)
                .width(Length::Shrink)
                .height(Length::Fixed(32.0))
                .align_y(Alignment::Center);
            for (i, texture) in textures.iter().enumerate() {
                let marker = if i == tex_idx { "●" } else { "○" };
                let slot_label = row![
                    fonts::caption(marker),
                    fonts::caption((i + 1).to_string())
                        .wrapping(iced::widget::text::Wrapping::None),
                ]
                .spacing(2)
                .align_y(Alignment::Center)
                .width(Length::Shrink);
                let slot_button = button(
                    container(slot_label)
                        .width(Length::Fill)
                        .align_x(Alignment::Center),
                )
                // Keep the marker and index in separate, non-wrapping cells.
                // A single text node can wrap "○ 100" inside a compact button,
                // placing the last digit underneath the horizontal scrollbar.
                .width(Length::Fixed(TEXTURE_SLOT_WIDTH))
                .height(Length::Fixed(TEXTURE_SLOT_HEIGHT))
                .padding([3.0, 5.0])
                .on_press(Message::TextureSelect(i))
                .style(button::text);
                sel_row = sel_row.push(w::styled_tooltip(
                    slot_button,
                    fonts::body(texture.name.clone()),
                    tooltip::Position::Bottom,
                ));
            }
            let slot_rail = Scrollable::new(sel_row)
                .width(Length::Fill)
                .height(Length::Fixed(TEXTURE_SLOT_RAIL_HEIGHT))
                .direction(iced::widget::scrollable::Direction::Horizontal(
                    iced::widget::scrollable::Scrollbar::new().scroller_width(10.0),
                ));
            col = col.push(
                row![
                    fonts::caption(t::texture_slot(tex_idx + 1, textures.len())),
                    slot_rail,
                ]
                .spacing(6)
                .align_y(Alignment::Center)
                .width(Length::Fill),
            );
        }
        let target_game = archive
            .target_game
            .and_then(crate::compat::games::profile_by_id);
        let texture_verdict = target_game.and_then(|game| match (&tex.raster, tex.nif_format) {
            (Some(profile), _) => Some(crate::compat::games::classify(game, profile)),
            (None, Some(format)) => Some(crate::compat::games::classify_nft_format(game, format)),
            _ => None,
        });
        let theme = self.theme();
        let palette = theme.extended_palette();
        let mut texture_meta = row![
            row![
                fonts::header(t::field_name()),
                fonts::body(tex.name.clone())
            ]
            .spacing(3)
            .align_y(Alignment::Center),
            row![
                fonts::header(t::field_format()),
                fonts::body(format!(
                    "{} ({}×{})",
                    tex.format_name, tex.width, tex.height
                )),
            ]
            .spacing(3)
            .align_y(Alignment::Center),
            row![
                fonts::header(t::texture_alpha()),
                fonts::body(if tex.has_alpha {
                    t::texture_yes()
                } else {
                    t::texture_no()
                }),
            ]
            .spacing(3)
            .align_y(Alignment::Center),
        ]
        .spacing(8)
        .align_y(Alignment::Center)
        .width(Length::Fill);
        if let Some(report) = texture_verdict {
            let accent = compat_verdict_accent(report.verdict);
            let background = iced::theme::palette::mix(palette.background.base.color, accent, 0.55);
            let chip = w::badge(
                report.verdict.display_label(),
                background,
                w::readable_text_color(background, palette.background.base.text),
            );
            let note = if report.note.is_empty() {
                t::texture_verdict_default(report.game_id)
            } else {
                report.note.clone()
            };
            texture_meta = texture_meta.push(w::styled_tooltip(
                chip,
                fonts::caption(note),
                tooltip::Position::Top,
            ));
        }
        if let Some(colors) = tex.palette_colors {
            let background = iced::theme::palette::mix(
                palette.background.base.color,
                palette.primary.weak.color,
                0.32,
            );
            let chip = w::badge(
                t::texture_pal8_ready(colors),
                background,
                w::readable_text_color(background, palette.background.base.text),
            );
            texture_meta = texture_meta.push(w::styled_tooltip(
                chip,
                fonts::caption(t::texture_pal8_tip()),
                tooltip::Position::Top,
            ));
        }
        let texture_meta = texture_meta.wrap();
        col = col.push(texture_meta);
        if is_txd {
            col = col.push(
                row![
                    button(fonts::body(t::texture_replace()))
                        .on_press(Message::TextureReplaceRequested),
                    fonts::caption_wrapped(t::texture_replace_hint()),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            );
        }

        let scene_matches = self.viewer_scene_matches_selection();
        let texture_only_preview = !scene_matches && (is_txd || is_nft);
        let uv_triangles = self.viewer3d_handle.with(|inner| {
            inner
                .scene
                .as_deref()
                .filter(|_| scene_matches)
                .map(|scene| crate::ui::texture_preview::uv_triangles_for_texture(scene, &tex.name))
                .unwrap_or_default()
        });
        let uv_tooltip = if texture_only_preview {
            t::texture_uv_standalone_tip()
        } else if uv_triangles.is_empty() {
            t::texture_uv_unavailable_tip()
        } else {
            t::texture_uv_tip()
        };
        let uv_toggle = w::styled_tooltip(
            checkbox(self.show_texture_uv && !uv_triangles.is_empty())
                .label(t::texture_uv())
                .on_toggle_maybe((!uv_triangles.is_empty()).then_some(Message::TextureUvToggled)),
            fonts::caption(uv_tooltip),
            tooltip::Position::Top,
        );
        let uv_status = if texture_only_preview {
            fonts::caption(t::texture_uv_standalone())
        } else if uv_triangles.is_empty() {
            fonts::caption(t::texture_uv_unavailable())
        } else {
            fonts::caption(t::texture_uv_triangles(uv_triangles.len()))
        };
        let texture_only_notice: Element<'_, Message> = if texture_only_preview {
            // Keep the notice semantic without hard-coding a blue surface:
            // the active theme's primary weak color gives Everforest and
            // custom themes their own accent while the base surface keeps it
            // legible in both light and dark palettes.
            let theme = self.theme();
            let palette = theme.extended_palette();
            let background = iced::theme::palette::mix(
                palette.background.base.color,
                palette.primary.weak.color,
                0.32,
            );
            w::badge(
                t::texture_only_badge(),
                background,
                w::readable_text_color(background, palette.background.base.text),
            )
            .into()
        } else {
            Space::new().into()
        };
        let grid_toggle = w::styled_tooltip(
            checkbox(self.show_texture_grid)
                .label(t::texture_grid())
                .on_toggle(Message::ViewTextureGridToggled),
            fonts::caption(t::texture_grid_tip()),
            tooltip::Position::Top,
        );
        let mut grid_size_row = Row::new().spacing(3).align_y(Alignment::Center);
        for divisions in crate::config::ALLOWED_GRID_DIVISIONS {
            let size_button = button(fonts::caption(format!("{divisions}×{divisions}")))
                .on_press(Message::ViewTextureGridSize(divisions))
                .padding([3.0, 6.0]);
            let size_button = if divisions == self.texture_grid_divisions {
                size_button.style(button::primary)
            } else {
                size_button.style(button::text)
            };
            grid_size_row = grid_size_row.push(w::styled_tooltip(
                size_button,
                fonts::caption(t::texture_grid_size_tip(divisions)),
                tooltip::Position::Top,
            ));
        }
        col = col.push(
            row![
                texture_only_notice,
                uv_toggle,
                uv_status,
                grid_toggle,
                fonts::body(t::texture_grid_size()),
                grid_size_row
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .wrap(),
        );

        // Lazily build the Iced image handle once per texture and cache it on
        // the decoded texture. This avoids cloning the full RGBA buffer on every
        // frame while the texture tab is open.
        let handle = tex
            .handle
            .get_or_init(|| image::Handle::from_rgba(tex.width, tex.height, tex.rgba.clone()))
            .clone();
        let fullscreen_handle = handle.clone();
        let image_viewport = crate::ui::texture_preview::TextureViewport {
            handle,
            image_width: tex.width,
            image_height: tex.height,
            render_image: true,
            show_grid: self.show_texture_grid,
            grid_divisions: self.texture_grid_divisions,
            show_uv: self.show_texture_uv && !uv_triangles.is_empty(),
            uv_triangles,
        };
        let overlay_viewport = crate::ui::texture_preview::TextureViewport {
            render_image: false,
            ..image_viewport.clone()
        };
        // Both layers must occupy the exact same panel bounds. `Canvas` uses
        // a fixed intrinsic size by default, so constraining only the parent
        // stack would leave the image and overlay in a small corner.
        let image_layer = canvas::Canvas::new(image_viewport)
            .width(Length::Fill)
            .height(Length::Fill);
        let overlay_layer = canvas::Canvas::new(overlay_viewport)
            .width(Length::Fill)
            .height(Length::Fill);
        // Fullscreen escape hatch, matching the converter dialogs: the
        // overlay layer shows the same pixels with the texture tab's
        // pan/zoom, at full resolution.
        let expand_layer = container(w::styled_tooltip(
            button(
                icons::expand()
                    .size(14)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center(),
            )
            .on_press(Message::OpenTextureFullscreen(TextureSnapshot {
                handle: fullscreen_handle,
                width: tex.width,
                height: tex.height,
                label: tex.name.clone(),
            }))
            .width(Length::Fixed(28.0))
            .height(Length::Fixed(28.0))
            .padding(0.0)
            .style(animation_subtle_button_style),
            fonts::caption(t::texture_fullscreen_tip()),
            tooltip::Position::Left,
        ))
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(Alignment::End)
        .align_y(Alignment::Start)
        .padding(6);
        let preview: Element<'_, Message> = stack(vec![
            image_layer.into(),
            overlay_layer.into(),
            expand_layer.into(),
        ])
        .width(Length::Fill)
        .height(Length::Fill)
        .into();
        col = col.push(preview);
        col.into()
    }

    fn build_viewer3d_toolbar(
        &self,
        is_model: bool,
        scene_matches: bool,
        loading: bool,
    ) -> Element<'_, Message> {
        if !is_model {
            return Space::new().height(Length::Fixed(28.0)).into();
        }
        if !scene_matches {
            if loading {
                return row![
                    w::icon_label(
                        icons::model().size(14),
                        fonts::caption(t::viewer_toolbar_label())
                    ),
                    fonts::caption(t::viewer_preparing_selected()),
                ]
                .spacing(4)
                .padding(2)
                .width(Length::Fill)
                .into();
            }
            return row![
                w::icon_label(
                    icons::model().size(14),
                    fonts::caption(t::viewer_toolbar_label())
                ),
                w::styled_tooltip(
                    button(w::icon_label(
                        icons::refresh().size(14),
                        fonts::caption(t::viewer_load_selected()),
                    ))
                    .on_press(Message::Viewer3dLoadSelected)
                    .height(Length::Fixed(28.0)),
                    fonts::caption(t::viewer_load_selected_tip()),
                    tooltip::Position::Bottom,
                ),
            ]
            .spacing(4)
            .padding(2)
            .width(Length::Fill)
            .into();
        }
        let (flags, origin_mode, has_textures) = self.viewer3d_handle.with(|i| {
            (
                i.flags,
                i.origin_mode,
                i.scene
                    .as_deref()
                    .is_some_and(|scene| scene.textured_mesh_count() > 0),
            )
        });
        let button_height = Length::Fixed(28.0);
        let mut row = Row::new().spacing(4).padding(2).width(Length::Fill);
        row = row.push(w::icon_label(
            icons::model().size(14),
            fonts::caption(t::viewer_toolbar_label()),
        ));
        row = row.push(w::styled_tooltip(
            button(w::icon_label(
                icons::refresh().size(14),
                fonts::caption(t::viewer_reset()),
            ))
            .on_press(Message::Viewer3dReset)
            .height(button_height),
            fonts::caption(t::viewer_reset_tip()),
            tooltip::Position::Right,
        ));
        row = row.push(w::styled_tooltip(
            button(w::icon_label(
                icons::close().size(14),
                fonts::caption(t::viewer_clear()),
            ))
            .on_press(Message::Viewer3dClear)
            .height(button_height),
            fonts::caption(t::viewer_clear_tip()),
            tooltip::Position::Right,
        ));
        row = row.push(w::styled_tooltip(
            checkbox(flags.contains(RenderFlags::WIREFRAME))
                .label(t::viewer_wireframe())
                .on_toggle(|_| Message::Viewer3dToggleWireframe),
            fonts::caption(t::viewer_wireframe_tip()),
            tooltip::Position::Bottom,
        ));
        row = row.push(w::styled_tooltip(
            checkbox(flags.contains(RenderFlags::CULL_BACK))
                .label(t::viewer_cull())
                .on_toggle(|_| Message::Viewer3dToggleCullBackfaces),
            fonts::caption(t::viewer_cull_tip()),
            tooltip::Position::Bottom,
        ));
        row = row.push(w::styled_tooltip(
            checkbox(flags.contains(RenderFlags::HAS_TEXTURE))
                .label(t::viewer_textured())
                .on_toggle(|_| Message::Viewer3dToggleTextured),
            fonts::caption(t::viewer_textured_tip()),
            tooltip::Position::Bottom,
        ));
        let alpha_available = flags.contains(RenderFlags::HAS_TEXTURE) && has_textures;
        let alpha_checked = alpha_available && flags.contains(RenderFlags::ALPHA_BLEND);
        let alpha_hint = if alpha_available {
            t::viewer_alpha_tip()
        } else {
            t::viewer_alpha_unavailable_tip()
        };
        row = row.push(w::styled_tooltip(
            checkbox(alpha_checked)
                .label(t::viewer_alpha())
                .on_toggle_maybe(alpha_available.then_some(|_| Message::Viewer3dToggleAlphaBlend)),
            fonts::caption(alpha_hint),
            tooltip::Position::Bottom,
        ));
        row = row.push(w::styled_tooltip(
            checkbox(origin_mode == SceneOriginMode::Centered)
                .label(t::viewer_center())
                .on_toggle(|_| Message::Viewer3dToggleCenterOrigin),
            fonts::caption(t::viewer_center_tip()),
            tooltip::Position::Bottom,
        ));
        row = row.push(w::styled_tooltip(
            checkbox(flags.contains(RenderFlags::SHOW_GRID))
                .label(t::viewer_grid())
                .on_toggle(|_| Message::Viewer3dToggleGrid),
            fonts::caption(t::viewer_grid_tip()),
            tooltip::Position::Bottom,
        ));
        row.wrap().vertical_spacing(4).into()
    }

    fn build_inspection_panel(
        inspection: &EntryInspection,
        literal_types: bool,
    ) -> Element<'_, Message> {
        let mut panel = Column::new().spacing(4);

        panel = panel.push(label_value_owned(
            t::inspect_name(),
            inspection.file_name.to_string(),
        ));
        let type_label = if literal_types {
            literal_type_label(&inspection.file_name)
        } else {
            crate::archive::file_type_display(&inspection.file_type).into_owned()
        };
        panel = panel.push(label_value_owned(t::inspect_type(), type_label));

        let size_text = if inspection.size_bytes >= 1024 * 1024 {
            t::inspect_size_mb(
                format!("{:.2}", inspection.size_bytes as f64 / (1024.0 * 1024.0)),
                inspection.size_bytes,
                inspection.size_sectors,
            )
        } else if inspection.size_bytes >= 1024 {
            t::inspect_size_kb(
                format!("{:.2}", inspection.size_bytes as f64 / 1024.0),
                inspection.size_bytes,
                inspection.size_sectors,
            )
        } else {
            t::inspect_size_bytes(inspection.size_bytes, inspection.size_sectors)
        };
        panel = panel.push(label_value_owned(t::inspect_size(), size_text));
        let offset_text =
            t::inspect_offset_value(inspection.offset_bytes / 2048, inspection.offset_bytes);
        panel = panel.push(label_value_owned(t::inspect_offset(), offset_text));
        panel = panel.push(label_value_owned(
            t::inspect_source(),
            inspection.source.to_string(),
        ));

        if !inspection.summary.is_empty() {
            panel = panel.push(
                Space::new()
                    .width(Length::Fixed(0.0))
                    .height(Length::Fixed(6.0)),
            );
            for (key, value) in &inspection.summary {
                panel = panel.push(label_value_owned(key, value.to_string()));
            }
        }

        if let Some(preview) = &inspection.preview_hex {
            panel = panel.push(
                Space::new()
                    .width(Length::Fixed(0.0))
                    .height(Length::Fixed(6.0)),
            );
            panel = panel.push(fonts::body(t::inspect_hex_preview()));
            panel = panel.push(
                Scrollable::new(fonts::body_monospace(preview.clone()))
                    .direction(iced::widget::scrollable::Direction::Horizontal(
                        iced::widget::scrollable::Scrollbar::new(),
                    ))
                    .height(Length::Fixed(40.0)),
            );
        }

        panel.into()
    }

    pub(crate) fn build_status_bar(&self) -> Element<'_, Message> {
        let design = self.design();

        // Build the status text: left side.
        let selected_count = self.editor.selected_archive().map_or(0, |idx| {
            self.editor
                .archives()
                .get(idx)
                .map_or(0, |a| a.entries.iter().filter(|e| e.selected).count())
        });

        let left_text = if self.toast.is_some() {
            self.toast.clone().unwrap_or_default()
        } else if selected_count > 0 {
            t::status_selected(selected_count)
        } else {
            format!(
                "{} v{}",
                crate::ui::theme::APP_NAME,
                env!("CARGO_PKG_VERSION")
            )
        };

        // Animate a smooth transition between the normal surface color
        // and a success-green tint when a toast is active.
        let normal_bg = design.chrome();
        let toast_bg = design.success_gradient().0;
        let mix = self
            .animator
            .get(crate::ui::app::ANIM_TOAST_OPACITY)
            .clamp(0.0, 1.0);
        let toast_mix = mix * TOAST_BACKGROUND_MAX;
        let peak_bg = Color {
            r: normal_bg.r + (toast_bg.r - normal_bg.r) * TOAST_BACKGROUND_MAX,
            g: normal_bg.g + (toast_bg.g - normal_bg.g) * TOAST_BACKGROUND_MAX,
            b: normal_bg.b + (toast_bg.b - normal_bg.b) * TOAST_BACKGROUND_MAX,
            a: 1.0,
        };
        let bg = Color {
            r: normal_bg.r + (toast_bg.r - normal_bg.r) * toast_mix,
            g: normal_bg.g + (toast_bg.g - normal_bg.g) * toast_mix,
            b: normal_bg.b + (toast_bg.b - normal_bg.b) * toast_mix,
            a: 1.0,
        };
        let preferred_status_text = self.theme().extended_palette().background.base.text;
        let status_text_target =
            w::stable_readable_text_color(normal_bg, peak_bg, preferred_status_text);
        let status_text = w::smooth_color_mix(preferred_status_text, status_text_target, mix);

        let bar = Container::new(
            Row::new()
                .push(fonts::caption(left_text).color(status_text))
                .push(Space::new().width(Length::Fill))
                .align_y(Alignment::Center)
                .padding(6),
        )
        .style(move |_| iced::widget::container::Style {
            background: Some(iced::Background::Color(bg)),
            text_color: Some(status_text),
            ..Default::default()
        });
        bar.into()
    }
}

fn toolbar_button(
    icon: Element<'static, Message>,
    msg: Message,
) -> iced::widget::Button<'static, Message> {
    // Pin the icon to a fixed 22x22 box centered on both axes inside
    // the 34x34 button; relies on nothing but layout, so every glyph
    // gets the same geometric treatment.
    button(
        container(icon)
            .width(Length::Fixed(22.0))
            .height(Length::Fixed(22.0))
            .center_x(Length::Fill)
            .center_y(Length::Fill),
    )
    .on_press(msg)
    .padding(6)
    .width(Length::Fixed(34.0))
    .height(Length::Fixed(34.0))
}

fn build_toolbar(accent: Color, bg: Color, divider: Color) -> Element<'static, Message> {
    let toolbar = row![
        w::styled_tooltip(
            toolbar_button(icons::new_archive().size(18).into(), Message::NewArchive),
            fonts::body(t::toolbar_new()),
            tooltip::Position::Bottom,
        ),
        w::styled_tooltip(
            toolbar_button(icons::open_archive().size(18).into(), Message::OpenArchive),
            fonts::body(t::toolbar_open()),
            tooltip::Position::Bottom,
        ),
        w::styled_tooltip(
            toolbar_button(icons::save().size(18).into(), Message::SaveArchive),
            fonts::body(t::toolbar_save()),
            tooltip::Position::Bottom,
        ),
        w::styled_tooltip(
            toolbar_button(icons::pack().size(18).into(), Message::PackArchive),
            fonts::body(t::toolbar_pack()),
            tooltip::Position::Bottom,
        ),
        w::vhairline(divider),
        w::styled_tooltip(
            toolbar_button(icons::import().size(18).into(), Message::ImportFiles),
            fonts::body(t::toolbar_import()),
            tooltip::Position::Bottom,
        ),
        w::styled_tooltip(
            toolbar_button(icons::open_archive().size(18).into(), Message::ImportFolder),
            fonts::body(t::toolbar_import_folder()),
            tooltip::Position::Bottom,
        ),
        w::styled_tooltip(
            toolbar_button(icons::export().size(18).into(), Message::ExportSelected),
            fonts::body(t::toolbar_export_selected()),
            tooltip::Position::Bottom,
        ),
        w::vhairline(divider),
        w::styled_tooltip(
            toolbar_button(icons::delete().size(18).into(), Message::DeleteSelected),
            fonts::body(t::toolbar_delete_selected()),
            tooltip::Position::Bottom,
        ),
        w::vhairline(divider),
        w::styled_tooltip(
            toolbar_button(
                icons::shield_check().size(18).into(),
                Message::OpenValidatorPopup
            ),
            fonts::body(t::toolbar_validate()),
            tooltip::Position::Bottom,
        ),
        w::vhairline(divider),
        w::styled_tooltip(
            toolbar_button(
                icons::texture().size(18).into(),
                Message::ImportImageAsTxdRequested
            ),
            fonts::body(t::toolbar_image_as_txd()),
            tooltip::Position::Bottom,
        ),
        w::styled_tooltip(
            toolbar_button(
                icons::verdict_convert().size(18).into(),
                Message::BulkConvertRequested
            ),
            fonts::body(t::toolbar_convert_selection()),
            tooltip::Position::Bottom,
        ),
    ]
    .spacing(4)
    .padding(4)
    .align_y(Alignment::Center)
    .width(Length::Fill);

    Container::new(
        Row::new()
            .push(w::accent_bar(accent, 42.0))
            .push(toolbar)
            .width(Length::Fill)
            .align_y(Alignment::Center),
    )
    .height(Length::Fixed(42.0))
    .style(move |_| iced::widget::container::Style {
        background: Some(iced::Background::Color(bg)),
        ..Default::default()
    })
    .into()
}

/// Tab label for an archive. When another open archive shares the same
/// file name (III, VC and SA all ship `gta3.img`), the last two parent
/// folders are appended so the tabs stay distinguishable; the tooltip
/// carries the full path.
pub(crate) fn archive_tab_label(
    archive: &crate::archive::ArchiveInfo,
    archives: &[crate::archive::ArchiveInfo],
) -> String {
    let duplicated = archives
        .iter()
        .filter(|other| other.file_name == archive.file_name)
        .count()
        > 1;
    if !duplicated {
        return archive.file_name.clone();
    }
    let mut parts: Vec<String> = Vec::new();
    let mut cursor = archive.path.as_ref().and_then(|path| path.parent());
    while let Some(dir) = cursor {
        if parts.len() == 2 {
            break;
        }
        if let Some(name) = dir.file_name() {
            parts.push(name.to_string_lossy().to_string());
        }
        cursor = dir.parent();
    }
    if parts.is_empty() {
        return archive.file_name.clone();
    }
    parts.reverse();
    format!("{} · {}", archive.file_name, parts.join("\\"))
}

/// Cut a label to fit a tab width, appending an ellipsis. Iced's Text has
/// no ellipsis support in 0.14, so the budget is estimated from the tab
/// font's average glyph width.
/// Truncate `label` with an ellipsis so it fits `text_width` pixels at
/// the 14 px UI font. A 7.2 px average glyph width keeps call sites
/// cheap; proportional fonts only vary by a character either way.
fn ellipsize_in(label: &str, text_width: f32) -> String {
    const GLYPH_WIDTH: f32 = 7.2;
    let budget = ((text_width / GLYPH_WIDTH).floor() as usize).max(4);
    if label.chars().count() <= budget {
        return label.to_string();
    }
    let mut out: String = label.chars().take(budget - 1).collect();
    out.push('…');
    out
}

fn ellipsize(label: &str, width: f32) -> String {
    const HORIZONTAL_PADDING: f32 = 20.0;
    ellipsize_in(label, width - HORIZONTAL_PADDING)
}

/// Text width available to the Name cell for a given table width. The
/// row layout is 6 px padding per side, 8 px between the three cells,
/// Name at 6 of the 10 fill portions, and a 16 px icon plus its 6 px
/// spacer in front of the text.
fn name_column_text_width(table_width: f32) -> f32 {
    const ROW_PADDING: f32 = 12.0;
    const CELL_SPACING: f32 = 16.0;
    const NAME_CELL_OVERHEAD: f32 = 22.0;
    ((table_width - ROW_PADDING - CELL_SPACING) * 0.6 - NAME_CELL_OVERHEAD).max(24.0)
}

/// Divider after the tab strip: drag horizontally to resize the tabs.
fn tab_resize_grip() -> Element<'static, Message> {
    let bar = Container::new(
        Space::new()
            .width(Length::Fixed(3.0))
            .height(Length::Fixed(24.0)),
    )
    .style(|theme: &iced::Theme| iced::widget::container::Style {
        background: Some(theme.extended_palette().background.strong.color.into()),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 2.0.into(),
        },
        ..Default::default()
    });
    let padded = container(bar).padding(iced::Padding {
        top: 0.0,
        right: 4.0,
        bottom: 0.0,
        left: 4.0,
    });
    mouse_area(padded)
        .on_press(Message::TabResizeStarted)
        .interaction(iced::mouse::Interaction::ResizingHorizontally)
        .into()
}

pub fn build(app: &App) -> Element<'_, Message> {
    let design = app.design();
    let active_theme = app.theme();
    let active_palette = active_theme.extended_palette();
    let tab_surface = design.chrome();
    let page_bg = design.page();
    let empty_state_accent = active_palette.primary.base.color;
    let empty_state_surface = active_palette.background.strong.color;
    let empty_state_text = active_palette.background.base.text;
    let menubar = app.menubar();
    let toolbar = build_toolbar(design.accent(), design.chrome(), design.divider());

    let tab_bar: Element<'_, Message> = if app.editor.archives().is_empty() {
        Space::new().height(Length::Fixed(0.0)).into()
    } else {
        let selected = app.editor.selected_archive().unwrap_or(0);
        let tab_width = app.archive_tab_width.clamp(
            crate::config::ARCHIVE_TAB_WIDTH_MIN,
            crate::config::ARCHIVE_TAB_WIDTH_MAX,
        );
        let mut tab_rows = Vec::new();
        for (index, archive) in app.editor.archives().iter().enumerate() {
            let is_selected = index == selected;
            let display_name = archive_tab_label(archive, app.editor.archives());
            let label = if archive.dirty {
                format!("● {display_name}")
            } else {
                display_name
            };
            let label = ellipsize(&label, tab_width);
            let tab_pulse = app.archive_tab_selection_pulse(index);
            // `ellipsize` estimates glyph widths; a label it underestimates
            // (the dirty dot is wider than average) is clipped at the tab
            // edge instead of wrapping onto a second line.
            let tab = button(
                container(fonts::body(label).wrapping(iced::widget::text::Wrapping::None))
                    .clip(true),
            )
            .on_press(Message::SelectArchiveTab(index))
            .width(Length::Fixed(tab_width))
            .style(move |theme, status| {
                let mut style = if is_selected {
                    button::primary(theme, status)
                } else {
                    button::secondary(theme, status)
                };
                if is_selected
                    && tab_pulse > 0.0
                    && let Some(iced::Background::Color(background)) = style.background
                {
                    let background = iced::theme::palette::mix(
                        background,
                        theme.extended_palette().primary.strong.color,
                        tab_pulse * 0.38,
                    );
                    style.background = Some(background.into());
                    style.text_color = w::readable_text_color(background, style.text_color);
                }
                style
            });
            // Accent bar on the left of the active tab
            let tab: Element<'_, Message> = if is_selected {
                Row::new()
                    .push(w::accent_bar(design.accent(), 32.0))
                    .push(tab)
                    .align_y(Alignment::Center)
                    .into()
            } else {
                tab.into()
            };
            // The tooltip carries the full path so the folder suffix in
            // the label never has to be decoded by hovering guesses.
            let tab: Element<'_, Message> = match archive.path.as_ref() {
                Some(path) => w::styled_tooltip(
                    tab,
                    fonts::caption(path.display().to_string()),
                    tooltip::Position::Bottom,
                )
                .into(),
                None => tab,
            };
            tab_rows.push(
                mouse_area(tab)
                    .on_middle_press(Message::CloseArchiveTab(index))
                    .into(),
            );
        }
        let row = Row::with_children(tab_rows).spacing(4).padding(4);
        let row: Element<'_, Message> =
            if let Some(ripple) = app.ripple_visual(RippleTarget::ArchiveTab(selected)) {
                stack(vec![
                    row.into(),
                    interaction::ripple_overlay::<Message>(ripple)
                        .width(Length::Fill)
                        .height(Length::Fixed(40.0))
                        .into(),
                ])
                .width(Length::Fill)
                .height(Length::Fixed(40.0))
                .clip(true)
                .into()
            } else {
                row.into()
            };
        Container::new(
            Row::new()
                .push(row)
                .push(Space::new().width(Length::Fill))
                .push(tab_resize_grip())
                .align_y(Alignment::Center)
                .height(Length::Fixed(40.0)),
        )
        .width(Length::Fill)
        .height(Length::Fixed(40.0))
        .style(move |_| iced::widget::container::Style {
            background: Some(iced::Background::Color(tab_surface)),
            ..Default::default()
        })
        .into()
    };

    let body: Element<'_, Message> = if app.editor.archives().is_empty() {
        // Idle "breathing" on the hero icon: a slow scale + bob driven by the
        // animation ticker. Float renders through Iced's window-level overlay
        // layer, which paints above the modal stack — so whenever a dialog is
        // on screen the icon must fall back to a plain inline widget or it
        // would draw on top of the dialog.
        let modal_open = app.modal_open();
        let hero_icon: Element<'_, Message> = if app.config.motion_enabled && !modal_open {
            let phase = app.empty_state_phase * std::f32::consts::TAU;
            // Gentle idle drift: scale and bob are a quarter-turn out of
            // phase (circular motion) with a low amplitude, so the icon
            // floats instead of throbbing.
            Float::new(icons::archive().size(42).color(empty_state_accent))
                .scale(1.0 + phase.cos() * 0.018)
                .translate(move |_, _| Vector::new(0.0, phase.sin() * 1.4))
                .into()
        } else {
            icons::archive().size(42).color(empty_state_accent).into()
        };
        let pro_tip = crate::ui::app::EMPTY_STATE_PRO_TIPS
            .get(app.empty_state_tip_index)
            .copied()
            .unwrap_or(crate::ui::app::EMPTY_STATE_PRO_TIPS[0])();
        let pro_tip = container(
            column![
                iced::widget::text(t::pro_tip_label())
                    .size(16.0)
                    .font(fonts::INTER_BOLD),
                fonts::body_wrapped(pro_tip).align_x(iced::alignment::Horizontal::Center),
            ]
            .spacing(4)
            .width(Length::Fill)
            .align_x(Alignment::Center),
        )
        .width(Length::Fill)
        .max_width(560.0)
        .padding([10, 16])
        .style(move |_| iced::widget::container::Style {
            background: Some(iced::Background::Color(
                empty_state_surface.scale_alpha(0.20),
            )),
            text_color: Some(empty_state_text),
            border: Border {
                color: empty_state_accent.scale_alpha(0.38),
                width: 1.0,
                radius: 8.0.into(),
            },
            ..Default::default()
        });
        Container::new(
            column![
                Space::new().height(Length::Fill),
                hero_icon,
                Space::new().height(Length::Fixed(8.0)),
                fonts::display(t::empty_heading()),
                Space::new().height(Length::Fixed(8.0)),
                fonts::caption_wrapped(t::empty_drop_hint()),
                Space::new().height(Length::Fixed(18.0)),
                pro_tip,
                Space::new().height(Length::Fill),
            ]
            .align_x(Alignment::Center),
        )
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .into()
    } else {
        let show_search = app.config.show_search_bar;
        let search_strip: Option<Element<'_, Message>> = show_search.then(|| {
            // The label column is pinned so the text input's x position
            // is deterministic: SEARCH_DROPDOWN_X anchors the floating
            // dropdown under the input, not under the strip's left edge.
            let label = container(
                row![icons::search().size(15), fonts::header(t::search_label()),]
                    .spacing(8)
                    .align_y(Alignment::Center),
            )
            .width(Length::Fixed(SEARCH_LABEL_WIDTH))
            .align_y(Alignment::Center);
            let search_input = text_input("", &app.search)
                .id(iced::widget::Id::new("search_input"))
                .on_input(Message::SearchChanged)
                .width(Length::Fill);
            let mut search = row![
                mouse_area(label).on_press(Message::FocusSearchInput),
                search_input
            ]
            .spacing(8)
            .padding([6, 8])
            .height(Length::Fill)
            .align_y(Alignment::Center);
            // Trailing clear button: wipes the query and refocuses the
            // input. Only rendered when there is something to clear.
            if !app.search.is_empty() {
                let clear_icon = container(icons::close().size(14))
                    .width(Length::Fixed(20.0))
                    .height(Length::Fixed(20.0))
                    .center_x(Length::Fill)
                    .center_y(Length::Fill);
                let hover_bg = with_alpha(design.accent(), 0.22);
                search = search.push(
                    button(clear_icon)
                        .on_press(Message::ClearSearch)
                        .padding(0)
                        .width(Length::Fixed(22.0))
                        .height(Length::Fixed(22.0))
                        .style(move |theme, status| {
                            let highlighted =
                                matches!(status, button::Status::Hovered | button::Status::Pressed);
                            let palette = theme.extended_palette();
                            iced::widget::button::Style {
                                background: highlighted
                                    .then_some(iced::Background::Color(hover_bg)),
                                text_color: palette.background.base.text,
                                border: Border {
                                    color: Color::TRANSPARENT,
                                    width: 0.0,
                                    radius: 4.0.into(),
                                },
                                ..Default::default()
                            }
                        }),
                );
            }

            let search_bg = design.chrome();
            Container::new(search)
                .width(Length::Fill)
                .height(Length::Fixed(SEARCH_STRIP_HEIGHT))
                .style(move |_| iced::widget::container::Style {
                    background: Some(iced::Background::Color(search_bg)),
                    ..Default::default()
                })
                .into()
        });

        let pane_surface = design.surface();
        let split_divider = design.divider();
        let split_accent = design.accent();
        let main_row = pane_grid(&app.panes, move |_pane, state, _is_maximized| {
            let content: Element<'_, Message> = match state {
                Pane::Table => app.build_entry_table(),
                Pane::Info => app.build_info_panel(),
            };
            pane_grid::Content::new(
                Container::new(content)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .style(move |_| iced::widget::container::Style {
                        background: Some(iced::Background::Color(pane_surface)),
                        ..Default::default()
                    }),
            )
        })
        .on_resize(PANE_SPLIT_RESIZE_LEEWAY, Message::PaneResized)
        .spacing(5)
        .style(move |_| pane_grid::Style {
            hovered_region: pane_grid::Highlight {
                background: iced::Background::Color(Color::TRANSPARENT),
                border: iced::Border {
                    color: Color::TRANSPARENT,
                    width: 0.0,
                    radius: 0.0.into(),
                },
            },
            hovered_split: pane_grid::Line {
                color: split_divider,
                width: 3.0,
            },
            picked_split: pane_grid::Line {
                color: split_accent,
                width: 3.0,
            },
        })
        .height(Length::Fill);

        match search_strip {
            Some(strip) => {
                let open = app.predictions_open();
                let (accent, surface, divider) =
                    (design.accent(), design.surface(), design.divider());
                // The Float is an overlay child of the workspace stack:
                // it renders above the pane grid at the translated
                // position and still receives clicks there, while the
                // grid below keeps its exact layout. The stack + Float
                // are ALWAYS present (the card is an empty placeholder
                // when closed) so toggling predictions never reshapes
                // the widget tree — reshaping would drop the text
                // input's focus state.
                let dropdown = Float::new(responsive(move |size| {
                    if open {
                        search_prediction_dropdown(
                            app,
                            size.width - SEARCH_DROPDOWN_X,
                            accent,
                            surface,
                            divider,
                        )
                    } else {
                        container(column![]).into()
                    }
                }))
                .translate(move |bounds, viewport| {
                    if !open {
                        return Vector::ZERO;
                    }
                    // Anchor just below the search strip and inside
                    // the window on short viewports.
                    let y = if bounds.height + SEARCH_STRIP_HEIGHT > viewport.height {
                        (viewport.height - bounds.height).max(0.0)
                    } else {
                        SEARCH_STRIP_HEIGHT
                    };
                    Vector::new(SEARCH_DROPDOWN_X, y)
                });
                stack(vec![column![strip, main_row].into(), dropdown.into()]).into()
            }
            None => main_row.into(),
        }
    };

    let status = app.build_status_bar();
    let base = column![
        menubar,
        w::hairline(design.divider()),
        toolbar,
        w::hairline(design.divider()),
        tab_bar,
        w::hairline(design.divider()),
        body,
        w::hairline(design.divider()),
        status,
    ]
    .spacing(0)
    .width(Length::Fill)
    .height(Length::Fill);

    let overlays: Vec<Element<'_, Message>> = vec![
        build_about(app),
        build_welcome(app),
        build_unsupported(app),
        build_folder_import(app),
        build_import_preflight(app),
        build_import_duplicates(app),
        build_save_report(app),
        build_unsaved_dialog(app),
        build_update_status(app),
        build_sort_manager(app),
        build_compare_dialog(app),
        build_toast_overlay(app),
        build_validator_popup(app),
        build_replace_dialog(app),
        build_new_txd_dialog(app),
        build_bulk_dialog(app),
        build_texture_fullscreen(app),
        build_quit_fade(app),
    ]
    .into_iter()
    .flatten()
    .collect();

    // Keep the root widget shape stable while overlays appear and disappear.
    // Changing from `Container(base)` to `Stack(base, overlay...)` makes Iced
    // recreate the whole state tree because their tags differ. That silently
    // resets every nested Scrollable and also destroys the native
    // Scrollable::AutoScrolling interaction whenever a toast is shown or
    // dismissed. The base layer must therefore always occupy stack slot 0;
    // transient notifications can be appended without moving it.
    let mut layers: Vec<Element<'_, Message>> = vec![
        Container::new(base)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(move |_| iced::widget::container::Style {
                background: Some(iced::Background::Color(page_bg)),
                ..Default::default()
            })
            .into(),
    ];
    layers.extend(overlays);
    if app.modal_controls_visible() {
        layers.push(crate::ui::title_bar::modal_controls(
            &design,
            app.window_maximized(),
            Message::WindowChrome,
        ));
    }
    // Topmost so dialogs never block resizing; a maximized window has no
    // edges to drag.
    if !app.window_maximized() {
        layers.push(crate::ui::title_bar::resize_edges(Message::WindowChrome));
    }
    w::file_drop_catcher(
        stack(layers).width(Length::Fill).height(Length::Fill),
        Message::FilesDropped,
    )
}

fn build_about(app: &App) -> Option<Element<'_, Message>> {
    if !app.show_about {
        return None;
    }

    let about_content = column![
        logo_element(),
        Space::new().height(Length::Fixed(8.0)),
        fonts::body(t::about_body(env!("CARGO_PKG_VERSION")))
            .width(Length::Fill)
            .align_x(iced::alignment::Horizontal::Center),
        Space::new().height(Length::Fixed(8.0)),
        row![
            button(w::icon_label(
                icons::external_viewer().size(14),
                fonts::body(t::about_visit_repository()),
            ))
            .on_press(Message::VisitRepository)
            .style(button::primary),
            button(w::icon_label(
                icons::close().size(14),
                fonts::body(t::button_close())
            ))
            .on_press(Message::HideAbout),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    ]
    .spacing(6)
    .width(Length::Fill)
    .align_x(Alignment::Center);

    Some(modal_box(
        t::dialog_about_title(),
        container(about_content)
            .width(Length::Fixed(400.0))
            .align_x(iced::alignment::Horizontal::Center),
    ))
}

fn build_welcome(app: &App) -> Option<Element<'_, Message>> {
    if !app.show_welcome {
        return None;
    }
    Some(modal_box(
        t::dialog_welcome_title(),
        column![
            container(logo_element())
                .width(Length::Fixed(350.0))
                .align_x(iced::alignment::Horizontal::Center),
            Space::new().height(Length::Fixed(8.0)),
            fonts::display(t::welcome_heading(
                crate::ui::theme::APP_NAME,
                env!("CARGO_PKG_VERSION"),
            )),
            fonts::body_wrapped(t::welcome_tagline()),
            Space::new().height(Length::Fixed(8.0)),
            checkbox(app.welcome_persist)
                .label(t::welcome_dont_show())
                .on_toggle(Message::ToggleWelcomePersist),
            checkbox(!app.config.update_check_enabled)
                .label(t::welcome_disable_updates())
                .on_toggle(Message::ToggleUpdateDisabled),
            Space::new().height(Length::Fixed(8.0)),
            button(fonts::strong(t::welcome_get_started()))
                .on_press(Message::HideWelcome)
                .style(button::primary),
        ]
        .spacing(6),
    ))
}

fn build_unsupported(app: &App) -> Option<Element<'_, Message>> {
    let path = app.show_unsupported.clone()?;
    Some(modal_box(
        t::dialog_unsupported_title(),
        column![
            fonts::body_wrapped(t::unsupported_body()),
            fonts::caption_wrapped(t::unsupported_path(path.display().to_string())),
            fonts::caption_wrapped(t::unsupported_supported()),
            Space::new().height(Length::Fixed(8.0)),
            button(fonts::body(t::button_close())).on_press(Message::HideUnsupported),
        ]
        .spacing(6),
    ))
}

/// Pre-save report: what the archive contains relative to its target,
/// shown only when something needs a decision. The save itself stays
/// verbatim - this dialog blocks nothing but the write.
#[derive(Clone, PartialEq, Eq)]
struct FormatOption {
    format: crate::compat::encode::EncodeFormat,
    label: String,
}

impl std::fmt::Display for FormatOption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.label)
    }
}

fn format_options_for(app: &App, archive_index: usize) -> Vec<FormatOption> {
    let Some(archive) = app.editor.archives().get(archive_index) else {
        return Vec::new();
    };
    let Some(target_id) = archive.target_game else {
        return Vec::new();
    };
    let Ok(target) = crate::compat::convert::writable_target(target_id) else {
        return Vec::new();
    };
    crate::compat::convert::format_choices(target, &archive.file_name)
        .into_iter()
        .map(|choice| FormatOption {
            format: choice.format,
            label: if choice.native {
                t::format_option_native(choice.format.label())
            } else {
                t::format_option_opt_in(choice.format.label())
            },
        })
        .collect()
}

fn format_note_for(
    app: &App,
    archive_index: usize,
    format: crate::compat::encode::EncodeFormat,
) -> String {
    let Some(archive) = app.editor.archives().get(archive_index) else {
        return String::new();
    };
    let Some(target_id) = archive.target_game else {
        return String::new();
    };
    let Ok(target) = crate::compat::convert::writable_target(target_id) else {
        return String::new();
    };
    crate::compat::convert::format_choices(target, &archive.file_name)
        .into_iter()
        .find(|choice| choice.format == format)
        .map(|choice| choice.note)
        .unwrap_or_default()
}

fn plan_warnings(warnings: &[String]) -> Element<'_, Message> {
    let mut list = Column::new().spacing(3).width(Length::Fill);
    for warning in warnings.iter().take(6) {
        list = list.push(
            fonts::caption_wrapped(warning.clone()).color(compat_verdict_accent(
                crate::compat::games::Verdict::LossyConvertible,
            )),
        );
    }
    list.into()
}

fn preview_column(
    title: &str,
    handle: image::Handle,
    image_width: u32,
    image_height: u32,
) -> Element<'static, Message> {
    let snapshot = crate::ui::app::TextureSnapshot {
        handle: handle.clone(),
        width: image_width,
        height: image_height,
        label: title.to_string(),
    };
    let expand = w::styled_tooltip(
        button(
            icons::expand()
                .size(13)
                .width(Length::Fill)
                .height(Length::Fill)
                .center(),
        )
        .on_press(Message::OpenTextureFullscreen(snapshot))
        .width(Length::Fixed(26.0))
        .height(Length::Fixed(26.0))
        .padding(0.0)
        .style(animation_subtle_button_style),
        fonts::caption(t::preview_full_quality()),
        tooltip::Position::Left,
    );
    let framed = container(stack![
        image(handle)
            .content_fit(iced::ContentFit::Contain)
            .width(Length::Fill)
            .height(Length::Fixed(180.0)),
        container(expand)
            .width(Length::Fill)
            .height(Length::Fixed(180.0))
            .align_x(Alignment::End)
            .align_y(Alignment::Start)
            .padding(4),
    ])
    .width(Length::Fixed(180.0))
    .height(Length::Fixed(180.0))
    .style(|theme: &iced::Theme| container::Style {
        background: Some(iced::Background::Color(
            theme.extended_palette().background.weak.color,
        )),
        border: Border {
            color: theme.extended_palette().background.strong.color,
            width: 1.0,
            radius: 4.0.into(),
        },
        ..Default::default()
    });
    container(
        column![fonts::caption(title.to_string()), framed]
            .spacing(4)
            .width(Length::Fixed(180.0)),
    )
    .into()
}

/// Fullscreen texture preview opened from a converter dialog: the untouched
/// full-resolution pixels on a translucent backdrop, with the same pan/zoom
/// navigation the texture tab uses (scroll to zoom, LMB/MMB drag to pan).
/// Escape or the shrink button closes it.
fn build_texture_fullscreen(app: &App) -> Option<Element<'_, Message>> {
    let snapshot = app.texture_fullscreen.as_ref()?;
    let viewport = canvas(crate::ui::texture_preview::TextureViewport {
        handle: snapshot.handle.clone(),
        image_width: snapshot.width,
        image_height: snapshot.height,
        render_image: true,
        show_grid: false,
        grid_divisions: 0,
        show_uv: false,
        uv_triangles: Vec::new(),
    })
    .width(Length::Fill)
    .height(Length::Fill);
    let layer = container(
        column![
            row![
                fonts::caption(t::preview_full_quality_title(snapshot.label.as_str())),
                Space::new().width(Length::Fill),
                fonts::caption(t::preview_navigation_hint()),
                button(
                    icons::shrink()
                        .size(14)
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .center(),
                )
                .on_press(Message::CloseTextureFullscreen)
                .width(Length::Fixed(28.0))
                .height(Length::Fixed(28.0))
                .padding(0.0)
                .style(animation_subtle_button_style),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            container(viewport)
                .width(Length::Fill)
                .height(Length::Fill)
                .style(|theme: &iced::Theme| container::Style {
                    background: Some(iced::Background::Color(
                        theme.extended_palette().background.weak.color,
                    )),
                    border: Border {
                        color: theme.extended_palette().background.strong.color,
                        width: 1.0,
                        radius: 4.0.into(),
                    },
                    ..Default::default()
                }),
        ]
        .spacing(8)
        .width(Length::Fill)
        .height(Length::Fill)
        .max_width(900.0)
        .align_x(Alignment::Center)
        .padding(12),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    // The content column clamps to its max_width; this centers the clamped
    // column inside the translucent backdrop.
    .align_x(iced::alignment::Horizontal::Center)
    .style(|_theme: &iced::Theme| iced::widget::container::Style {
        // 75%-opaque black: the interface stays faintly visible behind the
        // fullscreen preview.
        background: Some(iced::Background::Color(Color::from_rgba(
            0.0, 0.0, 0.0, 0.75,
        ))),
        ..Default::default()
    });
    // Presses on the canvas are captured by the pan/zoom program, so the
    // click-to-close here only fires on the frame around it; uncaptured
    // wheel scrolls are swallowed so the table behind cannot scroll.
    Some(opaque(
        mouse_area(layer)
            .on_press(Message::CloseTextureFullscreen)
            .on_scroll(|_| Message::Noop),
    ))
}

/// Replace-texture dialog: format picker, warnings, before/after.
fn build_replace_dialog(app: &App) -> Option<Element<'_, Message>> {
    let state = app.pending_replace.as_ref()?;
    let options = format_options_for(app, state.archive_index);
    let selected = options
        .iter()
        .find(|option| option.format == state.chooser)
        .cloned();
    let note = format_note_for(app, state.archive_index, state.chooser);
    let mut body = Column::new().spacing(6).width(Length::Fill);
    body = body.push(fonts::body_wrapped(t::replace_summary(
        state.texture_name.as_str(),
        state.source_name.as_str(),
        state.plan.0.width,
        state.plan.0.height,
    )));
    body = body.push(fonts::caption_wrapped(t::dialog_target_archive(
        state.target.display,
        state.archive_name.as_str(),
    )));
    body = body.push(
        row![
            fonts::header(t::field_format()),
            iced::widget::pick_list(options, selected, |option| {
                Message::ReplaceFormatChanged(option.format)
            })
            .width(Length::Fixed(280.0)),
        ]
        .spacing(6)
        .align_y(Alignment::Center),
    );
    body = body.push(fonts::caption_wrapped(note));
    if state.chooser.is_dxt() {
        body = body.push(
            checkbox(state.high_quality)
                .label(t::dxt_high_quality())
                .on_toggle(Message::ReplaceHighQualityToggled),
        );
    }
    body = body.push(
        row![
            preview_column(
                &t::preview_current(),
                state.before_handle.clone(),
                state.before_dims.0,
                state.before_dims.1,
            ),
            preview_column(
                &t::preview_after(),
                state.after_handle.clone(),
                state.plan.0.width,
                state.plan.0.height,
            ),
        ]
        .spacing(10),
    );
    body = body.push(plan_warnings(&state.plan.0.warnings));
    body = body.push(fonts::caption_wrapped(t::replace_override_note()));
    body = body.push(Space::new().height(Length::Fixed(8.0)));
    let confirm: Element<'_, Message> = if state.planning {
        button(fonts::body(t::button_planning())).into()
    } else {
        button(fonts::strong(t::replace_confirm()))
            .on_press(Message::ReplaceConfirmed)
            .style(button::primary)
            .into()
    };
    body = body.push(
        row![
            confirm,
            button(fonts::body(t::button_cancel())).on_press(Message::ReplaceCancelled)
        ]
        .spacing(8),
    );
    Some(modal_box(
        t::dialog_replace_title(),
        container(body).width(Length::Fixed(420.0)),
    ))
}

/// New-TXD dialog: name, format picker, warnings, preview.
fn build_new_txd_dialog(app: &App) -> Option<Element<'_, Message>> {
    let state = app.pending_new_txd.as_ref()?;
    let options = format_options_for(app, state.archive_index);
    let selected = options
        .iter()
        .find(|option| option.format == state.chooser)
        .cloned();
    let note = format_note_for(app, state.archive_index, state.chooser);
    let mut body = Column::new().spacing(6).width(Length::Fill);
    body = body.push(fonts::body_wrapped(t::new_txd_summary(
        state.source_name.as_str(),
        state.plan.0.width,
        state.plan.0.height,
    )));
    body = body.push(fonts::caption_wrapped(t::dialog_target(
        state.target.display,
    )));
    body = body.push(
        row![
            fonts::header(t::field_name()),
            text_input(&t::new_txd_name_placeholder(), &state.texture_name)
                .on_input(Message::NewTxdNameChanged)
                .width(Length::Fixed(260.0)),
            fonts::caption(".txd"),
        ]
        .spacing(6)
        .align_y(Alignment::Center),
    );
    body = body.push(
        row![
            fonts::header(t::field_format()),
            iced::widget::pick_list(options, selected, |option| {
                Message::NewTxdFormatChanged(option.format)
            })
            .width(Length::Fixed(280.0)),
        ]
        .spacing(6)
        .align_y(Alignment::Center),
    );
    body = body.push(fonts::caption_wrapped(note));
    if state.chooser.is_dxt() {
        body = body.push(
            checkbox(state.high_quality)
                .label(t::dxt_high_quality())
                .on_toggle(Message::NewTxdHighQualityToggled),
        );
    }
    // Centered inline preview (a cheap downscaled copy) with a fullscreen
    // button; the fullscreen layer shows the untouched full-resolution
    // pixels straight from the dialog state.
    let expand = w::styled_tooltip(
        button(
            icons::expand()
                .size(14)
                .width(Length::Fill)
                .height(Length::Fill)
                .center(),
        )
        .on_press(Message::OpenTextureFullscreen(TextureSnapshot {
            handle: state.after_handle.clone(),
            width: state.plan.0.width,
            height: state.plan.0.height,
            label: format!(
                "{} ({}x{})",
                state.source_name, state.plan.0.width, state.plan.0.height
            ),
        }))
        .width(Length::Fixed(28.0))
        .height(Length::Fixed(28.0))
        .padding(0.0)
        .style(animation_subtle_button_style),
        fonts::caption(t::preview_full_quality()),
        tooltip::Position::Left,
    );
    body = body.push(
        container(stack![
            image(state.preview_handle.clone())
                .content_fit(iced::ContentFit::Contain)
                .width(Length::Fill)
                .height(Length::Fixed(220.0)),
            container(expand)
                .width(Length::Fill)
                .height(Length::Fixed(220.0))
                .align_x(Alignment::End)
                .align_y(Alignment::Start)
                .padding(6),
        ])
        .width(Length::Fill)
        .height(Length::Fixed(220.0))
        .style(|theme: &iced::Theme| container::Style {
            background: Some(iced::Background::Color(
                theme.extended_palette().background.weak.color,
            )),
            border: Border {
                color: theme.extended_palette().background.strong.color,
                width: 1.0,
                radius: 4.0.into(),
            },
            ..Default::default()
        }),
    );
    body = body.push(plan_warnings(&state.plan.0.warnings));
    body = body.push(Space::new().height(Length::Fixed(8.0)));
    let confirm: Element<'_, Message> = if state.planning {
        button(fonts::body(t::button_planning())).into()
    } else {
        button(fonts::strong(t::new_txd_confirm()))
            .on_press(Message::NewTxdConfirmed)
            .style(button::primary)
            .into()
    };
    body = body.push(
        row![
            confirm,
            button(fonts::body(t::button_cancel())).on_press(Message::NewTxdCancelled)
        ]
        .spacing(8),
    );
    Some(modal_box(
        t::dialog_new_txd_title(),
        container(body).width(Length::Fixed(420.0)),
    ))
}

/// Bulk-conversion dialog: what will change, then apply.
fn build_bulk_dialog(app: &App) -> Option<Element<'_, Message>> {
    let state = app.pending_bulk.as_ref()?;
    let mut total_textures = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut list = Column::new().spacing(3).width(Length::Fill);
    for (index, entry) in state.entries.iter().enumerate() {
        total_textures += entry.textures.len();
        skipped += entry.skipped_native;
        failed += entry.failed;
        if index < 10 {
            let formats: std::collections::BTreeSet<&str> = entry
                .textures
                .iter()
                .map(|(_, _, plan)| plan.0.format_label.as_str())
                .collect();
            list = list.push(fonts::caption_wrapped(t::bulk_entry(
                entry.file_name.as_str(),
                entry.textures.len(),
                formats.into_iter().collect::<Vec<_>>().join(", "),
            )));
        }
    }
    if state.entries.len() > 10 {
        list = list.push(fonts::caption(t::bulk_more_entries(
            state.entries.len() - 10,
        )));
    }
    let mut body = Column::new().spacing(6).width(Length::Fill);
    body = body.push(fonts::body_wrapped(t::bulk_summary(
        total_textures,
        state.entries.len(),
        state.source_label.as_str(),
    )));
    if skipped > 0 || failed > 0 {
        body = body.push(fonts::caption_wrapped(t::bulk_skipped(skipped, failed)));
    }
    if state.ignored_non_txd > 0 {
        body = body.push(fonts::caption_wrapped(t::bulk_ignored(
            state.ignored_non_txd,
        )));
    }
    body = body.push(
        Scrollable::new(list)
            .height(Length::Fixed(150.0))
            .width(Length::Fill),
    );
    body = body.push(fonts::caption_wrapped(t::bulk_verbatim_note()));
    body = body.push(Space::new().height(Length::Fixed(8.0)));
    body = body.push(
        row![
            button(fonts::strong(t::button_convert()))
                .on_press(Message::BulkConvertConfirmed)
                .style(button::primary),
            button(fonts::body(t::button_cancel())).on_press(Message::BulkConvertCancelled),
        ]
        .spacing(8),
    );
    Some(modal_box(
        t::dialog_bulk_title(),
        container(body).width(Length::Fixed(460.0)),
    ))
}

/// Entry-list comparison dialog. The file read happens on a blocking worker;
/// this view deliberately keeps the same modal card while it is in flight so
/// the workspace layout and its scroll state remain untouched.
fn build_compare_dialog(app: &App) -> Option<Element<'_, Message>> {
    let state = app.compare_state.as_ref()?;
    let mut body = Column::new().spacing(6).width(Length::Fill);

    if let Some(report) = state.report.as_ref() {
        let manifest = state.manifest.as_ref()?;
        body = body.push(fonts::caption_wrapped(t::compare_manifest(
            state.target.manifest_path.display().to_string(),
        )));
        body = body.push(fonts::body_wrapped(t::compare_archive(
            state.target.archive_name.as_str(),
            report.archive_entry_count,
        )));
        body = body.push(fonts::caption_wrapped(t::compare_stats(
            report.manifest_entry_count,
            report.unique_manifest_count,
            report.matched_count,
            report.missing.len(),
            report.unique_missing_count,
        )));
        body = body.push(
            checkbox(state.case_sensitive)
                .label(t::compare_case_sensitive())
                .on_toggle(Message::CompareCaseSensitivityToggled),
        );
        body = body.push(
            checkbox(state.show_archive_only)
                .label(t::compare_show_archive_only())
                .on_toggle(Message::CompareShowArchiveOnlyToggled),
        );

        if report.duplicate_manifest_count > 0 || manifest.ignored_blank_lines > 0 {
            let mut details = Vec::new();
            if report.duplicate_manifest_count > 0 {
                details.push(t::compare_duplicate_lines(report.duplicate_manifest_count));
            }
            if manifest.ignored_blank_lines > 0 {
                details.push(t::compare_blank_lines(manifest.ignored_blank_lines));
            }
            body = body.push(fonts::caption_wrapped(details.join(" · ")));
        }

        let mut results = Column::new().spacing(4).width(Length::Fill);
        results = results.push(fonts::strong(t::compare_missing_heading(
            report.missing.len(),
        )));
        if report.missing.is_empty() {
            results = results.push(fonts::caption(t::compare_no_missing()));
        } else {
            for name in report.missing.iter().take(500) {
                results = results.push(fonts::caption_wrapped(name.clone()));
            }
            if report.missing.len() > 500 {
                results = results.push(fonts::caption_wrapped(t::compare_more_missing(
                    report.missing.len() - 500,
                )));
            }
        }
        if state.show_archive_only {
            results = results.push(Space::new().height(Length::Fixed(6.0)));
            results = results.push(fonts::strong(t::compare_archive_only_heading(
                report.archive_only.len(),
            )));
            if report.archive_only.is_empty() {
                results = results.push(fonts::caption(t::compare_no_archive_only()));
            } else {
                for name in report.archive_only.iter().take(500) {
                    results = results.push(fonts::caption_wrapped(name.clone()));
                }
                if report.archive_only.len() > 500 {
                    results = results.push(fonts::caption_wrapped(t::compare_more_archive_only(
                        report.archive_only.len() - 500,
                    )));
                }
            }
        }
        body = body.push(
            Scrollable::new(results)
                .height(Length::Fixed(260.0))
                .width(Length::Fill),
        );

        let mut copy = button(fonts::body(t::compare_copy_missing()));
        if !report.missing.is_empty() {
            copy = copy.on_press(Message::CopyCompareMissing);
        }
        body = body.push(
            row![
                copy,
                button(fonts::body(t::button_close())).on_press(Message::CloseCompare),
            ]
            .spacing(8),
        );
    } else {
        body = body.push(
            container(
                column![
                    canvas::Canvas::new(LoadingSpinner::new(app.compare_phase))
                        .width(Length::Fixed(48.0))
                        .height(Length::Fixed(48.0)),
                    fonts::header(t::compare_running_heading()),
                    fonts::caption_wrapped(t::compare_running_body(
                        state.target.manifest_path.display().to_string(),
                        state.target.archive_name.as_str(),
                    )),
                    button(fonts::body(t::button_cancel())).on_press(Message::CloseCompare),
                ]
                .spacing(8)
                .align_x(Alignment::Center),
            )
            .width(Length::Fill)
            .align_x(Alignment::Center),
        );
    }

    Some(modal_box(
        t::dialog_compare_title(),
        container(body).width(Length::Fixed(440.0)),
    ))
}

fn build_save_report(app: &App) -> Option<Element<'_, Message>> {
    let pending = app.pending_save.as_ref()?;
    let issue = pending.issue.as_ref()?;
    let target = app
        .resolve_archive_target(&pending.target)
        .and_then(|index| app.editor.archives().get(index))
        .and_then(|archive| archive.target_game)
        .and_then(crate::compat::games::profile_by_id)
        .map(|game| game.display.to_string())
        .unwrap_or_else(t::target_unset);

    let mut body = Column::new().spacing(6).width(Length::Fill);
    body = body.push(fonts::body_wrapped(t::save_check_summary(
        issue.textures,
        issue.entry_count,
        target.as_str(),
    )));
    body = body.push(fonts::caption_wrapped(t::save_check_counts(
        issue.fine,
        issue.convertible,
        issue.incompatible,
        issue.unknown,
    )));

    if let Some(note) = &issue.container_note {
        body = body.push(
            fonts::body_wrapped(t::save_check_container(note.to_string())).color(
                compat_verdict_accent(crate::compat::games::Verdict::Unsupported),
            ),
        );
    }

    if !issue.anomalies.is_empty() {
        let mut list = Column::new().spacing(3).width(Length::Fill);
        for (code, count, example) in issue.anomalies.iter().take(8) {
            list = list.push(fonts::caption_wrapped(t::save_check_anomaly(
                code.to_string(),
                count.to_string(),
                example.to_string(),
            )));
        }
        body = body.push(Space::new().height(Length::Fixed(4.0)));
        body = body.push(fonts::strong(t::save_check_broken_headers()));
        body = body.push(list);
    }
    if issue.warnings > 0 {
        body = body.push(fonts::caption_wrapped(t::save_check_warnings(
            issue.warnings,
        )));
    }

    let repairing = pending.fix && issue.has_fixable();
    if issue.has_fixable() {
        body = body.push(
            checkbox(pending.fix)
                .label(t::save_check_repair(issue.fixable_reports))
                .on_toggle(Message::SaveCheckFixToggled),
        );
    }
    body = body.push(Space::new().height(Length::Fixed(4.0)));
    body = body.push(fonts::caption_wrapped(if repairing {
        t::save_check_repair_note()
    } else {
        t::save_check_verbatim_note()
    }));
    body = body.push(Space::new().height(Length::Fixed(8.0)));
    body = body.push(
        row![
            button(fonts::body(if repairing {
                t::save_check_fix_and_save()
            } else {
                t::save_check_save_anyway()
            }))
            .on_press(Message::SaveCheckConfirmed)
            .style(button::primary),
            button(fonts::body(t::button_cancel())).on_press(Message::SaveCheckCancelled),
        ]
        .spacing(8),
    );

    Some(modal_box(
        t::dialog_save_check_title(),
        container(body).width(Length::Fixed(480.0)),
    ))
}

/// Unsaved-changes guard: shown when closing a dirty archive or quitting
/// with dirty archives open. The files on disk are untouched either way;
/// the dialog only protects the in-memory edits.
fn build_unsaved_dialog(app: &App) -> Option<Element<'_, Message>> {
    let pending = app.pending_close?;
    match pending {
        crate::ui::app::PendingClose::Archive(index) => {
            let archive = app.editor.archives().get(index)?;
            let body = column![
                fonts::body_wrapped(t::unsaved_archive(archive.file_name.as_str())),
                fonts::caption_wrapped(t::unsaved_archive_note()),
                Space::new().height(Length::Fixed(8.0)),
                row![
                    button(fonts::strong(t::button_save()))
                        .on_press(Message::CloseGuardSave)
                        .style(button::primary),
                    button(fonts::body(t::button_discard())).on_press(Message::CloseGuardDiscard),
                    button(fonts::body(t::button_cancel())).on_press(Message::CloseGuardCancel),
                ]
                .spacing(8),
            ]
            .spacing(6)
            .width(Length::Fill);
            Some(modal_box(
                t::dialog_unsaved_title(),
                container(body).width(Length::Fixed(440.0)),
            ))
        }
        crate::ui::app::PendingClose::Window(_) => {
            let dirty: Vec<String> = app
                .editor
                .archives()
                .iter()
                .filter(|archive| archive.dirty)
                .map(|archive| archive.file_name.clone())
                .collect();
            let body = column![
                fonts::body_wrapped(t::unsaved_window(dirty.len(), dirty.join(", "))),
                fonts::caption_wrapped(t::unsaved_window_note()),
                Space::new().height(Length::Fixed(8.0)),
                row![
                    button(fonts::strong(t::unsaved_discard_and_quit()))
                        .on_press(Message::CloseGuardDiscard)
                        .style(button::primary),
                    button(fonts::body(t::button_cancel())).on_press(Message::CloseGuardCancel),
                ]
                .spacing(8),
            ]
            .spacing(6)
            .width(Length::Fill);
            Some(modal_box(
                t::dialog_unsaved_title(),
                container(body).width(Length::Fixed(440.0)),
            ))
        }
    }
}

/// Pre-flight import dialog: lists the files whose formats the target
/// engine cannot consume and lets the user import anyway or cancel.
fn build_import_preflight(app: &App) -> Option<Element<'_, Message>> {
    let pending = app.pending_import.as_ref()?;
    let target = app
        .resolve_archive_target(&pending.target)
        .and_then(|index| app.editor.archives().get(index))
        .and_then(|archive| archive.target_game)
        .and_then(crate::compat::games::profile_by_id)
        .map(|game| game.display.to_string())
        .unwrap_or_else(t::target_unset_selected);

    let flagged = pending.flagged();
    let total_files = pending.paths.len();
    let incompatible: usize = flagged.iter().map(|check| check.incompatible()).sum();
    let unknown: usize = flagged.iter().map(|check| check.unknown()).sum();
    let mut lines = Column::new().spacing(4).width(Length::Fill);
    for check in flagged.iter().take(12) {
        let detail = check
            .offenders
            .first()
            .map(|(name, verdict, note)| {
                if note.is_empty() {
                    t::import_check_offender(name.to_string(), verdict.display_label())
                } else {
                    t::import_check_offender_note(
                        name.to_string(),
                        verdict.display_label(),
                        note.to_string(),
                    )
                }
            })
            .unwrap_or_default();
        lines = lines.push(
            column![
                fonts::strong(check.file_name.clone())
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph),
                fonts::caption_wrapped(t::import_check_file(check.textures, detail)),
            ]
            .spacing(1),
        );
    }
    if flagged.len() > 12 {
        lines = lines.push(fonts::caption(t::import_check_more(flagged.len() - 12)));
    }

    let body = column![
        fonts::body_wrapped(t::import_check_summary(
            flagged.len(),
            total_files,
            target.as_str(),
            incompatible,
            unknown,
        )),
        Space::new().height(Length::Fixed(4.0)),
        lines,
        Space::new().height(Length::Fixed(4.0)),
        fonts::caption_wrapped(t::import_check_note()),
        Space::new().height(Length::Fixed(8.0)),
        row![
            button(
                fonts::body(t::import_check_import_anyway()).color(compat_verdict_accent(
                    crate::compat::games::Verdict::Unsupported
                ))
            )
            .on_press(Message::ImportCheckConfirmed)
            .style(button::primary),
            button(fonts::body(t::import_check_cancel())).on_press(Message::ImportCheckCancelled),
        ]
        .spacing(8),
    ]
    .spacing(4)
    .width(Length::Fill);

    Some(modal_box(
        t::dialog_import_check_title(),
        container(body).width(Length::Fixed(460.0)),
    ))
}

/// Size text matching the entry table, which lists whole KB for the
/// sector-sized entries an archive stores.
fn listed_size_label(bytes: u64) -> String {
    if bytes.is_multiple_of(1024) {
        t::table_size_kb(bytes / 1024)
    } else {
        crate::ui::app::format_byte_count(bytes)
    }
}

fn size_change_label(existing: u64, incoming: u64) -> String {
    match incoming.cmp(&existing) {
        std::cmp::Ordering::Equal => t::import_duplicates_same_size(),
        std::cmp::Ordering::Greater => format!("+{}", listed_size_label(incoming - existing)),
        std::cmp::Ordering::Less => format!("\u{2212}{}", listed_size_label(existing - incoming)),
    }
}

/// Duplicate-names dialog: some imported files are named like entries
/// already in the archive (or like each other), and the games load
/// entries by name. Each file is ticked to replace its entry or unticked
/// to be skipped, with both sizes shown to tell the versions apart.
fn build_import_duplicates(app: &App) -> Option<Element<'_, Message>> {
    const ROW_HEIGHT: f32 = 44.0;
    const LIST_MAX_HEIGHT: f32 = 300.0;
    let pending = app.pending_duplicates.front()?;
    let conflicts = &pending.conflicts;
    let replacing = conflicts.iter().filter(|conflict| conflict.replace).count();

    let mut rows = Column::new().spacing(6).width(Length::Fill);
    for (index, conflict) in conflicts.iter().enumerate() {
        let sizes = t::import_duplicates_sizes(
            listed_size_label(conflict.existing_bytes),
            listed_size_label(conflict.incoming_bytes),
            size_change_label(conflict.existing_bytes, conflict.incoming_bytes),
        );
        rows = rows.push(
            row![
                checkbox(conflict.replace)
                    .on_toggle(move |replace| Message::ToggleImportDuplicate { index, replace }),
                column![
                    fonts::strong(conflict.name.as_str())
                        .wrapping(iced::widget::text::Wrapping::WordOrGlyph),
                    fonts::caption_wrapped(sizes),
                ]
                .spacing(1)
                .width(Length::Fill),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        );
    }
    let list_height = (conflicts.len() as f32 * ROW_HEIGHT).min(LIST_MAX_HEIGHT);

    let mut body = Column::new()
        .spacing(4)
        .width(Length::Fill)
        .push(fonts::body_wrapped(t::import_duplicates_intro(
            conflicts.len(),
        )))
        .push(Space::new().height(Length::Fixed(4.0)));
    if conflicts.len() > 1 {
        body = body
            .push(
                checkbox(replacing == conflicts.len())
                    .label(t::import_duplicates_select_all())
                    .on_toggle(Message::ToggleAllImportDuplicates),
            )
            .push(Space::new().height(Length::Fixed(2.0)));
    }
    let body = body
        .push(
            Scrollable::new(rows)
                .height(Length::Fixed(list_height))
                .width(Length::Fill),
        )
        .push(Space::new().height(Length::Fixed(4.0)))
        .push(fonts::caption_wrapped(t::import_duplicates_tally(
            replacing,
            conflicts.len() - replacing,
        )))
        .push(fonts::caption_wrapped(t::import_duplicates_note()))
        .push(Space::new().height(Length::Fixed(8.0)))
        .push(
            row![
                button(fonts::body(t::import_duplicates_continue()))
                    .on_press(Message::ResolveImportDuplicates)
                    .style(button::primary),
                button(fonts::body(t::import_check_cancel()))
                    .on_press(Message::CancelImportDuplicates),
            ]
            .spacing(8),
        );

    Some(modal_box(
        t::dialog_import_duplicates_title(),
        container(body).width(Length::Fixed(460.0)),
    ))
}

fn build_folder_import(app: &App) -> Option<Element<'_, Message>> {
    let (_, plan) = app.pending_folder_import.as_ref()?;
    let duplicate_text = if plan.duplicate_count == 0 {
        t::folder_import_no_duplicates()
    } else {
        t::folder_import_duplicates(plan.duplicate_count)
    };
    let scan_text = if plan.scan_skipped.is_empty() {
        None
    } else {
        Some(t::folder_import_skipped(plan.scan_skipped.len()))
    };

    let mut actions = Row::new().spacing(8).push(
        button(fonts::body(if plan.duplicate_count == 0 {
            t::folder_import_files()
        } else {
            t::folder_import_skip_duplicates()
        }))
        .on_press(Message::ConfirmFolderImport(DuplicatePolicy::Skip))
        .style(button::primary),
    );
    if plan.duplicate_count > 0 {
        actions = actions.push(
            button(fonts::body(t::folder_import_replace_duplicates()))
                .on_press(Message::ConfirmFolderImport(DuplicatePolicy::Replace)),
        );
    }
    actions =
        actions.push(button(fonts::body(t::button_cancel())).on_press(Message::CancelFolderImport));

    let mut content = column![
        fonts::body_wrapped(t::folder_import_path(plan.folder.display().to_string())),
        fonts::body(t::folder_import_summary(
            plan.files.len(),
            crate::ui::app::format_byte_count(plan.total_bytes),
        )),
        fonts::caption_wrapped(t::folder_import_top_level()),
        fonts::caption_wrapped(duplicate_text),
    ]
    .spacing(6);
    if let Some(scan_text) = scan_text {
        content = content.push(fonts::caption_wrapped(scan_text));
    }
    content = content
        .push(Space::new().height(Length::Fixed(8.0)))
        .push(actions);

    Some(modal_box(t::dialog_folder_import_title(), content))
}

fn build_update_status(app: &App) -> Option<Element<'_, Message>> {
    let msg = app.show_update_status.clone()?;
    Some(modal_box(
        t::dialog_update_title(),
        column![
            fonts::body_wrapped(msg),
            Space::new().height(Length::Fixed(8.0)),
            checkbox(app.config.update_notify_disabled)
                .label(t::update_dont_show())
                .on_toggle(Message::ToggleUpdateNotifyDisabled),
            Space::new().height(Length::Fixed(8.0)),
            row![
                button(fonts::body(t::update_open_releases()))
                    .on_press(Message::OpenReleases)
                    .style(button::primary),
                Space::new().width(Length::Fixed(8.0)),
                button(fonts::body(t::button_close())).on_press(Message::HideUpdateStatus),
            ]
        ]
        .spacing(6),
    ))
}

/// `static` empty maps for the IDE/COL fallback. The dialog only presents
/// in-memory preview data, so IDE/COL labels fall back to their normal name
/// comparison when no catalog is loaded here.
static EMPTY_IDE_MAP: std::sync::LazyLock<
    crate::collections::HashMap<compact_str::CompactString, compact_str::CompactString>,
> = std::sync::LazyLock::new(crate::collections::HashMap::new);
static EMPTY_COL_MAP: std::sync::LazyLock<
    crate::collections::HashMap<compact_str::CompactString, compact_str::CompactString>,
> = std::sync::LazyLock::new(crate::collections::HashMap::new);

fn build_sort_manager(app: &App) -> Option<Element<'_, Message>> {
    if !app.show_sort_manager {
        return None;
    }
    let draft = app.sort_draft.as_ref()?;

    let archive = app
        .editor
        .selected_archive()
        .and_then(|idx| app.editor.archives().get(idx));
    let archive_name = archive.map(|archive| archive.file_name.as_str());
    let preview_entries = archive.map_or(&[][..], |archive| archive.entries.as_slice());
    let design = app.design();

    let dialog = crate::ui::sort_manager::build(
        archive_name,
        draft,
        crate::ui::sort_manager::SortPreview {
            entries: preview_entries,
            primary_type: None, // populated for the table view, not the dialog
            literal_types: app.config.literal_file_types,
            ide_labels: &EMPTY_IDE_MAP,
            col_labels: &EMPTY_COL_MAP,
        },
        &design,
    );

    let surface = design.surface();
    let text_color = design.text();
    let border = design.border();
    let shadow = design.iced_shadow(&design.tokens.elevation.modal);
    let card = Container::new(dialog)
        .width(Length::Fill)
        .max_width(880.0)
        .style(move |_| iced::widget::container::Style {
            background: Some(iced::Background::Color(surface)),
            text_color: Some(text_color),
            border: Border {
                color: border,
                width: 1.0,
                radius: 12.0.into(),
            },
            shadow,
            ..Default::default()
        });

    // The full-window opaque layer keeps the entry table inert while the
    // draft is being edited. The card itself has a capped width, so it stays
    // centered and never reflows into the file list like an inline panel.
    Some(opaque(
        Container::new(card)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(24)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .style(|_| iced::widget::container::Style {
                background: Some(iced::Background::Color(Color::from_rgba(
                    0.0, 0.0, 0.0, 0.42,
                ))),
                ..Default::default()
            }),
    ))
}

/// Opaque black layer that fades in just before the window closes.
/// Teardown can briefly composite whatever the driver/DWM leaves in the
/// swapchain; ending on black keeps that invisible (and avoids flashing
/// a light buffer at low-light users). Defaults to opaque once the fade
/// animation is done or reaped, so the layer never lifts early.
fn build_quit_fade(app: &App) -> Option<Element<'_, Message>> {
    app.quitting?;
    let alpha = app
        .animator
        .get_or(crate::ui::app::ANIM_QUIT_FADE, 1.0)
        .clamp(0.0, 1.0);
    Some(
        container(Space::new().width(Length::Fill).height(Length::Fill))
            .width(Length::Fill)
            .height(Length::Fill)
            .style(move |_| iced::widget::container::Style {
                background: Some(iced::Background::Color(Color::from_rgba(
                    0.0, 0.0, 0.0, alpha,
                ))),
                ..Default::default()
            })
            .into(),
    )
}

/// Centered modal card. `content` must establish its own width (a
/// fixed-width container, like the other dialogs): the card column is
/// `Length::Shrink`, and Fill-width content inside it collapses to an
/// empty rounded box with no buttons.
fn modal_box<'a>(title: String, content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    let content: Element<'a, Message> = content.into();
    let content = column![
        fonts::display(title)
            .align_x(iced::alignment::Horizontal::Center)
            .width(Length::Fill),
        content,
    ]
    .spacing(8)
    .padding(16)
    .max_width(480)
    .width(Length::Shrink)
    .align_x(Alignment::Center);
    // Build a floating card with the design-system colors.
    // We use static defaults here because modal_box is called from a
    // non-App context (Element builder). The design system colors tied
    // to a live App would need App::design() passed in.
    let card =
        Container::new(content).style(move |theme: &iced::Theme| iced::widget::container::Style {
            background: Some(theme.extended_palette().background.base.color.into()),
            border: Border {
                color: theme.extended_palette().background.strong.color,
                width: 1.0,
                radius: 12.0.into(),
            },
            shadow: iced::Shadow {
                color: Color::from_rgba(0.0, 0.0, 0.0, 0.4),
                offset: iced::Vector::new(0.0, 4.0),
                blur_radius: 16.0,
            },
            ..Default::default()
        });

    let card_element: Element<'_, Message> = card.into();
    // The scrim must swallow every kind of interaction, not just presses
    // (`opaque`): wheel scrolls would otherwise reach the entry table,
    // and presses could start divider/canvas drags behind the modal.
    let scrim = Container::new(card_element)
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .style(|_theme: &iced::Theme| iced::widget::container::Style {
            background: Some(iced::Background::Color(Color::from_rgba(
                0.0, 0.0, 0.0, 0.35,
            ))),
            ..Default::default()
        });
    opaque(mouse_area(scrim).on_scroll(|_| Message::Noop))
}

fn build_validator_popup(app: &App) -> Option<Element<'_, Message>> {
    if !app.validator_popup_open {
        return None;
    }
    let archive_index = app.editor.selected_archive()?;
    let archive = app.editor.archives().get(archive_index)?;
    // Explicit target first; the last run's target is only a fallback for
    // archives validated before the target became persistent.
    let current_target = archive.target_game.or_else(|| {
        archive
            .compat_report
            .as_ref()
            .and_then(|report| report.target)
    });
    let highlight_enabled = app.compat_highlight_enabled;

    let design = app.design();
    let surface = design.surface();
    let text_color = design.text();
    let border_color = design.border();
    let shadow = design.iced_shadow(&design.tokens.elevation.modal);
    let divider = design.divider();

    // `responsive` bounds the card to the window: the game list scrolls
    // when it does not fit, and the header (with the X) and footer (with
    // Close) stay reachable at any window size.
    Some(opaque(responsive(move |size| {
        let max_height = (size.height - 96.0).max(260.0);

        // Right padding keeps the cards (and their Validate buttons) a
        // clear step away from the scrollbar rail.
        let mut cards = Column::new()
            .spacing(10)
            .width(Length::Fill)
            .padding(iced::Padding {
                right: 16.0,
                ..Default::default()
            });
        for game in crate::compat::games::ALL_GAMES {
            let mut native_lines = Column::new().spacing(2).width(Length::Fill);
            let mut unknown_lines = Column::new().spacing(2).width(Length::Fill);
            let mut has_unknown = false;
            for info in crate::compat::games::format_catalog(game) {
                let line = row![
                    fonts::caption(info.class_label()).width(Length::Fixed(210.0)),
                    fonts::caption((info.note)()).width(Length::Fill),
                ]
                .spacing(8)
                .width(Length::Fill);
                if info.verdict == crate::compat::games::Verdict::Native {
                    native_lines = native_lines.push(line);
                } else {
                    has_unknown = true;
                    unknown_lines = unknown_lines.push(line);
                }
            }

            let last_run = archive
                .compat_report
                .as_ref()
                .filter(|report| report.target == Some(game.id))
                .map(|report| {
                    let counts = report
                        .verdicts
                        .get(game.id)
                        .map(crate::compat::games::Verdict::counts_summary)
                        .unwrap_or_else(t::validator_no_textures);
                    t::validator_last_run(counts)
                });

            let mut card_body = Column::new().spacing(6).width(Length::Fill);
            let mut header = row![fonts::strong(game.display).width(Length::Fill)];
            if current_target == Some(game.id) {
                header = header.push(fonts::caption(t::validator_current_target()));
            }
            header = header.push(
                button(fonts::body(t::validator_validate_for(game.display)))
                    .on_press(Message::ValidateArchiveFor(game.id))
                    .style(button::primary),
            );
            card_body = card_body.push(header.spacing(8).align_y(Alignment::Center));
            if let Some(last_run) = last_run {
                card_body = card_body.push(fonts::caption(last_run));
            }
            card_body = card_body.push(fonts::caption(t::validator_native_heading()));
            card_body = card_body.push(native_lines);
            if has_unknown {
                card_body = card_body.push(fonts::caption(t::validator_unknown_heading()));
                card_body = card_body.push(unknown_lines);
            }

            cards = cards.push(
                Container::new(card_body)
                    .width(Length::Fill)
                    .padding(10)
                    .style(move |_| iced::widget::container::Style {
                        background: Some(iced::Background::Color(surface)),
                        text_color: Some(text_color),
                        border: Border {
                            color: border_color,
                            width: 1.0,
                            radius: 8.0.into(),
                        },
                        ..Default::default()
                    }),
            );
        }

        let title_row = row![
            fonts::display(t::dialog_validator_title()).width(Length::Fill),
            button(icons::close().size(16))
                .on_press(Message::CloseValidatorPopup)
                .style(button::text),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let introduction = fonts::body(t::validator_intro()).width(Length::Fill);

        // Advisory content hint: a suggestion with its evidence, never
        // applied automatically.
        let hint_row: Option<Element<'static, Message>> =
            archive.target_hint.as_ref().map(|hint| {
                let display = crate::compat::games::profile_by_id(hint.game_id)
                    .map(|game| game.display)
                    .unwrap_or(hint.game_id);
                let headline = match hint.confidence {
                    crate::compat::hint::HintConfidence::High => t::validator_hint_likely(display),
                    crate::compat::hint::HintConfidence::Medium => {
                        t::validator_hint_possible(display)
                    }
                };
                let mut body = column![
                    fonts::body(headline).color(compat_verdict_accent(
                        crate::compat::games::Verdict::Supported
                    )),
                    fonts::caption(hint.reasons.join(" · ")),
                ]
                .spacing(2);
                if archive.target_game != Some(hint.game_id) {
                    if let Some(current) = archive.target_game {
                        let current_display = crate::compat::games::profile_by_id(current)
                            .map(|game| game.display)
                            .unwrap_or(current);
                        body =
                            body.push(fonts::caption(t::validator_hint_current(current_display)));
                    }
                    body = body.push(
                        button(fonts::body(t::validator_use_as_target(display)))
                            .on_press(Message::ValidateArchiveFor(hint.game_id))
                            .style(button::primary),
                    );
                } else {
                    body = body.push(fonts::caption(t::validator_already_target()));
                }
                Container::new(body)
                    .width(Length::Fill)
                    .padding(8)
                    .style(|_| iced::widget::container::Style {
                        background: Some(iced::Background::Color(Color::from_rgba(
                            0.30, 0.60, 0.95, 0.10,
                        ))),
                        border: Border {
                            color: Color::from_rgba(0.30, 0.60, 0.95, 0.30),
                            width: 1.0,
                            radius: 6.0.into(),
                        },
                        ..Default::default()
                    })
                    .into()
            });

        let footer = column![
            compat_legend(size.width),
            row![
                Space::new().width(Length::Fill),
                checkbox(highlight_enabled)
                    .label(t::validator_highlight_rows())
                    .on_toggle(Message::SetCompatHighlight),
                button(fonts::body(t::button_close())).on_press(Message::CloseValidatorPopup),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        ]
        .spacing(8)
        .width(Length::Fill);

        let mut content = column![title_row, w::hairline(divider), introduction,]
            .spacing(10)
            .width(Length::Fill)
            .align_x(Alignment::Start);
        if let Some(hint_row) = hint_row {
            content = content.push(hint_row);
        }
        let content = content
            .push(
                Scrollable::new(cards)
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        iced::widget::scrollable::Scrollbar::new()
                            .scroller_width(10.0)
                            .margin(3.0),
                    ))
                    .style(validator_scrollbar_style)
                    .height(Length::Fill),
            )
            .push(w::hairline(divider))
            .push(footer);

        let card = Container::new(content)
            .width(Length::Fill)
            .max_width(720.0)
            .max_height(max_height)
            .height(Length::Fill)
            .padding(16)
            .style(move |_| iced::widget::container::Style {
                background: Some(iced::Background::Color(surface)),
                text_color: Some(text_color),
                border: Border {
                    color: border_color,
                    width: 1.0,
                    radius: 12.0.into(),
                },
                shadow,
                ..Default::default()
            });

        Container::new(card)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(24)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .style(|_| iced::widget::container::Style {
                background: Some(iced::Background::Color(Color::from_rgba(
                    0.0, 0.0, 0.0, 0.42,
                ))),
                ..Default::default()
            })
            .into()
    })))
}

/// Theme-aware scrollbar for the entry table. The scroller is a full pill so
/// the existing 16 px grab target stays easy to catch, while hover and drag
/// states provide immediate visual feedback.
fn entry_table_scrollbar_style(
    theme: &iced::Theme,
    status: iced::widget::scrollable::Status,
) -> iced::widget::scrollable::Style {
    use iced::widget::scrollable::{Rail, Scroller, Status};

    let palette = theme.extended_palette();
    let (vertical_hovered, vertical_dragged) = match status {
        Status::Active { .. } => (false, false),
        Status::Hovered {
            is_vertical_scrollbar_hovered,
            ..
        } => (is_vertical_scrollbar_hovered, false),
        Status::Dragged {
            is_vertical_scrollbar_dragged,
            ..
        } => (is_vertical_scrollbar_dragged, is_vertical_scrollbar_dragged),
    };

    let rail_alpha = if vertical_hovered { 0.48 } else { 0.30 };
    let scroller_color = if vertical_dragged {
        palette.primary.base.color
    } else if vertical_hovered {
        palette.primary.strong.color
    } else {
        palette.background.strongest.color
    };
    let scroller_alpha = if vertical_dragged {
        1.0
    } else if vertical_hovered {
        0.96
    } else {
        0.78
    };
    let border = |color: Color, width: f32, radius: f32| Border {
        color,
        width,
        radius: radius.into(),
    };

    let rail = Rail {
        background: Some(palette.background.weak.color.scale_alpha(rail_alpha).into()),
        border: border(palette.background.strong.color.scale_alpha(0.42), 1.0, 8.0),
        scroller: Scroller {
            background: scroller_color.scale_alpha(scroller_alpha).into(),
            border: border(
                if vertical_dragged {
                    palette.primary.strong.color.scale_alpha(0.82)
                } else {
                    palette.background.base.text.scale_alpha(0.28)
                },
                1.0,
                8.0,
            ),
        },
    };

    let mut style = iced::widget::scrollable::default(theme, status);
    style.vertical_rail = rail;
    style.horizontal_rail = rail;
    style
}

/// Floating, accent-tinted scrollbar for the validator popup: a round
/// scroller on a faint rail, no hard borders. Built on Iced's
/// `scrollable::default` so the auto-scroll overlay and hit-testing
/// geometry stay correct.
fn validator_scrollbar_style(
    theme: &iced::Theme,
    status: iced::widget::scrollable::Status,
) -> iced::widget::scrollable::Style {
    let palette = theme.extended_palette();
    let mut style = iced::widget::scrollable::default(theme, status);
    let hovering = !matches!(status, iced::widget::scrollable::Status::Active { .. });
    let scroller_color = if hovering {
        palette.primary.strong.color
    } else {
        palette.primary.weak.color
    };
    let rounded = |radius: f32| Border {
        color: Color::TRANSPARENT,
        width: 0.0,
        radius: radius.into(),
    };
    style.vertical_rail = iced::widget::scrollable::Rail {
        background: Some(palette.background.base.color.scale_alpha(0.30).into()),
        border: rounded(6.0),
        scroller: iced::widget::scrollable::Scroller {
            background: scroller_color.into(),
            border: rounded(6.0),
        },
    };
    style
}

/// Accent color for a validator verdict. The row tint and the legend
/// chips both read this, so they can never drift apart.
fn compat_verdict_accent(verdict: crate::compat::games::Verdict) -> Color {
    use crate::compat::games::Verdict;
    match verdict {
        Verdict::Native => Color::from_rgba(0.24, 0.78, 0.44, 1.0),
        Verdict::Supported | Verdict::ConvertibleLossless => {
            Color::from_rgba(0.30, 0.60, 0.95, 1.0)
        }
        Verdict::LossyConvertible => Color::from_rgba(0.95, 0.60, 0.20, 1.0),
        Verdict::Unsupported => Color::from_rgba(0.92, 0.30, 0.30, 1.0),
        Verdict::Untested => Color::from_rgba(0.95, 0.78, 0.25, 1.0),
    }
}

/// Colored icon + label legend for the validator result colors, with a
/// tooltip per entry. Wraps into multiple rows when the card is narrow.
fn compat_legend(max_width: f32) -> Element<'static, Message> {
    use crate::compat::games::Verdict;

    // Icon Text is not Clone in Iced 0.14, so the lookup builds a fresh
    // glyph per chip instead of storing widgets in the entries list.
    let icon_for = |verdict: Verdict| -> iced::widget::Text<'static> {
        match verdict {
            Verdict::Native => icons::verdict_native().size(15),
            Verdict::Supported | Verdict::ConvertibleLossless => icons::verdict_convert().size(15),
            Verdict::LossyConvertible => icons::verdict_lossy().size(15),
            Verdict::Untested => icons::verdict_unknown().size(15),
            Verdict::Unsupported => icons::verdict_incompatible().size(15),
        }
    };

    let entries: [(Verdict, String, String); 5] = [
        (
            Verdict::Native,
            t::legend_native(),
            t::legend_native_description(),
        ),
        (
            Verdict::Supported,
            t::legend_supported(),
            t::legend_supported_description(),
        ),
        (
            Verdict::LossyConvertible,
            t::legend_lossy(),
            t::legend_lossy_description(),
        ),
        (
            Verdict::Untested,
            t::legend_unknown(),
            t::legend_unknown_description(),
        ),
        (
            Verdict::Unsupported,
            t::legend_incompatible(),
            t::legend_incompatible_description(),
        ),
    ];

    // One row at full width; otherwise two-per-row so the footer never
    // clips the last entries.
    let per_row = if max_width >= 640.0 { 5 } else { 2 };
    let mut rows = Column::new().spacing(6).width(Length::Fill);
    for chunk in entries.chunks(per_row) {
        let mut line = Row::new().spacing(14);
        for (verdict, label, tip) in chunk {
            let accent = compat_verdict_accent(*verdict);
            let chip: Element<'static, Message> = w::styled_tooltip(
                row![
                    icon_for(*verdict).color(accent),
                    fonts::caption(label.clone())
                ]
                .spacing(4)
                .align_y(Alignment::Center),
                fonts::caption(tip.clone()),
                tooltip::Position::Top,
            )
            .into();
            line = line.push(chip);
        }
        rows = rows.push(line);
    }
    rows.into()
}

/// Row tint for a validator verdict: green = native, blue = supported /
/// losslessly convertible, amber = unknown, red = incompatible. The
/// low-alpha background plus a matching border reads as a subtle glow
/// without disturbing the list layout (no shadow bleed between rows).
fn compat_row_style(verdict: crate::compat::games::Verdict) -> iced::widget::container::Style {
    let accent = compat_verdict_accent(verdict);
    let background = Color { a: 0.13, ..accent };
    let border = Color { a: 0.38, ..accent };
    iced::widget::container::Style {
        background: Some(iced::Background::Color(background)),
        border: Border {
            color: border,
            width: 1.0,
            radius: 3.0.into(),
        },
        shadow: iced::Shadow {
            color: Color {
                a: accent.a * 0.13,
                ..accent
            },
            offset: iced::Vector::new(0.0, 0.0),
            blur_radius: 8.0,
        },
        ..Default::default()
    }
}

fn build_context_menu(
    archive: &crate::archive::ArchiveInfo,
    entry_index: usize,
    display_row: usize,
    scroll_y: f32,
    divider: Color,
) -> Option<Element<'_, Message>> {
    let entry = archive.entries.get(entry_index)?;

    // Header: the right-clicked entry's name, plus a "+N more" badge
    // when the right-click accumulated a multi-selection.
    let selected_count = archive.entries.iter().filter(|e| e.selected).count();
    let mut header = Column::new().spacing(2);
    header = header.push(fonts::strong(entry.file_name.to_string()));
    if selected_count > 1 {
        header = header.push(fonts::caption(t::context_more_selected(selected_count - 1)));
    }

    let mut items: Vec<Element<'_, Message>> = vec![header.into(), w::hairline(divider)];

    let lower = entry.file_name_lower.as_str();
    if crate::ui::app::is_ifp_animation_name(&entry.file_name) {
        items.push(
            context_button(
                t::context_play_animation(),
                Message::EntryContextAction(EntryAction::ViewIfpAnimation),
            )
            .into(),
        );
    }
    if renderable_model_kind(&entry.file_name).is_some()
        || is_animation_group_name(&entry.file_name)
    {
        items.push(
            context_button(
                t::context_open_3d(),
                Message::EntryContextAction(EntryAction::Render),
            )
            .into(),
        );
        items.push(
            context_button(
                t::context_open_external(),
                Message::EntryContextAction(EntryAction::RenderExternal),
            )
            .into(),
        );
    }

    if lower.ends_with(".txd")
        || lower.ends_with(".nft")
        || lower.ends_with(".nif")
        || lower.ends_with(".dff")
    {
        items.push(
            context_button(
                t::context_view_textures(),
                Message::EntryContextAction(EntryAction::ViewTextures),
            )
            .into(),
        );
    }

    if lower.ends_with(".nif") {
        // A NIF's textures live in its companion NFT; the action
        // resolves the basename and exports the NFT's contents.
        items.push(
            context_button(
                t::context_export_companion_textures(),
                Message::EntryContextAction(EntryAction::ExportEmbeddedTextures),
            )
            .into(),
        );
    } else if lower.ends_with(".nft") {
        // An NFT is itself a texture library; the action walks its
        // NiPixelData blocks directly.
        items.push(
            context_button(
                t::context_export_embedded_textures(),
                Message::EntryContextAction(EntryAction::ExportEmbeddedTextures),
            )
            .into(),
        );
    }

    items.push(
        context_button(
            t::context_export(),
            Message::EntryContextAction(EntryAction::Export),
        )
        .into(),
    );
    items.push(
        context_button(
            t::context_rename(),
            Message::EntryContextAction(EntryAction::Rename),
        )
        .into(),
    );
    items.push(
        context_button(
            t::context_copy_name(),
            Message::EntryContextAction(EntryAction::CopyName),
        )
        .into(),
    );
    items.push(
        context_button(
            t::context_delete(),
            Message::EntryContextAction(EntryAction::Delete),
        )
        .into(),
    );

    let card = container(
        iced::widget::Column::with_children(items)
            .spacing(4)
            .padding(8)
            .width(Length::Fill),
    )
    // Keep the outer card compact while giving its Fill labels a real width to use.
    .width(Length::Fixed(context_menu_width()))
    .style(|theme: &iced::Theme| iced::widget::container::Style {
        background: Some(theme.extended_palette().background.base.color.into()),
        border: Border {
            color: theme.extended_palette().background.strong.color,
            width: 1.0,
            radius: 6.0.into(),
        },
        shadow: iced::Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.3),
            offset: iced::Vector::new(0.0, 2.0),
            blur_radius: 6.0,
        },
        ..Default::default()
    });

    // The row's y in the table pane equals the fixed header height plus the
    // row's position within the scrollable viewport.
    let row_y = HEADER_HEIGHT + (display_row as f32 * ROW_HEIGHT - scroll_y).max(0.0);

    // Float lays the card out at its natural size before translating it. This
    // makes the edge checks use the actual menu height instead of an estimate.
    let menu = Float::new(card)
        .translate(move |bounds, viewport| context_menu_translation(bounds, viewport, row_y));

    let backdrop = mouse_area(Space::new().width(Length::Fill).height(Length::Fill))
        .on_press(Message::HideContextMenu);

    Some(stack(vec![backdrop.into(), menu.into()]).into())
}

const CONTEXT_MENU_EDGE_GAP: f32 = 8.0;
const CONTEXT_MENU_LEFT_OFFSET: f32 = 12.0;
/// Narrowest context menu; it grows to fit the longest action label.
const CONTEXT_MENU_WIDTH: f32 = 300.0;
pub(crate) const CONTEXT_MENU_MAX_WIDTH: f32 = 460.0;
/// Card padding (8 + 8), button padding (10 + 10), icon and gap, slack.
pub(crate) const CONTEXT_MENU_CHROME: f32 = 64.0;

/// Sized from every action label, not just the ones this entry shows, so the
/// menu keeps one width whichever entry is right-clicked, and no language's
/// longest label ("Экспортировать связанные текстуры NFT") wraps.
fn context_menu_width() -> f32 {
    let widest = [
        t::context_play_animation(),
        t::context_open_3d(),
        t::context_open_external(),
        t::context_view_textures(),
        t::context_export_companion_textures(),
        t::context_export_embedded_textures(),
        t::context_export(),
        t::context_rename(),
        t::context_copy_name(),
        t::context_delete(),
    ]
    .iter()
    .map(|label| crate::ui::app::menu_label_width(label))
    .fold(0.0, f32::max);
    (widest + CONTEXT_MENU_CHROME).clamp(CONTEXT_MENU_WIDTH, CONTEXT_MENU_MAX_WIDTH)
}

fn context_menu_translation(bounds: Rectangle, viewport: Rectangle, row_y: f32) -> Vector {
    let anchor_x = bounds.x + CONTEXT_MENU_LEFT_OFFSET;
    let anchor_y = bounds.y + row_y;

    let min_x = viewport.x + CONTEXT_MENU_EDGE_GAP;
    let max_x = (viewport.x + viewport.width - bounds.width - CONTEXT_MENU_EDGE_GAP).max(min_x);
    let x = anchor_x.clamp(min_x, max_x);

    let min_y = viewport.y + CONTEXT_MENU_EDGE_GAP;
    let max_y = (viewport.y + viewport.height - bounds.height - CONTEXT_MENU_EDGE_GAP).max(min_y);
    let below_fits =
        anchor_y + bounds.height <= viewport.y + viewport.height - CONTEXT_MENU_EDGE_GAP;
    let above_y = anchor_y + ROW_HEIGHT - bounds.height;
    let preferred_y = if below_fits || above_y < min_y {
        anchor_y
    } else {
        above_y
    };
    let y = preferred_y.clamp(min_y, max_y);

    Vector::new(x - bounds.x, y - bounds.y)
}

/// A fixed text-color style closure; reused across widgets that must
/// keep the same foreground inside and outside `Float` overlays.
fn text_color_fn(color: Color) -> impl for<'a> Fn(&'a iced::Theme) -> iced::widget::text::Style {
    move |_| iced::widget::text::Style { color: Some(color) }
}

fn with_alpha(color: Color, factor: f32) -> Color {
    Color {
        a: color.a * factor,
        ..color
    }
}

/// Height (px) of a single prediction row in the search dropdown.
const PREDICTION_ROW_HEIGHT: f32 = 26.0;
/// Height (px) of the pinned search strip. The floating prediction
/// dropdown anchors at this offset below the workspace top.
const SEARCH_STRIP_HEIGHT: f32 = 34.0;
/// Width (px) of the pinned "Search:" label column inside the strip.
const SEARCH_LABEL_WIDTH: f32 = 88.0;
/// X offset of the floating dropdown: strip padding + label column +
/// row spacing. Keeps the card under the text input, not the whole
/// strip.
const SEARCH_DROPDOWN_X: f32 = 104.0;

/// Raw extension in capitals for the literal type display mode
/// (`DFF`, `NIF`), or `FILE` for extension-less names.
fn literal_type_label(file_name: &str) -> String {
    std::path::Path::new(file_name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_uppercase())
        .unwrap_or_else(|| "FILE".to_string())
}

/// The fuzzy-search prediction dropdown, rendered between the search
/// strip and the pane grid while the search input is focused. Lists the
/// best subsequence matches; when the query matched nothing, shows the
/// single "Did you mean …" typo suggestion instead.
fn search_prediction_dropdown(
    app: &App,
    width: f32,
    accent: Color,
    surface: Color,
    divider: Color,
) -> Element<'_, Message> {
    let prediction_button = |name: String, message: Message, active: bool, hint: Option<String>| {
        let label = if let Some(hint) = hint {
            row![fonts::caption(hint), fonts::body(name)]
                .spacing(6)
                .align_y(Alignment::Center)
        } else {
            row![fonts::body(name)].align_y(Alignment::Center)
        };
        let hover_bg = with_alpha(accent, 0.16);
        let active_bg = with_alpha(accent, 0.28);
        button(
            container(label)
                .width(Length::Fill)
                .align_x(Alignment::Start)
                .padding([2, 8]),
        )
        .height(Length::Fixed(PREDICTION_ROW_HEIGHT))
        .width(Length::Fill)
        .style(move |theme, status| {
            let highlighted = matches!(status, button::Status::Hovered | button::Status::Pressed);
            let background = if highlighted {
                Some(iced::Background::Color(hover_bg))
            } else if active {
                Some(iced::Background::Color(active_bg))
            } else {
                None
            };
            let palette = theme.extended_palette();
            iced::widget::button::Style {
                background,
                text_color: w::readable_text_color(surface, palette.background.base.text),
                border: Border {
                    color: Color::TRANSPARENT,
                    width: 0.0,
                    radius: 3.0.into(),
                },
                ..Default::default()
            }
        })
        .on_press(message)
    };

    let mut list = Column::new().spacing(2);
    let match_count = app.search_predictions.len();
    for (index, (_, name)) in app.search_predictions.iter().enumerate() {
        list = list.push(prediction_button(
            name.clone(),
            Message::SearchPredictPick(index),
            app.prediction_index == Some(index),
            None,
        ));
    }
    if let Some((_, name)) = &app.did_you_mean {
        list = list.push(prediction_button(
            name.clone(),
            Message::SearchPickDidYouMean,
            app.prediction_index.is_some_and(|i| i >= match_count),
            Some(t::search_did_you_mean()),
        ));
    }

    container(container(list).padding([4, 4]))
        .width(Length::Fixed(width.max(0.0)))
        .style(move |_| iced::widget::container::Style {
            background: Some(iced::Background::Color(surface)),
            border: Border {
                color: divider,
                width: 1.0,
                radius: 4.0.into(),
            },
            shadow: iced::Shadow {
                color: Color::from_rgba(0.0, 0.0, 0.0, 0.35),
                offset: iced::Vector::new(0.0, 3.0),
                blur_radius: 8.0,
            },
            ..Default::default()
        })
        .into()
}

/// Floating toast snackbar pinned to the bottom-right corner. Slides up and
/// fades in when a toast appears; fades back out through `reveal` after the
/// toast is dismissed. All colors are alpha-scaled by `reveal` (Iced has no
/// opacity widget), so the whole card animates as one surface.
fn build_toast_overlay(app: &App) -> Option<Element<'_, Message>> {
    let (text, reveal) = app.toast_overlay()?;
    let design = app.design();
    let surface = with_alpha(design.surface(), reveal);
    let border = with_alpha(design.border(), reveal);
    let text_color = with_alpha(design.text(), reveal);
    let accent = with_alpha(design.accent(), reveal);
    let shadow_alpha = 0.35 * reveal;

    let card = Container::new(
        row![
            w::accent_bar(accent, 20.0),
            fonts::body(text).color(text_color),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
    )
    .padding(10)
    .max_width(480.0)
    .style(move |_| iced::widget::container::Style {
        background: Some(iced::Background::Color(surface)),
        border: Border {
            color: border,
            width: 1.0,
            radius: 8.0.into(),
        },
        shadow: iced::Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, shadow_alpha),
            offset: iced::Vector::new(0.0, 4.0),
            blur_radius: 14.0,
        },
        ..Default::default()
    });

    Some(
        Float::new(card)
            .translate(move |bounds, viewport| {
                let margin = 16.0;
                let hidden_offset = (1.0 - reveal) * (bounds.height + margin + 8.0);
                let x = viewport.x + viewport.width - bounds.width - margin;
                let y = viewport.y + viewport.height - bounds.height - margin + hidden_offset;
                Vector::new(x - bounds.x, y - bounds.y)
            })
            .into(),
    )
}

fn context_button<'a>(label: String, message: Message) -> iced::widget::Button<'a, Message> {
    button(w::icon_label(
        context_icon(&message),
        fonts::body(label)
            .align_x(iced::alignment::Horizontal::Left)
            .width(Length::Fill),
    ))
    .on_press(message)
    .width(Length::Fill)
    .style(crate::ui::view::menu_button_style)
}

fn context_icon(message: &Message) -> Element<'static, Message> {
    let icon = match message {
        Message::EntryContextAction(action) => match action {
            EntryAction::CopyName => icons::copy(),
            EntryAction::Rename => icons::rename(),
            EntryAction::Delete => icons::delete(),
            EntryAction::Export => icons::export(),
            EntryAction::Render => icons::model(),
            EntryAction::RenderExternal => icons::external_viewer(),
            EntryAction::ViewIfpAnimation => icons::animation(),
            EntryAction::ViewTextures => icons::texture(),
            EntryAction::ExportEmbeddedTextures => icons::export(),
        },
        _ => icons::generic_file(),
    };
    icon.size(16).into()
}

fn label_value<'a>(label: impl std::fmt::Display, value: String) -> Element<'a, Message> {
    row![
        fonts::header(format!("{label}:")),
        Space::new().width(Length::Fixed(4.0)),
        fonts::body(value),
    ]
    .into()
}

fn label_value_owned<'a>(label: impl std::fmt::Display, value: String) -> Element<'a, Message> {
    row![
        fonts::header(format!("{label}:")),
        Space::new().width(Length::Fixed(4.0)),
        fonts::body(value),
    ]
    .into()
}

fn copy_button<'a>(label: String, message: Message) -> Element<'a, Message> {
    button(w::icon_label(
        icons::copy().size(13),
        fonts::caption(label).align_x(iced::alignment::Horizontal::Center),
    ))
    .on_press(message)
    .width(Length::Shrink)
    .style(menu_button_style)
    .into()
}

pub fn version_label(version: ImgVersion) -> String {
    match version {
        ImgVersion::One => "PC v1".to_string(),
        ImgVersion::Two => "PC v2".to_string(),
        ImgVersion::Xbox360 => "Xbox 360 IMG v1".to_string(),
        ImgVersion::Unknown => t::version_unknown(),
    }
}

fn sort_label(name: &str, active: bool, direction: SortDirection) -> String {
    if !active {
        return name.to_string();
    }
    let arrow = match direction {
        SortDirection::Ascending => "▲",
        SortDirection::Descending => "▼",
    };
    format!("{name} {arrow}")
}

/// Short, state-aware hint for a table header sort button, matching the
/// behaviour in the `SortBy` handler (Size starts largest-first; Type
/// cycles the primary type).
fn sort_tooltip_text(
    column: SortColumn,
    active: bool,
    direction: SortDirection,
    primary_type: Option<&str>,
) -> String {
    match column {
        SortColumn::Name => match (active, direction) {
            (true, SortDirection::Ascending) => t::sort_tip_name_asc(),
            (true, SortDirection::Descending) => t::sort_tip_name_desc(),
            (false, _) => t::sort_tip_name_inactive(),
        },
        SortColumn::Type => match (active, primary_type) {
            (true, Some(primary)) => t::sort_tip_type_primary(primary),
            (true, None) => t::sort_tip_type_alphabetical(),
            (false, _) => t::sort_tip_type_inactive(),
        },
        SortColumn::Size => match (active, direction) {
            (true, SortDirection::Descending) => t::sort_tip_size_desc(),
            (true, SortDirection::Ascending) => t::sort_tip_size_asc(),
            (false, _) => t::sort_tip_size_inactive(),
        },
    }
}

/// Caption that resolves to the theme's muted text color.
fn muted_caption(label: String) -> Container<'static, Message> {
    container(fonts::caption(label)).style(|theme: &iced::Theme| {
        let design = crate::ui::design::design_for_theme(theme);
        container::Style {
            text_color: Some(design.text_muted()),
            ..Default::default()
        }
    })
}

/// Outer surface of the animation dock.
fn animation_dock_surface(theme: &iced::Theme) -> container::Style {
    let design = crate::ui::design::design_for_theme(theme);
    container::Style {
        background: Some(design.surface().into()),
        border: Border {
            color: design.divider(),
            width: 1.0,
            radius: 6.0.into(),
        },
        ..Default::default()
    }
}

/// Subtle raised surface grouping related controls (transport cluster,
/// framing presets) so they read as one unit.
fn animation_group_surface(theme: &iced::Theme) -> container::Style {
    let design = crate::ui::design::design_for_theme(theme);
    container::Style {
        background: Some(design.surface_subtle().into()),
        border: Border {
            color: design.divider(),
            width: 1.0,
            radius: 6.0.into(),
        },
        ..Default::default()
    }
}

/// Transparent icon button; only the hover tint (or muted color, when
/// disabled) distinguishes it from its neighbours.
fn animation_icon_button_style(
    theme: &iced::Theme,
    status: button::Status,
    enabled: bool,
) -> button::Style {
    let design = crate::ui::design::design_for_theme(theme);
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: if hovered {
            Some(design.hover_overlay().into())
        } else {
            None
        },
        text_color: if enabled {
            design.text()
        } else {
            design.text_muted()
        },
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 5.0.into(),
        },
        ..Default::default()
    }
}

/// Accent-filled primary button for the dock's play control, driven by the
/// active theme's primary palette so it stays legible in every theme.
fn animation_primary_button_style(theme: &iced::Theme, status: button::Status) -> button::Style {
    let palette = theme.extended_palette();
    let pair = match status {
        button::Status::Hovered => palette.primary.strong,
        button::Status::Pressed => palette.primary.weak,
        _ => palette.primary.base,
    };
    button::Style {
        background: Some(pair.color.into()),
        text_color: pair.text,
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 5.0.into(),
        },
        ..Default::default()
    }
}

/// Icon toggle: accent-tinted while active, muted and transparent while off.
/// Colors come from the active theme's palette (not the static design
/// tokens) so the accent keeps contrast against its weak tint in both
/// light and dark themes.
fn animation_toggle_style(
    theme: &iced::Theme,
    status: button::Status,
    active: bool,
) -> button::Style {
    let palette = theme.extended_palette();
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    if active {
        let background = if hovered {
            iced::theme::palette::mix(
                palette.primary.weak.color,
                palette.primary.strong.color,
                0.3,
            )
        } else {
            palette.primary.weak.color
        };
        button::Style {
            background: Some(background.into()),
            text_color: w::readable_text_color(background, palette.primary.strong.text),
            border: Border {
                color: palette.primary.strong.color.scale_alpha(0.45),
                width: 1.0,
                radius: 5.0.into(),
            },
            ..Default::default()
        }
    } else {
        button::Style {
            background: if hovered {
                Some(palette.background.strong.color.into())
            } else {
                None
            },
            text_color: palette.background.base.text.scale_alpha(0.7),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 5.0.into(),
            },
            ..Default::default()
        }
    }
}

/// Bordered secondary button for the dock's exit control.
fn animation_subtle_button_style(theme: &iced::Theme, status: button::Status) -> button::Style {
    let design = crate::ui::design::design_for_theme(theme);
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: if hovered {
            Some(design.hover_overlay().into())
        } else {
            Some(design.surface_subtle().into())
        },
        text_color: design.text(),
        border: Border {
            color: design.divider(),
            width: 1.0,
            radius: 5.0.into(),
        },
        ..Default::default()
    }
}

/// Thin vertical separator between the overlay toggles and shortcut hints.
fn animation_vdivider() -> Container<'static, Message> {
    container(
        Space::new()
            .width(Length::Fixed(1.0))
            .height(Length::Fixed(18.0)),
    )
    .style(|theme: &iced::Theme| {
        let design = crate::ui::design::design_for_theme(theme);
        container::Style {
            background: Some(design.divider().into()),
            ..Default::default()
        }
    })
}

pub fn menu_button_style(theme: &iced::Theme, status: button::Status) -> button::Style {
    let palette = theme.extended_palette();
    let highlighted = matches!(status, button::Status::Hovered | button::Status::Pressed);
    let highlight = palette.background.strong.color;
    button::Style {
        background: if highlighted {
            Some(highlight.into())
        } else {
            None
        },
        text_color: if highlighted {
            w::readable_text_color(highlight, palette.background.base.text)
        } else {
            palette.background.base.text
        },
        ..button::Style::default()
    }
}

fn renaming_display_row(archive: &crate::archive::ArchiveInfo) -> Option<usize> {
    let renaming_entry = archive.entries.iter().position(|e| e.rename)?;
    archive
        .selected_indices
        .iter()
        .position(|&i| i == renaming_entry)
}

fn empty_state() -> Element<'static, Message> {
    Container::new(
        column![
            Space::new().height(Length::Fixed(8.0)),
            fonts::body(t::table_no_matches()),
        ]
        .align_x(Alignment::Center),
    )
    .center_x(Length::Fill)
    .center_y(Length::Fill)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_size_labels_match_the_table_and_sign_the_change() {
        assert_eq!(listed_size_label(30 * 1024), "30 KB");
        assert_eq!(size_change_label(2048, 6144), "+4 KB");
        assert_eq!(size_change_label(6144, 2048), "\u{2212}4 KB");
        assert_eq!(size_change_label(2048, 2048), "same size");
    }

    #[test]
    fn tab_labels_disambiguate_duplicate_names() {
        use crate::parser::ImgVersion;

        let mut iii = crate::archive::ArchiveInfo::new("gta3", false, ImgVersion::One);
        iii.path = Some(std::path::PathBuf::from("C:/games/III/gta3.img"));
        let mut sa = crate::archive::ArchiveInfo::new("gta3", false, ImgVersion::Two);
        sa.path = Some(std::path::PathBuf::from("C:/games/SA/gta3.img"));
        let mut player = crate::archive::ArchiveInfo::new("player", false, ImgVersion::Two);
        player.path = Some(std::path::PathBuf::from("C:/games/SA/player.img"));

        let archives = vec![iii, sa, player];
        assert_eq!(
            archive_tab_label(&archives[0], &archives),
            "gta3 · games\\III",
            "two parent layers disambiguate models folders"
        );
        assert_eq!(
            archive_tab_label(&archives[1], &archives),
            "gta3 · games\\SA"
        );
        assert_eq!(
            archive_tab_label(&archives[2], &archives),
            "player",
            "unique names stay bare"
        );
    }

    #[test]
    fn tab_labels_ellipsize_to_the_tab_width() {
        let long = "gta3.img · GTA San Andreas\\models";
        let short = "player.img";

        // Wide tabs keep the whole label; narrow tabs cut it with an
        // ellipsis and never exceed the glyph budget.
        assert_eq!(ellipsize(short, 150.0), short);
        let cut = ellipsize(long, 100.0);
        assert!(cut.ends_with('…'));
        assert!(cut.chars().count() < long.chars().count());
        assert!(ellipsize(long, 40.0).chars().count() >= 4);

        // The minimum width still leaves room for a readable stub.
        let minimal = ellipsize(long, crate::config::ARCHIVE_TAB_WIDTH_MIN);
        assert!(minimal.chars().count() >= 6, "got {minimal:?}");
    }

    #[test]
    fn table_names_ellipsize_to_the_available_cell_width() {
        // The Name cell tracks the pane: a divider-shrunk table gives
        // less text width than a wide one.
        let wide = name_column_text_width(900.0);
        let narrow = name_column_text_width(320.0);
        assert!(narrow < wide);
        assert!(narrow >= 24.0, "the cell always keeps a readable stub");

        let long = "tsubomioka_happa_original_drawn_by_jovejun_84a2dada61da25cea3b245.jpg.txd";
        let clipped = ellipsize_in(long, narrow);
        assert!(clipped.ends_with('…'));
        assert!(clipped.chars().count() < long.chars().count());
        assert!(
            clipped.chars().count() as f32 * 7.2 <= narrow + 7.2,
            "must fit the cell"
        );
        // Wide cells leave ordinary names untouched.
        assert_eq!(ellipsize_in("player.txd", wide), "player.txd");
    }

    #[test]
    fn context_menu_stays_below_when_the_viewport_has_room() {
        let bounds = Rectangle {
            x: 100.0,
            y: 20.0,
            width: 140.0,
            height: 100.0,
        };
        let viewport = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 500.0,
            height: 400.0,
        };

        let translation = context_menu_translation(bounds, viewport, 80.0);

        assert_eq!(bounds.x + translation.x, 112.0);
        assert_eq!(bounds.y + translation.y, 100.0);
    }

    #[test]
    fn context_menu_flips_above_a_bottom_edge() {
        let bounds = Rectangle {
            x: 100.0,
            y: 20.0,
            width: 140.0,
            height: 170.0,
        };
        let viewport = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 500.0,
            height: 260.0,
        };

        let translation = context_menu_translation(bounds, viewport, 190.0);
        let top = bounds.y + translation.y;

        assert_eq!(top, 72.0);
        assert!(top + bounds.height <= viewport.y + viewport.height - CONTEXT_MENU_EDGE_GAP);
    }

    #[test]
    fn context_menu_clamps_to_viewport_edges() {
        let bounds = Rectangle {
            x: 0.0,
            y: 0.0,
            width: 140.0,
            height: 100.0,
        };
        let viewport = Rectangle {
            x: 10.0,
            y: 30.0,
            width: 180.0,
            height: 130.0,
        };

        let translation = context_menu_translation(bounds, viewport, 0.0);
        let left = bounds.x + translation.x;
        let top = bounds.y + translation.y;

        assert_eq!(left, viewport.x + CONTEXT_MENU_EDGE_GAP);
        assert_eq!(top, viewport.y + CONTEXT_MENU_EDGE_GAP);
    }

    #[test]
    fn alternate_entry_rows_are_subtle_in_light_and_dark_designs() {
        for design in [Design::light(), Design::dark()] {
            let base = design.page();
            let alternate = alternate_entry_row_background(&design);

            assert_ne!(alternate, base);
            if design.is_dark {
                assert!(alternate.relative_luminance() > base.relative_luminance());
            } else {
                assert!(alternate.relative_luminance() < base.relative_luminance());
            }
            assert!(alternate.relative_contrast(base) < 1.4);
        }
    }
}
