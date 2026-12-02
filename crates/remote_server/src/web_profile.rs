use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Read as _, Write},
    path::{Component, Path, PathBuf},
};

const MAX_PROFILE_ASSETS: usize = 24 << 20;
const MAX_CONFIG_FILE: usize = 1 << 20;

const WEB_SETTINGS_WITH_DEFAULTS: &[&str] = &[
    "ui_font_size",
    "buffer_font_family",
    "buffer_font_size",
    "base_keymap",
    "gutter",
    "inlay_hints",
    "show_whitespaces",
    "project_panel",
    "git_panel",
    "tabs",
];

const WEB_SETTINGS: &[&str] = &[
    "ui_font_family",
    "ui_font_weight",
    "ui_font_features",
    "ui_font_fallbacks",
    "buffer_font_weight",
    "buffer_font_features",
    "buffer_font_fallbacks",
    "buffer_line_height",
    "relative_line_numbers",
    "current_line_highlight",
    "outline_panel",
    "tab_bar",
    "toolbar",
    "scrollbar",
    "tab_size",
    "hard_tabs",
    "soft_wrap",
    "cursor_shape",
];

pub(super) fn write(output: impl Write) -> Result<()> {
    let profile = profile(paths::config_dir())?;
    Ok(serde_json::to_writer(output, &profile)?)
}

fn profile(config_dir: &Path) -> Result<Value> {
    let config = ProfileDirectory::open(config_dir);
    let mut preferences: Map<String, Value> = config
        .as_ref()
        .and_then(|directory| directory.read_text(Path::new("settings.json"), MAX_CONFIG_FILE))
        .and_then(|raw| settings::parse_json_with_comments(&raw).ok())
        .unwrap_or_default();
    preferences.retain(|key, _| {
        WEB_SETTINGS.contains(&key.as_str()) || WEB_SETTINGS_WITH_DEFAULTS.contains(&key.as_str())
    });
    let defaults: Map<String, Value> =
        settings::parse_json_with_comments(&settings::default_settings())?;
    for (key, mut value) in defaults {
        if WEB_SETTINGS_WITH_DEFAULTS.contains(&key.as_str()) {
            if let Some(user_value) = preferences.remove(&key) {
                util::merge_non_null_json_value_into(user_value, &mut value);
            }
            preferences.insert(key, value);
        }
    }
    // Formatters can run project tools on the Hub. Browser saves are explicit.
    preferences.insert("format_on_save".into(), json!("off"));

    let keymap = config
        .as_ref()
        .and_then(|directory| directory.read_text(Path::new("keymap.json"), MAX_CONFIG_FILE));
    let mut assets = Assets::default();

    if let Some(config) = config {
        if preferences.contains_key("ui_font_family")
            || preferences.contains_key("buffer_font_family")
        {
            for path in config.entries(Path::new("fonts")) {
                if matches!(
                    path.extension().and_then(|ext| ext.to_str()),
                    Some("ttf" | "otf" | "ttc")
                ) && let Some(data) = config.read(&path, assets.remaining())
                    && let Some(name) = path.file_name().and_then(|name| name.to_str())
                {
                    assets.insert(format!("fonts/{name}"), data);
                }
            }
        }
    }

    Ok(json!({
        "settings": serde_json::to_string(&preferences)?,
        "keymap": keymap,
        "assets": assets.entries,
    }))
}

#[derive(Default)]
struct Assets {
    entries: BTreeMap<String, String>,
    total: usize,
}

impl Assets {
    fn remaining(&self) -> usize {
        MAX_PROFILE_ASSETS - self.total
    }

    fn insert(&mut self, path: String, bytes: Vec<u8>) -> bool {
        if bytes.len() > self.remaining() {
            return false;
        }
        self.total += bytes.len();
        self.entries.insert(path, STANDARD.encode(bytes));
        true
    }
}

struct ProfileDirectory(PathBuf);

impl ProfileDirectory {
    fn open(path: &Path) -> Option<Self> {
        let resolved = fs::canonicalize(path).ok()?;
        resolved.is_dir().then_some(Self(resolved))
    }

    fn resolve(&self, relative: &Path) -> Option<PathBuf> {
        if relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        {
            return None;
        }
        let resolved = fs::canonicalize(self.0.join(relative)).ok()?;
        resolved.starts_with(&self.0).then_some(resolved)
    }

    fn entries(&self, relative: &Path) -> Vec<PathBuf> {
        let mut entries: Vec<_> = self
            .resolve(relative)
            .and_then(|path| fs::read_dir(path).ok())
            .into_iter()
            .flatten()
            .filter_map(|entry| Some(relative.join(entry.ok()?.file_name())))
            .collect();
        entries.sort();
        entries
    }

    fn read(&self, relative: &Path, max: usize) -> Option<Vec<u8>> {
        let file = File::open(self.resolve(relative)?).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() > max as u64 {
            return None;
        }
        let mut buffer = Vec::new();
        file.take(max as u64 + 1).read_to_end(&mut buffer).ok()?;
        (buffer.len() <= max).then_some(buffer)
    }

    fn read_text(&self, relative: &Path, max: usize) -> Option<String> {
        let text = String::from_utf8(self.read(relative, max)?).ok()?;
        Some(
            text.strip_prefix('\u{feff}')
                .map(str::to_owned)
                .unwrap_or(text),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;

    #[test]
    fn omits_custom_appearance_from_profile() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let config = temporary.path().join("config");
        let installed = temporary.path().join("installed");
        let extension = installed.join("vscode");
        fs::create_dir(&config)?;
        fs::create_dir_all(extension.join("themes"))?;
        fs::create_dir(extension.join("icon_themes"))?;
        fs::create_dir(extension.join("icons"))?;
        fs::write(
            config.join("settings.json"),
            r#"{
                // Match the desktop settings parser for JSONC files.
                "theme": "VSCode Dark Modern",
                "icon_theme": "VSCode Icons for Zed (Dark)",
                "unrelated": "private",
            }"#,
        )?;
        fs::write(config.join("keymap.json"), "[]")?;
        fs::write(
            extension.join("themes/vscode.json"),
            r#"{"themes":[{"name":"VSCode Dark Modern"},{"name":"Other"}]}"#,
        )?;
        fs::write(
            extension.join("icon_themes/vscode.json"),
            r#"{"themes":[
                {"name":"VSCode Icons for Zed (Dark)","file_icons":{
                    "file":{"path":"./icons/file.svg"},
                    "outside":{"path":"icons/../private.svg"}
                }},
                {"name":"Other","file_icons":{"other":{"path":"icons/other.svg"}}}
            ]}"#,
        )?;
        fs::write(extension.join("icons/file.svg"), "<svg/>")?;
        fs::write(extension.join("icons/other.svg"), "<svg/>")?;
        fs::write(extension.join("private.svg"), "<svg/>")?;

        let profile = profile(&config)?;
        let preferences: Value =
            serde_json::from_str(profile["settings"].as_str().context("missing settings")?)?;
        assert_eq!(profile["keymap"], json!("[]"));
        assert!(preferences.get("theme").is_none());
        assert!(preferences.get("icon_theme").is_none());
        assert_eq!(preferences["format_on_save"], "off");
        assert!(preferences.get("unrelated").is_none());
        let assets = profile["assets"].as_object().context("missing assets")?;
        assert!(assets.is_empty());
        Ok(())
    }

    #[test]
    fn exports_shared_defaults_with_partial_user_overrides() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let config_dir = temporary.path().join("config");

        let preferences = profile(&config_dir)?;
        let preferences: Value = serde_json::from_str(
            preferences["settings"]
                .as_str()
                .context("missing settings")?,
        )?;
        assert_eq!(preferences["ui_font_size"], 16);
        assert_eq!(preferences["buffer_font_family"], "Cascadia Code");
        assert_eq!(preferences["buffer_font_size"], 14);
        assert_eq!(preferences["base_keymap"], "VSCode");
        assert_eq!(preferences["show_whitespaces"], "all");
        assert_eq!(preferences["gutter"]["breakpoints"], true);
        assert_eq!(preferences["gutter"]["runnables"], true);
        assert_eq!(preferences["inlay_hints"]["enabled"], false);
        assert_eq!(preferences["project_panel"]["dock"], "left");
        assert_eq!(preferences["project_panel"]["hide_hidden"], true);
        assert_eq!(preferences["git_panel"]["group_by"], "none");
        assert_eq!(preferences["git_panel"]["tree_view"], true);
        assert_eq!(preferences["tabs"]["file_icons"], true);
        assert_eq!(preferences["tabs"]["git_status"], true);
        assert_eq!(preferences["tabs"]["show_close_button"], "always");
        assert!(preferences.get("theme").is_none());

        fs::create_dir(&config_dir)?;
        fs::write(
            config_dir.join("settings.json"),
            r#"{
                "buffer_font_size": 18,
                "project_panel": {"dock": "right"},
                "tabs": {"file_icons": false, "git_status": null},
                "terminal": {"env": {"LOCAL_SETTING": "desktop"}},
            }"#,
        )?;
        let preferences = profile(&config_dir)?;
        let preferences: Value = serde_json::from_str(
            preferences["settings"]
                .as_str()
                .context("missing settings")?,
        )?;
        assert_eq!(preferences["buffer_font_size"], 18);
        assert_eq!(preferences["project_panel"]["dock"], "right");
        assert_eq!(preferences["project_panel"]["hide_hidden"], true);
        assert_eq!(preferences["tabs"]["file_icons"], false);
        assert_eq!(preferences["tabs"]["git_status"], true);
        assert_eq!(preferences["tabs"]["show_close_button"], "always");
        assert!(preferences.get("terminal").is_none());
        Ok(())
    }
}
