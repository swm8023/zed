use anyhow::{Context as _, Result, anyhow};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use extension::ExtensionManifest;
use language::{LanguageConfig, QueryFile};
use serde_json::{Map, Value, json};
use settings::SemanticTokenRules;
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read as _, Write},
    path::{Component, Path, PathBuf},
};

const MAX_PROFILE_ASSETS: usize = 24 << 20;
const MAX_CONFIG_FILE: usize = 1 << 20;
const MAX_EXTENSION_GRAMMAR_BYTES: usize = 32 << 20;
const MAX_EXTENSION_QUERY_BYTES: usize = 1 << 20;

struct WebLanguageEntry {
    name: String,
    builtin_asset: Option<String>,
    config_toml: String,
    lsp_adapters: Vec<String>,
    semantic_token_rules: Option<SemanticTokenRules>,
}

impl WebLanguageEntry {
    fn into_json(self) -> Result<Value> {
        let mut map = Map::new();
        map.insert("name".to_owned(), Value::String(self.name));
        if let Some(builtin_asset) = self.builtin_asset {
            map.insert("builtin_asset".to_owned(), Value::String(builtin_asset));
        }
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

    let (languages, available_lsp_adapters, extension_grammars) =
        collect_web_languages(extensions_dir);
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
        "extension_grammars": extension_grammars,
    }))
}

fn collect_web_languages(
    extensions_dir: &Path,
) -> (Vec<WebLanguageEntry>, Vec<String>, BTreeMap<String, String>) {
    let mut languages: BTreeMap<String, WebLanguageEntry> = BTreeMap::new();
    let mut available_adapters: BTreeSet<String> = languages::builtin_available_lsp_adapters()
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let mut extension_grammars: BTreeMap<String, String> = BTreeMap::new();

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
                builtin_asset: Some(builtin.asset_name.to_owned()),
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

        for grammar_name in manifest.grammars.keys() {
            let Some(grammar_path) = resolve_extension_grammar_path(&extension_dir, grammar_name)
            else {
                continue;
            };
            if let Ok(bytes) = read_bounded_file(&grammar_path, MAX_EXTENSION_GRAMMAR_BYTES) {
                extension_grammars.insert(grammar_name.to_string(), sha256_hex(&bytes));
            }
        }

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
                    if entry.builtin_asset.is_none() {
                        entry.config_toml = config_toml.clone();
                    }
                    if semantic_token_rules.is_some() {
                        entry.semantic_token_rules = semantic_token_rules.clone();
                    }
                })
                .or_insert_with(|| WebLanguageEntry {
                    name: language_name,
                    builtin_asset: None,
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
        extension_grammars,
    )
}

fn is_safe_single_component(name: &str) -> bool {
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn resolve_extension_grammar_path(extension_dir: &Path, grammar_name: &str) -> Option<PathBuf> {
    if !is_safe_single_component(grammar_name)
        || grammars::builtin_grammar_wasm_file(grammar_name).is_some()
    {
        return None;
    }
    let mut grammar_path = extension_dir.join("grammars");
    grammar_path.push(grammar_name);
    grammar_path.set_extension("wasm");
    grammar_path.is_file().then_some(grammar_path)
}

fn read_bounded_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    anyhow::ensure!(metadata.is_file(), "not a regular file");
    anyhow::ensure!(
        metadata.len() <= max_bytes as u64,
        "file exceeds maximum size of {max_bytes} bytes"
    );
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() <= max_bytes,
        "file exceeds maximum size of {max_bytes} bytes"
    );
    Ok(bytes)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

pub(crate) fn load_extension_grammar(
    extensions_dir: &Path,
    grammar_name: &str,
) -> Result<(Vec<u8>, String)> {
    anyhow::ensure!(
        is_safe_single_component(grammar_name),
        "invalid grammar name {grammar_name:?}"
    );
    anyhow::ensure!(
        grammars::builtin_grammar_wasm_file(grammar_name).is_none(),
        "grammar {grammar_name:?} is provided by built-in web assets"
    );

    let mut matched_path = None;
    for extension_dir in installed_extension_dirs(extensions_dir) {
        let Ok(manifest) = ExtensionManifest::load_sync_with_languages(&extension_dir) else {
            continue;
        };
        if manifest.grammars.contains_key(grammar_name)
            && let Some(path) = resolve_extension_grammar_path(&extension_dir, grammar_name)
        {
            matched_path = Some(path);
        }
    }

    let path = matched_path
        .with_context(|| format!("extension grammar {grammar_name:?} not found"))?;
    let bytes = read_bounded_file(&path, MAX_EXTENSION_GRAMMAR_BYTES)?;
    let sha256 = sha256_hex(&bytes);
    Ok((bytes, sha256))
}

pub(crate) fn load_extension_language_queries(
    extensions_dir: &Path,
    language_name: &str,
) -> Result<Vec<(String, String)>> {
    anyhow::ensure!(!language_name.is_empty(), "empty language name");
    let mut matched_dir = None;
    for extension_dir in installed_extension_dirs(extensions_dir) {
        let Ok(manifest) = ExtensionManifest::load_sync_with_languages(&extension_dir) else {
            continue;
        };
        for language_rel_path in &manifest.languages {
            let language_dir = extension_dir.join(language_rel_path.as_std_path());
            let config_path = language_dir.join(LanguageConfig::FILE_NAME);
            let Ok(config_toml) = fs::read_to_string(&config_path) else {
                continue;
            };
            let Ok(parsed_config) = LanguageConfig::from_toml(&config_toml) else {
                continue;
            };
            if parsed_config.name.as_ref() == language_name {
                matched_dir = Some(language_dir);
            }
        }
    }

    let language_dir = matched_dir
        .with_context(|| format!("extension language {language_name:?} not found"))?;
    let mut queries = BTreeMap::new();
    for entry in fs::read_dir(&language_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if file_name.parse::<QueryFile>().is_err() {
            continue;
        }
        let bytes = read_bounded_file(&path, MAX_EXTENSION_QUERY_BYTES)?;
        let contents = String::from_utf8(bytes)
            .map_err(|error| anyhow!("invalid UTF-8 in query file {file_name}: {error}"))?;
        queries.insert(file_name.to_owned(), contents);
    }

    Ok(queries.into_iter().collect())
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
        assert_eq!(cpp["builtin_asset"], json!("cpp"));
        assert!(csharp.get("builtin_asset").is_none());
        Ok(())
    }

    #[test]
    fn exports_extension_grammars_sha256_and_enforces_loader_boundaries() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let config = temporary.path().join("config");
        let extensions = temporary.path().join("extensions");
        let csharp_dir = extensions.join("installed/csharp");
        fs::create_dir_all(csharp_dir.join("grammars"))?;
        fs::create_dir_all(csharp_dir.join("languages/csharp"))?;
        fs::write(
            csharp_dir.join("extension.toml"),
            r#"
id = "csharp"
name = "C#"
version = "1.3.0"
schema_version = 1

[grammars.c_sharp]
repository = "https://example.invalid/c-sharp"
rev = "abc"

[grammars.rust]
repository = "https://example.invalid/rust"
rev = "def"
"#,
        )?;
        fs::write(
            csharp_dir.join("languages/csharp/config.toml"),
            "name = \"CSharp\"\ngrammar = \"c_sharp\"\npath_suffixes = [\"cs\"]\n",
        )?;
        fs::write(
            csharp_dir.join("languages/csharp/highlights.scm"),
            "(identifier) @variable\n",
        )?;
        fs::write(
            csharp_dir.join("languages/csharp/ignored.txt"),
            "not a query file\n",
        )?;
        let fake_wasm = b"\0asm\x01\0\0\0fake-csharp-grammar";
        fs::write(csharp_dir.join("grammars/c_sharp.wasm"), fake_wasm)?;
        fs::write(csharp_dir.join("grammars/rust.wasm"), b"should-not-override-builtin")?;
        fs::write(extensions.join("secret.wasm"), b"outside-installed")?;

        let exported = profile(&config, &extensions)?;
        let grammars = exported["extension_grammars"]
            .as_object()
            .context("missing extension_grammars")?;
        let expected_sha = sha256_hex(fake_wasm);
        assert_eq!(grammars.get("c_sharp"), Some(&json!(expected_sha)));
        assert!(!grammars.contains_key("rust"));

        let (loaded_bytes, loaded_sha) = load_extension_grammar(&extensions, "c_sharp")?;
        assert_eq!(loaded_bytes, fake_wasm);
        assert_eq!(loaded_sha, expected_sha);

        assert!(load_extension_grammar(&extensions, "../secret").is_err());
        assert!(load_extension_grammar(&extensions, "rust").is_err());
        assert!(load_extension_grammar(&extensions, "nonexistent").is_err());

        let queries = load_extension_language_queries(&extensions, "CSharp")?;
        assert_eq!(
            queries,
            vec![("highlights.scm".to_owned(), "(identifier) @variable\n".to_owned())]
        );
        assert!(load_extension_language_queries(&extensions, "UnknownLang").is_err());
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
