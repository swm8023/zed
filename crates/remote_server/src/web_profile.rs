use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use extension::ExtensionManifest;
use language::LanguageConfig;
use serde_json::{Map, Value, json};
use settings::SemanticTokenRules;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read as _, Write},
    path::{Component, Path, PathBuf},
};

const MAX_PROFILE_ASSETS: usize = 24 << 20;
const MAX_CONFIG_FILE: usize = 1 << 20;

struct WebLanguageEntry {
    name: String,
    config_toml: String,
    lsp_adapters: Vec<String>,
    semantic_token_rules: Option<SemanticTokenRules>,
}

impl WebLanguageEntry {
    fn into_json(self) -> Result<Value> {
        let mut map = Map::new();
        map.insert("name".to_owned(), Value::String(self.name));
        map.insert("config_toml".to_owned(), Value::String(self.config_toml));
        map.insert("lsp_adapters".to_owned(), json!(self.lsp_adapters));
        if let Some(rules) = self.semantic_token_rules {
            map.insert("semantic_token_rules".to_owned(), serde_json::to_value(rules)?);
        }
        Ok(Value::Object(map))
    }
}

pub(super) fn write(output: impl Write) -> Result<()> {
    let profile = profile(paths::config_dir(), paths::extensions_dir())?;
    Ok(serde_json::to_writer(output, &profile)?)
}

fn profile(config_dir: &Path, extensions_dir: &Path) -> Result<Value> {
    let config = ProfileDirectory::open(config_dir);
    let raw_settings = config
        .as_ref()
        .and_then(|directory| directory.read_text(Path::new("settings.json"), MAX_CONFIG_FILE));
    let settings = raw_settings.map(|raw| match settings::resolve_user_settings_for_browser(&raw) {
        Ok(resolved) => resolved,
        Err(error) => {
            log::warn!("Could not resolve user settings for browser profile: {error:#}");
            raw
        }
    });

    let keymap = config
        .as_ref()
        .and_then(|directory| directory.read_text(Path::new("keymap.json"), MAX_CONFIG_FILE));
    let mut assets = Assets::default();

    if let Some(config) = config {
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

    let (languages, available_lsp_adapters) = collect_web_languages(extensions_dir);
    let languages: Vec<Value> = languages
        .into_iter()
        .map(WebLanguageEntry::into_json)
        .collect::<Result<_>>()?;

    Ok(json!({
        "settings": settings,
        "keymap": keymap,
        "assets": assets.entries,
        "languages": languages,
        "available_lsp_adapters": available_lsp_adapters,
    }))
}

fn collect_web_languages(extensions_dir: &Path) -> (Vec<WebLanguageEntry>, Vec<String>) {
    let mut languages: BTreeMap<String, WebLanguageEntry> = BTreeMap::new();
    let mut available_adapters: BTreeSet<String> = languages::builtin_available_lsp_adapters()
        .iter()
        .map(|name| (*name).to_owned())
        .collect();

    for builtin in languages::builtin_web_languages() {
        let name = builtin.name.to_string();
        let lsp_adapters: Vec<String> = builtin
            .lsp_adapters
            .into_iter()
            .map(str::to_owned)
            .collect();
        available_adapters.extend(lsp_adapters.iter().cloned());
        languages.insert(
            name.clone(),
            WebLanguageEntry {
                name,
                config_toml: builtin.config_toml,
                lsp_adapters,
                semantic_token_rules: builtin.semantic_token_rules,
            },
        );
    }

    let mut pending_language_adapters: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (language_name, adapter_name) in languages::builtin_extra_language_lsp_adapters() {
        pending_language_adapters
            .entry(language_name.to_owned())
            .or_default()
            .push(adapter_name.to_owned());
    }

    for extension_dir in installed_extension_dirs(extensions_dir) {
        let manifest = match ExtensionManifest::load_sync_with_languages(&extension_dir) {
            Ok(manifest) => manifest,
            Err(error) => {
                log::warn!(
                    "Skipping extension at {} in web-profile: {error:#}",
                    extension_dir.display()
                );
                continue;
            }
        };

        for language_rel_path in &manifest.languages {
            let language_dir = extension_dir.join(language_rel_path.as_std_path());
            let config_path = language_dir.join(LanguageConfig::FILE_NAME);
            let Ok(config_toml) = fs::read_to_string(&config_path) else {
                continue;
            };
            let Ok(parsed_config) = LanguageConfig::from_toml(&config_toml) else {
                log::warn!(
                    "Skipping invalid language config {} in web-profile",
                    config_path.display()
                );
                continue;
            };
            let semantic_token_rules = fs::read_to_string(language_dir.join("semantic_token_rules.json"))
                .ok()
                .and_then(|raw| settings::parse_json_with_comments::<SemanticTokenRules>(&raw).ok());
            let language_name = parsed_config.name.to_string();
            languages
                .entry(language_name.clone())
                .and_modify(|entry| {
                    entry.config_toml = config_toml.clone();
                    if semantic_token_rules.is_some() {
                        entry.semantic_token_rules = semantic_token_rules.clone();
                    }
                })
                .or_insert_with(|| WebLanguageEntry {
                    name: language_name,
                    config_toml,
                    lsp_adapters: Vec::new(),
                    semantic_token_rules,
                });
        }

        for (server_name, server_entry) in &manifest.language_servers {
            let server = server_name.0.to_string();
            available_adapters.insert(server.clone());
            for language_name in server_entry.languages() {
                pending_language_adapters
                    .entry(language_name.to_string())
                    .or_default()
                    .push(server.clone());
            }
        }
    }

    for (language_name, adapters) in pending_language_adapters {
        if let Some(entry) = languages.get_mut(&language_name) {
            for adapter in adapters {
                if !entry.lsp_adapters.contains(&adapter) {
                    entry.lsp_adapters.push(adapter);
                }
            }
        }
    }

    (
        languages.into_values().collect(),
        available_adapters.into_iter().collect(),
    )
}

fn installed_extension_dirs(extensions_dir: &Path) -> Vec<PathBuf> {
    let installed_root = extensions_dir.join("installed");
    let mut dirs = Vec::new();
    let Ok(entries) = fs::read_dir(&installed_root) else {
        return dirs;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            dirs.push(path);
        }
    }
    dirs.sort();
    dirs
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
    fn exports_full_user_settings_without_whitelist_or_format_override() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let config = temporary.path().join("config");
        let extensions = temporary.path().join("extensions");
        fs::create_dir(&config)?;
        fs::create_dir(&extensions)?;
        fs::write(
            config.join("settings.json"),
            r#"{
                // Match the desktop settings parser for JSONC files.
                "buffer_font_size": 18,
                "format_on_save": "on",
                "languages": {
                    "C++": {
                        "language_servers": ["clice", "!clangd"]
                    }
                },
                "terminal": {"env": {"LOCAL_SETTING": "desktop"}}
            }"#,
        )?;
        fs::write(config.join("keymap.json"), "[]")?;

        let exported = profile(&config, &extensions)?;
        let preferences: Value =
            serde_json::from_str(exported["settings"].as_str().context("missing settings")?)?;
        assert_eq!(exported["keymap"], json!("[]"));
        assert_eq!(preferences["buffer_font_size"].as_f64(), Some(18.0));
        assert_eq!(preferences["format_on_save"], "on");
        assert_eq!(
            preferences["languages"]["C++"]["language_servers"],
            json!(["clice", "!clangd"])
        );
        assert_eq!(preferences["terminal"]["env"]["LOCAL_SETTING"], "desktop");
        Ok(())
    }

    #[test]
    fn exports_builtin_and_installed_extension_languages_and_lsp_adapters() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let config = temporary.path().join("config");
        let extensions = temporary.path().join("extensions");
        let installed = extensions.join("installed");
        fs::create_dir_all(installed.join("clice"))?;
        fs::create_dir_all(installed.join("csharp/languages/csharp"))?;
        fs::create_dir_all(installed.join("broken"))?;
        fs::create_dir_all(installed.join("theme-only/themes"))?;

        fs::write(
            installed.join("clice/extension.toml"),
            r#"
id = "clice"
name = "clice"
version = "0.1.2"
schema_version = 1

[language_servers.clice]
languages = ["C++", "C"]
"#,
        )?;
        fs::write(
            installed.join("csharp/extension.toml"),
            r#"
id = "csharp"
name = "C#"
version = "1.3.0"
schema_version = 1

[language_servers.csharp-ls]
language = "CSharp"
"#,
        )?;
        fs::write(
            installed.join("csharp/languages/csharp/config.toml"),
            r#"
name = "CSharp"
grammar = "c_sharp"
path_suffixes = ["cs"]
line_comments = ["// "]
"#,
        )?;
        fs::write(installed.join("broken/extension.toml"), "not valid toml {{{")?;
        fs::write(
            installed.join("theme-only/extension.toml"),
            r#"
id = "theme-only"
name = "Theme Only"
version = "0.1.0"
schema_version = 1
"#,
        )?;

        let exported = profile(&config, &extensions)?;
        let languages = exported["languages"]
            .as_array()
            .context("missing languages array")?;
        let cpp = languages
            .iter()
            .find(|entry| entry["name"] == "C++")
            .context("missing built-in C++ language")?;
        let cpp_adapters: Vec<&str> = cpp["lsp_adapters"]
            .as_array()
            .context("missing C++ lsp_adapters")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(cpp_adapters.contains(&"clangd"));
        assert!(cpp_adapters.contains(&"clice"));
        assert!(
            cpp["semantic_token_rules"]
                .as_array()
                .is_some_and(|rules| !rules.is_empty())
        );

        let csharp = languages
            .iter()
            .find(|entry| entry["name"] == "CSharp")
            .context("missing extension CSharp language")?;
        assert!(
            csharp["config_toml"]
                .as_str()
                .context("missing CSharp config_toml")?
                .contains("path_suffixes = [\"cs\"]")
        );
        let csharp_adapters: Vec<&str> = csharp["lsp_adapters"]
            .as_array()
            .context("missing CSharp lsp_adapters")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(csharp_adapters.contains(&"csharp-ls"));

        let available: Vec<&str> = exported["available_lsp_adapters"]
            .as_array()
            .context("missing available_lsp_adapters")?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(available.contains(&"tailwindcss-language-server"));
        assert!(available.contains(&"clice"));
        assert!(available.contains(&"csharp-ls"));
        Ok(())
    }

    #[test]
    fn exports_fonts_when_present_in_config_dir() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let config = temporary.path().join("config");
        let extensions = temporary.path().join("extensions");
        fs::create_dir_all(config.join("fonts"))?;
        fs::write(
            config.join("settings.json"),
            r#"{"buffer_font_family": "Custom Font"}"#,
        )?;
        fs::write(config.join("fonts/custom.ttf"), b"font-bytes")?;

        let exported = profile(&config, &extensions)?;
        let assets = exported["assets"].as_object().context("missing assets")?;
        assert_eq!(
            assets.get("fonts/custom.ttf"),
            Some(&json!(STANDARD.encode(b"font-bytes")))
        );
        Ok(())
    }
}
