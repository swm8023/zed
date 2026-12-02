use anyhow::Result;
use collections::IndexMap;
use strum::IntoEnumIterator;
use theme_settings::{
    FontStyleContent, FontWeightContent, HighlightStyleContent, StatusColorsContent,
    ThemeColorsContent, ThemeContent, ThemeStyleContent, WindowBackgroundContent,
};

use crate::ThemeMetadata;
use crate::vscode::{VsCodeTheme, VsCodeTokenScope};

use super::ZedSyntaxToken;

pub(crate) fn try_parse_font_weight(font_style: &str) -> Option<FontWeightContent> {
    match font_style {
        style if style.contains("bold") => Some(FontWeightContent::BOLD),
        _ => None,
    }
}

pub(crate) fn try_parse_font_style(font_style: &str) -> Option<FontStyleContent> {
    match font_style {
        style if style.contains("italic") => Some(FontStyleContent::Italic),
        style if style.contains("oblique") => Some(FontStyleContent::Oblique),
        _ => None,
    }
}

pub struct VsCodeThemeConverter {
    theme: VsCodeTheme,
    theme_metadata: ThemeMetadata,
    syntax_overrides: IndexMap<String, Vec<String>>,
}

impl VsCodeThemeConverter {
    pub fn new(
        theme: VsCodeTheme,
        theme_metadata: ThemeMetadata,
        syntax_overrides: IndexMap<String, Vec<String>>,
    ) -> Self {
        Self {
            theme,
            theme_metadata,
            syntax_overrides,
        }
    }

    pub fn convert(self) -> Result<ThemeContent> {
        let appearance = self.theme_metadata.appearance.into();

        let status_colors = self.convert_status_colors()?;
        let theme_colors = self.convert_theme_colors()?;
        let syntax_theme = self.convert_syntax_theme()?;

        Ok(ThemeContent {
            name: self.theme_metadata.name,
            appearance,
            style: ThemeStyleContent {
                window_background_appearance: Some(WindowBackgroundContent::Opaque),
                accents: Vec::new(), //TODO can we read this from the theme?
                colors: theme_colors,
                status: status_colors,
                players: Vec::new(),
                syntax: syntax_theme,
            },
        })
    }

    fn convert_status_colors(&self) -> Result<StatusColorsContent> {
        let vscode_colors = &self.theme.colors;
        let git = &vscode_colors.git_decoration;

        let vscode_base_status_colors = StatusColorsContent {
            hint: Some("#969696ff".into()),
            ..Default::default()
        };

        Ok(StatusColorsContent {
            conflict: git
                .conflicting_resource_foreground
                .as_deref()
                .map(Into::into),
            created: git
                .added_resource_foreground
                .as_deref()
                .or(git.untracked_resource_foreground.as_deref())
                .or(vscode_colors.editor_gutter.added_background.as_deref())
                .map(Into::into),
            deleted: git
                .deleted_resource_foreground
                .as_deref()
                .or(vscode_colors.editor_gutter.deleted_background.as_deref())
                .map(Into::into),
            error: vscode_colors
                .editor_error
                .foreground
                .as_deref()
                .map(Into::into),
            error_background: vscode_colors
                .editor_error
                .background
                .as_deref()
                .map(Into::into),
            error_border: vscode_colors.editor_error.border.as_deref().map(Into::into),
            hidden: vscode_colors
                .tab
                .inactive_foreground
                .as_deref()
                .map(Into::into),
            hint: vscode_colors
                .editor_inlay_hint
                .foreground
                .as_deref()
                .map(Into::into)
                .or(vscode_base_status_colors.hint),
            hint_border: vscode_colors.editor_hint.border.as_deref().map(Into::into),
            ignored: vscode_colors
                .git_decoration
                .ignored_resource_foreground
                .as_deref()
                .map(Into::into),
            info: vscode_colors
                .editor_info
                .foreground
                .as_deref()
                .map(Into::into),
            info_background: vscode_colors
                .editor_info
                .background
                .as_deref()
                .map(Into::into),
            info_border: vscode_colors.editor_info.border.as_deref().map(Into::into),
            modified: git
                .modified_resource_foreground
                .as_deref()
                .or(vscode_colors.editor_gutter.modified_background.as_deref())
                .map(Into::into),
            // renamed: None,
            // success: None,
            warning: vscode_colors
                .editor_warning
                .foreground
                .as_deref()
                .map(Into::into),
            warning_background: vscode_colors
                .editor_warning
                .background
                .as_deref()
                .map(Into::into),
            warning_border: vscode_colors
                .editor_warning
                .border
                .as_deref()
                .map(Into::into),
            ..Default::default()
        })
    }

    fn convert_theme_colors(&self) -> Result<ThemeColorsContent> {
        let vscode_colors = &self.theme.colors;
        let tab = &vscode_colors.tab;
        let list = &vscode_colors.list;
        let gutter = &vscode_colors.editor_gutter;

        let vscode_panel_border = vscode_colors.panel.border.clone();
        let vscode_tab_inactive_background = vscode_colors.tab.inactive_background.clone();
        let vscode_editor_foreground = vscode_colors.editor.foreground.clone();
        let vscode_editor_background = vscode_colors.editor.background.clone();
        let vscode_scrollbar_slider_background = vscode_colors.scrollbar_slider.background.clone();
        let vscode_token_colors_foreground = self
            .theme
            .token_colors
            .iter()
            .find(|token_color| token_color.scope.is_none())
            .and_then(|token_color| token_color.settings.foreground.as_ref())
            .cloned();

        Ok(ThemeColorsContent {
            border: vscode_panel_border.as_deref().map(Into::into),
            border_variant: vscode_panel_border.as_deref().map(Into::into),
            border_focused: vscode_colors.focus_border.as_deref().map(Into::into),
            border_selected: vscode_panel_border.as_deref().map(Into::into),
            border_transparent: vscode_panel_border.as_deref().map(Into::into),
            border_disabled: vscode_panel_border.as_deref().map(Into::into),
            elevated_surface_background: vscode_colors
                .dropdown
                .background
                .as_deref()
                .map(Into::into),
            surface_background: vscode_colors.panel.background.as_deref().map(Into::into),
            background: vscode_editor_background.as_deref().map(Into::into),
            element_background: vscode_colors.button.background.as_deref().map(Into::into),
            element_hover: vscode_colors
                .list
                .hover_background
                .as_deref()
                .map(Into::into),
            element_selected: vscode_colors
                .list
                .active_selection_background
                .as_deref()
                .map(Into::into),
            drop_target_background: vscode_colors
                .list
                .drop_background
                .as_deref()
                .map(Into::into),
            ghost_element_hover: vscode_colors
                .list
                .hover_background
                .as_deref()
                .map(Into::into),
            ghost_element_selected: vscode_colors
                .list
                .active_selection_background
                .as_deref()
                .map(Into::into),
            text: vscode_colors
                .foreground
                .clone()
                .or(vscode_token_colors_foreground.clone())
                .as_deref()
                .map(Into::into),
            text_muted: vscode_colors
                .tab
                .inactive_foreground
                .as_deref()
                .map(Into::into),
            text_disabled: vscode_colors.disabled_foreground.as_deref().map(Into::into),
            text_placeholder: vscode_colors
                .input
                .placeholder_foreground
                .as_deref()
                .map(Into::into),
            icon: vscode_colors.icon.foreground.as_deref().map(Into::into),
            status_bar_background: vscode_colors
                .status_bar
                .background
                .as_deref()
                .map(Into::into),
            title_bar_background: vscode_colors
                .title_bar
                .active_background
                .as_deref()
                .map(Into::into),
            title_bar_inactive_background: vscode_colors
                .title_bar
                .inactive_background
                .as_deref()
                .map(Into::into),
            toolbar_background: vscode_colors
                .breadcrumb
                .background
                .clone()
                .or(vscode_editor_background.clone())
                .as_deref()
                .map(Into::into),
            tab_bar_background: vscode_colors
                .editor_group_header
                .tabs_background
                .as_deref()
                .map(Into::into),
            tab_inactive_background: vscode_tab_inactive_background.as_deref().map(Into::into),
            tab_active_background: vscode_colors
                .tab
                .active_background
                .clone()
                .or(vscode_tab_inactive_background)
                .as_deref()
                .map(Into::into),
            tab_active_foreground: tab.active_foreground.as_deref().map(Into::into),
            tab_inactive_foreground: tab.inactive_foreground.as_deref().map(Into::into),
            tab_border: tab.border.as_deref().map(Into::into),
            tab_active_border_top: tab.active_border_top.as_deref().map(Into::into),
            tab_hover_background: tab.hover_background.as_deref().map(Into::into),
            tab_unfocused_active_background: tab
                .unfocused_active_background
                .as_deref()
                .map(Into::into),
            tab_unfocused_inactive_background: tab
                .unfocused_inactive_background
                .as_deref()
                .map(Into::into),
            tab_unfocused_active_foreground: tab
                .unfocused_active_foreground
                .as_deref()
                .map(Into::into),
            tab_unfocused_inactive_foreground: tab
                .unfocused_inactive_foreground
                .as_deref()
                .map(Into::into),
            tab_unfocused_active_border_top: tab
                .unfocused_active_border_top
                .as_deref()
                .map(Into::into),
            tab_unfocused_hover_background: tab
                .unfocused_hover_background
                .as_deref()
                .map(Into::into),
            search_match_background: vscode_colors
                .editor
                .find_match_background
                .as_deref()
                .map(Into::into),
            panel_background: vscode_colors
                .side_bar
                .background
                .as_deref()
                .or(vscode_colors.panel.background.as_deref())
                .map(Into::into),
            panel_focused_border: list.focus_outline.as_deref().map(Into::into),
            panel_indent_guide: vscode_colors
                .tree
                .inactive_indent_guides_stroke
                .as_deref()
                .map(Into::into),
            panel_indent_guide_active: vscode_colors
                .tree
                .indent_guides_stroke
                .as_deref()
                .map(Into::into),
            panel_foreground: vscode_colors.side_bar.foreground.as_deref().map(Into::into),
            panel_active_selection_background: list
                .active_selection_background
                .as_deref()
                .map(Into::into),
            panel_active_selection_foreground: list
                .active_selection_foreground
                .as_deref()
                .map(Into::into),
            panel_inactive_selection_background: list
                .inactive_selection_background
                .as_deref()
                .map(Into::into),
            panel_inactive_selection_foreground: list
                .inactive_selection_foreground
                .as_deref()
                .map(Into::into),
            version_control_added: gutter.added_background.as_deref().map(Into::into),
            version_control_deleted: gutter.deleted_background.as_deref().map(Into::into),
            version_control_modified: gutter.modified_background.as_deref().map(Into::into),
            pane_group_border: vscode_colors.editor_group.border.as_deref().map(Into::into),
            scrollbar_thumb_background: vscode_scrollbar_slider_background
                .as_deref()
                .map(Into::into),
            scrollbar_thumb_hover_background: vscode_colors
                .scrollbar_slider
                .hover_background
                .as_deref()
                .map(Into::into),
            scrollbar_thumb_active_background: vscode_colors
                .scrollbar_slider
                .active_background
                .as_deref()
                .map(Into::into),
            scrollbar_thumb_border: vscode_scrollbar_slider_background
                .as_deref()
                .map(Into::into),
            scrollbar_track_background: vscode_editor_background.as_deref().map(Into::into),
            scrollbar_track_border: vscode_colors
                .editor_overview_ruler
                .border
                .as_deref()
                .map(Into::into),
            minimap_thumb_background: vscode_colors
                .minimap_slider
                .background
                .as_deref()
                .map(Into::into),
            minimap_thumb_hover_background: vscode_colors
                .minimap_slider
                .hover_background
                .as_deref()
                .map(Into::into),
            minimap_thumb_active_background: vscode_colors
                .minimap_slider
                .active_background
                .as_deref()
                .map(Into::into),
            editor_foreground: vscode_editor_foreground
                .or(vscode_token_colors_foreground)
                .as_deref()
                .map(Into::into),
            editor_background: vscode_editor_background.as_deref().map(Into::into),
            editor_gutter_background: vscode_editor_background.as_deref().map(Into::into),
            editor_active_line_background: vscode_colors
                .editor
                .line_highlight_background
                .as_deref()
                .map(Into::into),
            editor_line_number: vscode_colors
                .editor_line_number
                .foreground
                .as_deref()
                .map(Into::into),
            editor_active_line_number: vscode_colors
                .editor_line_number
                .active_foreground
                .as_deref()
                .map(Into::into),
            editor_document_highlight_read_background: vscode_colors
                .editor
                .word_highlight_background
                .as_deref()
                .map(Into::into),
            editor_document_highlight_write_background: vscode_colors
                .editor
                .word_highlight_strong_background
                .as_deref()
                .map(Into::into),
            editor_diff_hunk_added_background: vscode_colors
                .diff_editor
                .inserted_line_background
                .as_deref()
                .or(vscode_colors
                    .diff_editor
                    .inserted_text_background
                    .as_deref())
                .map(Into::into),
            editor_diff_hunk_deleted_background: vscode_colors
                .diff_editor
                .removed_line_background
                .as_deref()
                .or(vscode_colors.diff_editor.removed_text_background.as_deref())
                .map(Into::into),
            editor_wrap_guide: vscode_panel_border.as_deref().map(Into::into),
            editor_active_wrap_guide: vscode_panel_border.as_deref().map(Into::into),
            editor_document_highlight_bracket_background: vscode_colors
                .editor_bracket_match
                .background
                .as_deref()
                .map(Into::into),
            terminal_background: vscode_colors.terminal.background.as_deref().map(Into::into),
            terminal_foreground: vscode_colors.terminal.foreground.as_deref().map(Into::into),
            terminal_ansi_black: vscode_colors.terminal.ansi_black.as_deref().map(Into::into),
            terminal_ansi_bright_black: vscode_colors
                .terminal
                .ansi_bright_black
                .as_deref()
                .map(Into::into),
            terminal_ansi_red: vscode_colors.terminal.ansi_red.as_deref().map(Into::into),
            terminal_ansi_bright_red: vscode_colors
                .terminal
                .ansi_bright_red
                .as_deref()
                .map(Into::into),
            terminal_ansi_green: vscode_colors.terminal.ansi_green.as_deref().map(Into::into),
            terminal_ansi_bright_green: vscode_colors
                .terminal
                .ansi_bright_green
                .as_deref()
                .map(Into::into),
            terminal_ansi_yellow: vscode_colors
                .terminal
                .ansi_yellow
                .as_deref()
                .map(Into::into),
            terminal_ansi_bright_yellow: vscode_colors
                .terminal
                .ansi_bright_yellow
                .as_deref()
                .map(Into::into),
            terminal_ansi_blue: vscode_colors.terminal.ansi_blue.as_deref().map(Into::into),
            terminal_ansi_bright_blue: vscode_colors
                .terminal
                .ansi_bright_blue
                .as_deref()
                .map(Into::into),
            terminal_ansi_magenta: vscode_colors
                .terminal
                .ansi_magenta
                .as_deref()
                .map(Into::into),
            terminal_ansi_bright_magenta: vscode_colors
                .terminal
                .ansi_bright_magenta
                .as_deref()
                .map(Into::into),
            terminal_ansi_cyan: vscode_colors.terminal.ansi_cyan.as_deref().map(Into::into),
            terminal_ansi_bright_cyan: vscode_colors
                .terminal
                .ansi_bright_cyan
                .as_deref()
                .map(Into::into),
            terminal_ansi_white: vscode_colors.terminal.ansi_white.as_deref().map(Into::into),
            terminal_ansi_bright_white: vscode_colors
                .terminal
                .ansi_bright_white
                .as_deref()
                .map(Into::into),
            link_text_hover: vscode_colors
                .text_link
                .active_foreground
                .as_deref()
                .map(Into::into),
            ..Default::default()
        })
    }

    fn convert_syntax_theme(&self) -> Result<IndexMap<String, HighlightStyleContent>> {
        let mut highlight_styles = IndexMap::default();

        for syntax_token in ZedSyntaxToken::iter() {
            let override_match = self
                .syntax_overrides
                .get(&syntax_token.to_string())
                .and_then(|scope| {
                    self.theme.token_colors.iter().find(|token_color| {
                        token_color.scope == Some(VsCodeTokenScope::Many(scope.clone()))
                    })
                });

            let best_match = override_match
                .or_else(|| syntax_token.find_best_token_color_match(&self.theme.token_colors))
                .or_else(|| {
                    syntax_token.fallbacks().iter().find_map(|fallback| {
                        fallback.find_best_token_color_match(&self.theme.token_colors)
                    })
                });

            let Some(token_color) = best_match else {
                log::warn!("No matching token color found for '{syntax_token}'");
                continue;
            };

            log::info!(
                "Matched '{syntax_token}' to '{}'",
                token_color
                    .name
                    .clone()
                    .or_else(|| token_color
                        .scope
                        .as_ref()
                        .map(|scope| format!("{:?}", scope)))
                    .unwrap_or_else(|| "no identifier".to_string())
            );

            let highlight_style = HighlightStyleContent {
                color: token_color.settings.foreground.as_deref().map(Into::into),
                background_color: token_color.settings.background.as_deref().map(Into::into),
                font_style: token_color
                    .settings
                    .font_style
                    .as_ref()
                    .and_then(|style| try_parse_font_style(style)),
                font_weight: token_color
                    .settings
                    .font_style
                    .as_ref()
                    .and_then(|style| try_parse_font_weight(style)),
            };

            if highlight_style.is_empty() {
                continue;
            }

            highlight_styles.insert(syntax_token.to_string(), highlight_style);
        }

        Ok(highlight_styles)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ThemeAppearanceJson;
    use serde_json::json;

    #[test]
    fn imports_independent_decoration_and_selection_colors() -> Result<()> {
        let source = serde_json::from_value(json!({
            "tokenColors": [],
            "colors": {
                "editorGutter.modifiedBackground": "#0078D4",
                "gitDecoration.modifiedResourceForeground": "#E5BA7D",
                "list.activeSelectionForeground": "#EDEDED",
                "list.inactiveSelectionBackground": "#2C2D2E",
                "tab.activeBackground": "#121314",
                "tab.activeBorderTop": "#3994BC",
                "tab.unfocusedActiveBorderTop": "#2B2B2B"
            }
        }))?;
        let metadata = ThemeMetadata {
            name: "Test".into(),
            file_name: String::new(),
            appearance: ThemeAppearanceJson::Dark,
        };
        let theme = VsCodeThemeConverter::new(source, metadata, IndexMap::default()).convert()?;
        let style = serde_json::to_value(theme.style)?;

        assert_eq!(style["modified"], "#E5BA7D");
        assert_eq!(style["version_control.modified"], "#0078D4");
        assert_eq!(style["panel.active_selection_foreground"], "#EDEDED");
        assert_eq!(style["panel.inactive_selection_background"], "#2C2D2E");
        assert_eq!(style["tab.active_background"], "#121314");
        assert_eq!(style["tab.active_border_top"], "#3994BC");
        assert_eq!(style["tab.unfocused_active_border_top"], "#2B2B2B");
        Ok(())
    }
}
