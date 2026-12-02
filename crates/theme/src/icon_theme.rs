use std::sync::{Arc, LazyLock};

use collections::HashMap;
use gpui::SharedString;

use crate::Appearance;

/// A family of icon themes.
pub struct IconThemeFamily {
    /// The unique ID for the icon theme family.
    pub id: String,
    /// The name of the icon theme family.
    pub name: SharedString,
    /// The author of the icon theme family.
    pub author: SharedString,
    /// The list of icon themes in the family.
    pub themes: Vec<IconTheme>,
}

/// An icon theme.
#[derive(Debug, PartialEq)]
pub struct IconTheme {
    /// The unique ID for the icon theme.
    pub id: String,
    /// The name of the icon theme.
    pub name: SharedString,
    /// The appearance of the icon theme (e.g., light or dark).
    pub appearance: Appearance,
    /// The icons used for directories.
    pub directory_icons: DirectoryIcons,
    /// The icons used for named directories.
    pub named_directory_icons: HashMap<String, DirectoryIcons>,
    /// The icons used for chevrons.
    pub chevron_icons: ChevronIcons,
    /// The mapping of file stems to their associated icon keys.
    pub file_stems: HashMap<String, String>,
    /// The mapping of file suffixes to their associated icon keys.
    pub file_suffixes: HashMap<String, String>,
    /// The mapping of icon keys to icon definitions.
    pub file_icons: HashMap<String, IconDefinition>,
}

/// The icons used for directories.
#[derive(Debug, PartialEq, Clone)]
pub struct DirectoryIcons {
    /// The path to the icon to use for a collapsed directory.
    pub collapsed: Option<SharedString>,
    /// The path to the icon to use for an expanded directory.
    pub expanded: Option<SharedString>,
}

/// The icons used for chevrons.
#[derive(Debug, PartialEq)]
pub struct ChevronIcons {
    /// The path to the icon to use for a collapsed chevron.
    pub collapsed: Option<SharedString>,
    /// The path to the icon to use for an expanded chevron.
    pub expanded: Option<SharedString>,
}

/// An icon definition.
#[derive(Debug, PartialEq)]
pub struct IconDefinition {
    /// The path to the icon file.
    pub path: SharedString,
}

/// The name of the default icon theme.
pub const DEFAULT_ICON_THEME_NAME: &str = "Seti";

#[derive(serde::Deserialize)]
struct SetiIcons {
    dark: SetiAssociations,
    light: SetiAssociations,
    file_icons: HashMap<String, String>,
}

#[derive(serde::Deserialize)]
struct SetiAssociations {
    file_names: HashMap<String, String>,
    file_extensions: HashMap<String, String>,
    language_ids: HashMap<String, String>,
    default: String,
}

static SETI: LazyLock<[Arc<IconTheme>; 2]> = LazyLock::new(|| {
    let icons: SetiIcons = serde_json::from_str(include_str!("../../../assets/icons/seti.json"))
        .expect("the built-in Seti icon data is valid");
    [
        (Appearance::Dark, icons.dark),
        (Appearance::Light, icons.light),
    ]
    .map(|(appearance, associations)| {
        let mut file_icons: HashMap<_, _> = icons
            .file_icons
            .iter()
            .map(|(name, path)| {
                (
                    name.clone(),
                    IconDefinition {
                        path: path.clone().into(),
                    },
                )
            })
            .collect();
        file_icons.insert(
            "default".into(),
            IconDefinition {
                path: icons.file_icons[&associations.default].clone().into(),
            },
        );
        for (language, icon) in associations.language_ids {
            if let Some(path) = icons.file_icons.get(&icon) {
                file_icons.insert(
                    language,
                    IconDefinition {
                        path: path.clone().into(),
                    },
                );
            }
        }
        Arc::new(IconTheme {
            id: if appearance.is_light() {
                "seti-light"
            } else {
                "seti-dark"
            }
            .into(),
            name: DEFAULT_ICON_THEME_NAME.into(),
            appearance,
            directory_icons: DirectoryIcons {
                collapsed: Some("icons/folder.svg".into()),
                expanded: Some("icons/folder_open.svg".into()),
            },
            named_directory_icons: HashMap::default(),
            chevron_icons: ChevronIcons {
                collapsed: Some("icons/chevron_right.svg".into()),
                expanded: Some("icons/chevron_down.svg".into()),
            },
            file_stems: associations.file_names,
            file_suffixes: associations.file_extensions,
            file_icons,
        })
    })
});

/// Returns the built-in Seti icons in the given appearance.
pub fn builtin_icon_theme(appearance: Appearance) -> Arc<IconTheme> {
    SETI[usize::from(appearance.is_light())].clone()
}

/// Returns the default icon theme.
pub fn default_icon_theme() -> Arc<IconTheme> {
    builtin_icon_theme(Appearance::Dark)
}
