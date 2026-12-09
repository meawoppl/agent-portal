//! Explicit project plugin selection shared by launcher inventory and preview.

use std::{fs::File, io::Read, path::Path};

pub(crate) const PROJECT_PLUGIN_CONFIG: &str = ".portal/plugins.toml";
const MAX_CONFIG_BYTES: u64 = 64 * 1024;

#[derive(Default, serde::Deserialize)]
pub(crate) struct ProjectPlugins {
    #[serde(default)]
    suggested_plugins: Vec<ProjectPlugin>,
}

#[derive(serde::Deserialize)]
struct ProjectPlugin {
    name: String,
}

impl ProjectPlugins {
    /// The nearest project declaration takes precedence, including an empty
    /// or invalid file. A broken child config must not activate parent plugins.
    pub(crate) fn load(root: &Path) -> Self {
        let Ok(root) = root.canonicalize() else {
            return Self::default();
        };
        for directory in root.ancestors() {
            let path = directory.join(PROJECT_PLUGIN_CONFIG);
            match path.symlink_metadata() {
                Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_CONFIG_BYTES => {
                    let mut raw = String::new();
                    if File::open(path)
                        .and_then(|file| file.take(MAX_CONFIG_BYTES + 1).read_to_string(&mut raw))
                        .is_ok_and(|len| len as u64 <= MAX_CONFIG_BYTES)
                    {
                        return toml::from_str(&raw).unwrap_or_default();
                    }
                    return Self::default();
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                _ => return Self::default(),
            }
        }
        Self::default()
    }

    pub(crate) fn reason(&self, plugin: &str) -> Option<String> {
        self.suggested_plugins
            .iter()
            .any(|entry| entry.name == plugin)
            .then(|| format!("Listed in {PROJECT_PLUGIN_CONFIG}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn only_explicit_entries_match_and_nearest_config_wins() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        fs::write(root.join("board.kicad_pcb"), "").unwrap();
        fs::write(root.join("archive.zip"), "").unwrap();
        assert!(ProjectPlugins::load(root).reason("kicadmium").is_none());

        fs::create_dir(root.join(".portal")).unwrap();
        fs::write(
            root.join(PROJECT_PLUGIN_CONFIG),
            "[[suggested_plugins]]\nname = \"kicadmium\"\nsource = \"ignored\"",
        )
        .unwrap();
        let child = root.join("nested");
        fs::create_dir_all(child.join(".portal")).unwrap();
        assert!(ProjectPlugins::load(&child).reason("kicadmium").is_some());
        assert!(ProjectPlugins::load(&child).reason("kicad").is_none());

        for content in ["suggested_plugins = []", "invalid = ["] {
            fs::write(child.join(PROJECT_PLUGIN_CONFIG), content).unwrap();
            assert!(ProjectPlugins::load(&child).reason("kicadmium").is_none());
        }
    }
}
