use super::*;

pub fn install(
    source: &str,
    name: Option<&str>,
    reference: Option<&str>,
    force: bool,
) -> Result<()> {
    let spec = parse_source(source)?;
    let staging = materialize_source(&spec, reference)?;
    let source_root = staging.path().join(&spec.subdir);
    let manifest = load_manifest(&source_root)?;
    let install_name = name.unwrap_or(&manifest.name);
    validate_plugin_name(install_name)?;
    if install_name != manifest.name {
        bail!(
            "install name `{install_name}` does not match manifest name `{}`",
            manifest.name
        );
    }
    let revision = git_revision(staging.path());

    let registered = config::load_config().plugins.get(install_name).cloned();
    let dest = registered
        .as_ref()
        .map(|installed| PathBuf::from(&installed.path))
        .unwrap_or_else(|| config::plugin_root().join(install_name));
    recover_interrupted_replace(install_name, &dest)?;
    if registered.is_some() {
        if !force {
            bail!(
                "plugin `{install_name}` is already installed; use `agent-portal plugin update {install_name}` or `install --force`"
            );
        }
        if let Ok(runtime) = load_runtime(install_name) {
            halt_surface_quietly(&runtime);
        }
    } else if dest.exists() {
        // An unregistered directory under the plugin root is the debris of an
        // install that failed before registering. Clear it so the retry can
        // proceed, but only when it is recognisably that plugin (or forced).
        let leftover = load_manifest(&dest)
            .map(|m| m.name == install_name)
            .unwrap_or(false);
        if !leftover && !force {
            bail!(
                "{} exists but is not an install of `{install_name}`; move it aside or pass --force",
                dest.display()
            );
        }
        println!(
            "Removing unregistered leftover directory {}",
            dest.display()
        );
        std::fs::remove_dir_all(&dest)
            .with_context(|| format!("failed to remove {}", dest.display()))?;
    }
    let record = InstalledPlugin {
        path: dest.display().to_string(),
        source: spec.original,
        source_subdir: Some(path_display(&spec.subdir)),
        reference: reference.map(str::to_string),
        enabled: true,
        installed_at: chrono::Utc::now(),
        revision,
    };
    replace_checkout(
        install_name,
        &source_root,
        &dest,
        manifest.install.setup.as_deref(),
        false,
        || config::save_installed_plugin(install_name, record),
    )?;
    println!("Installed {install_name} to {}", dest.display());
    Ok(())
}

/// Re-fetch an installed plugin from its recorded source and re-run setup.
/// The plugin-local `.portal` state (toolchains, caches, data) is carried
/// across, and the previous checkout is restored if anything fails.
pub fn update(name: &str, check: bool) -> Result<()> {
    let installed = installed_plugin(name)?;
    if check {
        match update_available(&installed) {
            Some(true) => println!("{name}: update available"),
            Some(false) => println!("{name}: up to date"),
            None => println!("{name}: unknown (source is not a git repository)"),
        }
        return Ok(());
    }
    let spec = parse_source(&installed.source)?;
    let staging = materialize_source(&spec, installed.reference.as_deref())?;
    let source_root = staging.path().join(&spec.subdir);
    let manifest = load_manifest(&source_root)?;
    if manifest.name != name {
        bail!(
            "source {} now provides plugin `{}`, not `{name}`",
            installed.source,
            manifest.name
        );
    }
    let revision = git_revision(staging.path());

    let dest = PathBuf::from(&installed.path);
    recover_interrupted_replace(name, &dest)?;
    if let Ok(runtime) = load_runtime(name) {
        halt_surface_quietly(&runtime);
    }
    let unchanged = revision.is_some() && revision == installed.revision;
    let record = InstalledPlugin {
        installed_at: chrono::Utc::now(),
        revision,
        ..installed
    };
    replace_checkout(
        name,
        &source_root,
        &dest,
        manifest.install.setup.as_deref(),
        true,
        || config::save_installed_plugin(name, record),
    )?;
    if unchanged {
        println!("{name} was already up to date; setup re-ran.");
    } else {
        println!("Updated {name}.");
    }
    Ok(())
}

fn replace_backup_path(name: &str, dest: &Path) -> PathBuf {
    dest.with_file_name(format!(".{name}.replace-backup"))
}

/// A backup only outlives a replacement that was interrupted mid-flight (the
/// launcher was killed). It is the last known-good checkout, so restore it
/// before anything else touches the directory; never delete it blindly.
fn recover_interrupted_replace(name: &str, dest: &Path) -> Result<()> {
    let backup = replace_backup_path(name, dest);
    if !backup.exists() {
        return Ok(());
    }
    // The interrupted run may already have moved the plugin-local state into
    // the partial checkout; put it back before discarding that checkout.
    let partial_state = dest.join(".portal");
    let backup_state = backup.join(".portal");
    if partial_state.exists() && !backup_state.exists() {
        std::fs::rename(&partial_state, &backup_state).with_context(|| {
            format!(
                "failed to move {} back into {}",
                partial_state.display(),
                backup.display()
            )
        })?;
    }
    if dest.exists() {
        std::fs::remove_dir_all(dest)
            .with_context(|| format!("failed to clear partial {}", dest.display()))?;
    }
    std::fs::rename(&backup, dest).with_context(|| {
        format!(
            "failed to restore {} from {}",
            dest.display(),
            backup.display()
        )
    })?;
    eprintln!(
        "Restored {} from an interrupted install/update",
        dest.display()
    );
    Ok(())
}

/// Put the plugin at `source_root` in place at `dest`, run its setup, and
/// `register` it, as one transaction: an existing checkout is moved aside
/// first and restored if the copy, setup, or registration fails, and a failed
/// fresh install leaves nothing behind. Either way no unregistered,
/// half-built directory survives to block a retry. `carry_state` moves the
/// old checkout's `.portal` (managed toolchains, caches, data) into the new
/// one, and back again on rollback.
fn replace_checkout(
    name: &str,
    source_root: &Path,
    dest: &Path,
    setup: Option<&str>,
    carry_state: bool,
    register: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let backup = replace_backup_path(name, dest);
    let had_previous = dest.exists();
    if had_previous {
        std::fs::rename(dest, &backup)
            .with_context(|| format!("failed to move {} aside", dest.display()))?;
    }
    let old_state = backup.join(".portal");
    let new_state = dest.join(".portal");
    let result = (|| -> Result<()> {
        copy_dir(source_root, dest).with_context(|| {
            format!(
                "failed to copy plugin from {} to {}",
                source_root.display(),
                dest.display()
            )
        })?;
        if carry_state && old_state.exists() {
            if new_state.exists() {
                std::fs::remove_dir_all(&new_state)?;
            }
            std::fs::rename(&old_state, &new_state)?;
        }
        if let Some(setup) = setup {
            println!("Running setup: {setup}");
            run_manifest_command(dest, setup)?;
        }
        register()
    })();
    let Err(err) = result else {
        if had_previous {
            let _ = std::fs::remove_dir_all(&backup);
        }
        return Ok(());
    };
    if carry_state && had_previous && new_state.exists() && !old_state.exists() {
        std::fs::rename(&new_state, &old_state).with_context(|| {
            format!(
                "{err:#}; moving {} back into {} also failed",
                new_state.display(),
                backup.display()
            )
        })?;
    }
    if dest.exists() {
        std::fs::remove_dir_all(dest).with_context(|| {
            format!(
                "{err:#}; removing the partial {} also failed",
                dest.display()
            )
        })?;
    }
    if had_previous {
        std::fs::rename(&backup, dest).with_context(|| {
            format!(
                "{err:#}; restoring {} from {} also failed",
                dest.display(),
                backup.display()
            )
        })?;
        return Err(err.context(format!(
            "`{name}` failed to install; the previous version was restored"
        )));
    }
    Err(err.context(format!(
        "`{name}` failed to install; the partial install was removed, so it is safe to retry"
    )))
}

pub fn remove(name: &str) -> Result<()> {
    validate_plugin_name(name)?;
    if !remove_installed(name)? {
        bail!("plugin `{name}` is not installed");
    }
    println!("Removed {name}.");
    Ok(())
}

/// Stop the plugin's surface, unregister it, and delete its directory. Also
/// clears an unregistered directory left by a failed install. Returns whether
/// there was anything to remove.
fn remove_installed(name: &str) -> Result<bool> {
    if let Ok(runtime) = load_runtime(name) {
        halt_surface_quietly(&runtime);
    }
    let removed = config::remove_installed_plugin(name)?;
    let path = match &removed {
        Some(installed) => PathBuf::from(&installed.path),
        None => config::plugin_root().join(name),
    };
    let existed = path.exists();
    if existed {
        std::fs::remove_dir_all(&path)
            .with_context(|| format!("failed to remove {}", path.display()))?;
    }
    Ok(removed.is_some() || existed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_after_an_interrupted_update_keeps_the_moved_plugin_state() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("demo");
        let backup = replace_backup_path("demo", &dest);
        // Interrupted after the old `.portal` moved into the new checkout but
        // before setup finished: the backup lacks state, the partial has it.
        std::fs::create_dir_all(backup.join("bin")).unwrap();
        std::fs::write(backup.join("VERSION"), "old").unwrap();
        std::fs::create_dir_all(dest.join(".portal/toolchains/kicad")).unwrap();
        std::fs::write(dest.join("VERSION"), "partial").unwrap();

        recover_interrupted_replace("demo", &dest).unwrap();

        assert!(!backup.exists());
        assert_eq!(
            std::fs::read_to_string(dest.join("VERSION")).unwrap(),
            "old"
        );
        assert!(dest.join(".portal/toolchains/kicad").is_dir());
    }

    #[test]
    fn a_failed_registration_rolls_the_checkout_back() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("VERSION"), "new").unwrap();
        let dest = dir.path().join("demo");
        std::fs::create_dir_all(dest.join(".portal/data")).unwrap();
        std::fs::write(dest.join("VERSION"), "old").unwrap();

        let err = replace_checkout("demo", &source, &dest, None, true, || {
            bail!("config write failed")
        })
        .unwrap_err();

        assert!(format!("{err:#}").contains("previous version was restored"));
        assert_eq!(
            std::fs::read_to_string(dest.join("VERSION")).unwrap(),
            "old"
        );
        assert!(dest.join(".portal/data").is_dir());
        assert!(!replace_backup_path("demo", &dest).exists());
    }
}
