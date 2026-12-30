use super::*;

pub async fn open(name: &str) -> Result<()> {
    let (backend, token) = crate::message::api_base()?;
    let session_id =
        crate::message::current_session_id(&reqwest::Client::new(), &backend, &token).await?;
    let state = start_managed(name, session_id, std::env::current_dir()?).await?;
    let url = crate::managed_forward::status(&state.session_id, state.managed.unwrap_or_default())
        .and_then(|status| status.url);
    println!("{}", url.unwrap_or_default());
    Ok(())
}

/// Start `name`'s surface as a launcher-managed service forwarded to
/// `session_id`, run from the session's directory `cwd`.
async fn start_managed(name: &str, session_id: String, cwd: PathBuf) -> Result<SurfaceState> {
    let runtime = load_runtime(name)?;
    ensure_enabled(name, &runtime.installed)?;
    let (backend, _) = crate::message::api_base()?;
    let surface = runtime
        .manifest
        .surface
        .as_ref()
        .ok_or_else(|| anyhow!("plugin has no surface"))?;
    let start = surface
        .start
        .as_deref()
        .ok_or_else(|| anyhow!("plugin has no surface start command"))?;
    let process = PluginProcess::new(&runtime);
    // Leave {port} unexpanded until the launcher allocates a child port.
    let command = process.expand(
        start,
        Some(&[
            ("session_id", session_id.clone()),
            ("cwd", cwd.display().to_string()),
        ]),
    );
    let prepared = process.command(&command)?;
    let env = prepared
        .get_envs()
        .filter_map(|(k, v)| {
            v.map(|v| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
        })
        .collect();
    if let Some(old) = surface_state(&runtime)? {
        if old.managed.is_none() {
            halt_surface(&runtime, &old)?;
        }
    }
    let status = crate::managed_forward::register(crate::managed_forward::Recipe {
        plugin: Some(name.into()),
        session: session_id.parse()?,
        generation: uuid::Uuid::new_v4(),
        cwd: runtime.root.clone(),
        program: PathBuf::from("sh"),
        args: vec!["-c".into(), command.clone()],
        env,
        health_path: surface.health_path.clone().unwrap_or_else(|| "/".into()),
        backend,
    })
    .await?;
    let state = SurfaceState {
        plugin: name.into(),
        port: status.port,
        pid: None,
        process_group: false,
        managed: Some(status.generation),
        command,
        cwd: cwd.display().to_string(),
        session_id,
        health_path: surface.health_path.clone(),
        started_at: chrono::Utc::now(),
    };
    write_surface_state(&runtime, &state)?;
    Ok(state)
}

/// Run one surface action for the Portal dock and report the surface (#2160).
/// Start and restart forward to `session` (its id and working directory),
/// as `plugin open` does from inside it; status and stop need no session.
pub(crate) async fn surface_action(
    name: &str,
    action: shared::api::PluginSurfaceAction,
    session: Option<(String, PathBuf)>,
) -> Result<shared::api::PluginSurfaceStatus> {
    use shared::api::PluginSurfaceAction as Action;
    let runtime = load_runtime(name)?;
    ensure_enabled(name, &runtime.installed)?;
    // A surface started from a shell (`plugin start`) is stopped by running
    // its own stop hook and waiting out its process tree, which would block
    // here; leave that one to the shell that started it.
    if action != Action::Status && surface_state(&runtime)?.is_some_and(|s| s.managed.is_none()) {
        bail!("`{name}`'s surface was started from a shell; stop it there with `agent-portal plugin stop {name}` first");
    }
    match action {
        Action::Status => {}
        Action::Stop => {
            if let Some(state) = surface_state(&runtime)? {
                halt_surface(&runtime, &state)?;
            }
        }
        Action::Start | Action::Restart => {
            let (session_id, cwd) =
                session.ok_or_else(|| anyhow!("a surface starts for a session"))?;
            let running_here = |state: &SurfaceState| {
                state.managed.is_some() && state.session_id == session_id && surface_alive(state)
            };
            match surface_state(&runtime)? {
                Some(state) if action == Action::Start && running_here(&state) => {}
                existing => {
                    if let Some(state) = existing {
                        halt_surface(&runtime, &state)?;
                    }
                    start_managed(name, session_id, cwd).await?;
                }
            }
        }
    }
    surface_report(&runtime).await
}

/// The dock's view of a plugin's surface.
async fn surface_report(runtime: &PluginRuntime) -> Result<shared::api::PluginSurfaceStatus> {
    use shared::api::PluginSurfaceState as State;
    let status = surface_status(runtime).await?;
    let record = status.surface.as_ref();
    let managed = record.and_then(|s| {
        s.managed
            .and_then(|generation| crate::managed_forward::status(&s.session_id, generation))
    });
    let state = match status.state {
        SurfaceHealth::Stopped => State::Stopped,
        SurfaceHealth::Exited => State::Exited,
        SurfaceHealth::Healthy => State::Healthy,
        // A managed service that hasn't passed its first health check and
        // hasn't failed yet is still coming up.
        SurfaceHealth::Unhealthy
            if managed
                .as_ref()
                .is_some_and(|m| !m.ready && m.error.is_none()) =>
        {
            State::Starting
        }
        SurfaceHealth::Unhealthy => State::Unhealthy,
    };
    Ok(shared::api::PluginSurfaceStatus {
        state,
        port: record.map(|s| s.port),
        health_path: record.and_then(|s| s.health_path.clone()),
        last_error: managed.as_ref().and_then(|m| m.error.clone()),
        log_tail: status.log_tail,
        pid: record.and_then(|s| s.pid),
        started_at: record.map(|s| s.started_at.to_rfc3339()),
        url: managed.and_then(|m| m.url),
        session_id: record.and_then(|s| s.session_id.parse().ok()),
    })
}

pub async fn start(name: &str) -> Result<SurfaceState> {
    let runtime = load_runtime(name)?;
    ensure_enabled(name, &runtime.installed)?;
    if let Some(state) = surface_state(&runtime)?.filter(|s| s.managed.is_some()) {
        return start_managed(name, state.session_id, PathBuf::from(state.cwd)).await;
    }
    let cwd = std::env::current_dir().context("could not determine current directory")?;
    let (state, reused) = start_surface(&runtime, &cwd, &current_session_id()).await?;
    if reused {
        println!("plugin `{name}` surface already running on {}", state.port);
    } else {
        println!("started `{name}` surface on 127.0.0.1:{}", state.port);
    }
    Ok(state)
}

pub async fn restart(name: &str) -> Result<SurfaceState> {
    let runtime = load_runtime(name)?;
    ensure_enabled(name, &runtime.installed)?;
    if let Some(state) = surface_state(&runtime)? {
        halt_surface(&runtime, &state)?;
        if state.managed.is_some() {
            return start_managed(name, state.session_id, PathBuf::from(state.cwd)).await;
        }
    }
    start(name).await
}

/// Start the plugin's surface for `cwd`/`session_id`, or reuse a healthy one.
/// Returns the surface record and whether it was reused.
async fn start_surface(
    runtime: &PluginRuntime,
    cwd: &Path,
    session_id: &str,
) -> Result<(SurfaceState, bool)> {
    let name = &runtime.name;
    if cfg!(not(unix)) {
        bail!("plugin surfaces are only supported on Linux and macOS");
    }
    if let Some(state) = surface_state(runtime)? {
        if surface_healthy(&state).await {
            return Ok((state, true));
        }
        // A stale record may still have a live but unhealthy process tree
        // behind it; reap it before starting a replacement.
        halt_surface(runtime, &state)?;
    }
    let surface = runtime
        .manifest
        .surface
        .as_ref()
        .ok_or_else(|| anyhow!("plugin `{name}` does not declare a surface"))?;
    let start = surface
        .start
        .as_deref()
        .ok_or_else(|| anyhow!("plugin `{name}` surface does not declare a start command"))?;
    let port = free_port()?;
    let command = PluginProcess::new(runtime).expand(
        start,
        Some(&[
            ("port", port.to_string()),
            ("session_id", session_id.to_string()),
            ("cwd", cwd.display().to_string()),
        ]),
    );
    let log_path = surface_log_path(runtime);
    let mut child = PluginProcess::new(runtime).spawn_surface(&command, &log_path)?;
    let pid = child.id();
    // Reap the child as soon as it exits, whatever happens below: a zombie
    // leader keeps its process group looking alive, and a long-lived launcher
    // must not accumulate them.
    let exited = std::sync::Arc::new(std::sync::OnceLock::new());
    {
        let exited = exited.clone();
        std::thread::spawn(move || {
            if let Ok(status) = child.wait() {
                let _ = exited.set(status);
            }
        });
    }
    let state = SurfaceState {
        plugin: runtime.name.clone(),
        port,
        pid: Some(pid),
        process_group: cfg!(unix),
        managed: None,
        command,
        cwd: cwd.display().to_string(),
        session_id: session_id.to_string(),
        health_path: surface.health_path.clone(),
        started_at: chrono::Utc::now(),
    };
    // Record the surface before waiting on health so a stop issued during
    // startup still finds (and reaps) it. Any failure from here on tears the
    // spawned tree down rather than orphaning it.
    let started = match write_surface_state(runtime, &state) {
        Ok(()) => wait_for_health(&exited, port, surface.health_path.as_deref()).await,
        Err(err) => Err(err),
    };
    if let Err(err) = started {
        let _ = stop_surface_process(&state);
        let _ = std::fs::remove_file(surface_state_path(runtime));
        let tail = log_tail(&log_path, SURFACE_LOG_TAIL_LINES).join("\n");
        if tail.is_empty() {
            return Err(err);
        }
        return Err(err.context(format!("surface log tail:\n{tail}")));
    }
    Ok((state, false))
}

pub async fn status(name: &str, json: bool) -> Result<()> {
    let runtime = load_runtime(name)?;
    ensure_enabled(name, &runtime.installed)?;
    let status = surface_status(&runtime).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else if let Some(state) = &status.surface {
        println!(
            "{}\t{}\t127.0.0.1:{}\tpid={}",
            name,
            status.state.label(),
            state.port,
            state
                .pid
                .map(|pid| pid.to_string())
                .unwrap_or_else(|| "unknown".to_string())
        );
        if status.state != SurfaceHealth::Healthy && !status.log_tail.is_empty() {
            println!("--- {} ---", surface_log_path(&runtime).display());
            for line in &status.log_tail {
                println!("{line}");
            }
        }
    } else {
        println!("{name}\tstopped");
    }
    Ok(())
}

async fn surface_status(runtime: &PluginRuntime) -> Result<SurfaceStatusJson> {
    let surface = surface_state(runtime)?;
    let state = match &surface {
        None => SurfaceHealth::Stopped,
        Some(record) if !surface_alive(record) => SurfaceHealth::Exited,
        Some(record) if surface_healthy(record).await => SurfaceHealth::Healthy,
        Some(_) => SurfaceHealth::Unhealthy,
    };
    let log_path = surface
        .as_ref()
        .filter(|s| s.managed.is_some())
        .and_then(|s| crate::managed_forward::log_path(&s.session_id))
        .unwrap_or_else(|| surface_log_path(runtime));
    let log_tail = if surface.is_some() || log_path.exists() {
        log_tail(&log_path, SURFACE_LOG_TAIL_LINES)
    } else {
        Vec::new()
    };
    Ok(SurfaceStatusJson {
        plugin: runtime.name.clone(),
        healthy: state == SurfaceHealth::Healthy,
        state,
        surface,
        log_tail,
    })
}

pub fn stop(name: &str) -> Result<()> {
    let runtime = load_runtime(name)?;
    let Some(state) = surface_state(&runtime)? else {
        println!("plugin `{name}` surface is not running.");
        return Ok(());
    };
    halt_surface(&runtime, &state)?;
    println!("stopped `{name}` surface.");
    Ok(())
}

/// Stop a recorded surface: run the manifest `stop` command if declared, then
/// make sure the whole process tree is gone before dropping the record.
fn halt_surface(runtime: &PluginRuntime, state: &SurfaceState) -> Result<()> {
    if let Some(generation) = state.managed {
        crate::managed_forward::remove_owned(state.session_id.parse()?, generation)?;
        let _ = std::fs::remove_file(surface_state_path(runtime));
        return Ok(());
    }
    if let Some(stop) = runtime
        .manifest
        .surface
        .as_ref()
        .and_then(|surface| surface.stop.as_deref())
    {
        if let Err(err) = PluginProcess::new(runtime).run(
            stop,
            Some(&[
                ("port", state.port.to_string()),
                ("session_id", state.session_id.clone()),
                ("cwd", state.cwd.clone()),
            ]),
        ) {
            eprintln!("warning: surface stop command failed: {err:#}");
        }
    }
    stop_surface_process(state)?;
    let _ = std::fs::remove_file(surface_state_path(runtime));
    Ok(())
}

/// Best-effort surface stop ahead of a remove/reinstall, so the binary is not
/// deleted out from under a live server.
pub(super) fn halt_surface_quietly(runtime: &PluginRuntime) {
    if let Err(err) = crate::managed_forward::remove_plugin(&runtime.name) {
        eprintln!("warning: failed to unregister managed plugin services: {err:#}");
    }
    if let Ok(Some(state)) = surface_state(runtime) {
        if let Err(err) = halt_surface(runtime, &state) {
            eprintln!(
                "warning: failed to stop `{}` surface: {err:#}",
                runtime.name
            );
        }
    }
}
