//! `agent-portal-controller`: runs an Agent Portal shared host's sessions as
//! Kubernetes worker pods.
//!
//! One controller per cluster (one replica, `Recreate` rollout). Each pass it
//! reads its worker pods, asks Portal for the host's desired workers, and
//! converges: claims a session credential and starts a pod for each new
//! worker, deletes pods Portal no longer wants, and reports each worker's
//! lifecycle. Worker pods don't depend on the controller while they run, so
//! a controller restart or upgrade never interrupts a session.

mod api;
mod cluster;
mod pods;
mod reconcile;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tokio::signal::unix::{signal, SignalKind};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::api::{PortalClient, Refusal, SharedWorkerPhase, SharedWorkerStatus};
use crate::cluster::Cluster;
use crate::pods::WorkerTemplate;

/// After a worker fails to start, wait this long before trying it again.
const START_RETRY: Duration = Duration::from_secs(60);

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Exchange a one-time enrollment code for this host's machine
    /// credential and print it, for the operator to store as a Secret.
    Enroll {
        #[arg(long, env = "PORTAL_BACKEND_URL")]
        backend_url: String,
        #[arg(long)]
        code: String,
    },
    /// Run the controller.
    Run(Box<RunArgs>),
}

#[derive(clap::Args)]
struct RunArgs {
    #[arg(long, env = "PORTAL_BACKEND_URL")]
    backend_url: String,
    #[arg(long, env = "PORTAL_HOST_ID")]
    host_id: Uuid,
    /// File holding the host's machine credential (a mounted Secret key).
    #[arg(
        long,
        env = "PORTAL_MACHINE_TOKEN_FILE",
        default_value = "/var/run/portal-controller/machine-token"
    )]
    machine_token_file: PathBuf,
    /// Namespace the worker pods, credentials and workspaces live in.
    #[arg(long, env = "WORKER_NAMESPACE", default_value = "agent-portal-workers")]
    worker_namespace: String,
    #[arg(long, env = "WORKER_IMAGE")]
    worker_image: String,
    #[arg(long, env = "WORKER_IMAGE_PULL_POLICY", default_value = "IfNotPresent")]
    worker_image_pull_policy: String,
    #[arg(long, env = "WORKER_CPU_REQUEST", default_value = "250m")]
    worker_cpu_request: String,
    #[arg(long, env = "WORKER_CPU_LIMIT", default_value = "2")]
    worker_cpu_limit: String,
    #[arg(long, env = "WORKER_MEMORY_REQUEST", default_value = "1Gi")]
    worker_memory_request: String,
    #[arg(long, env = "WORKER_MEMORY_LIMIT", default_value = "4Gi")]
    worker_memory_limit: String,
    #[arg(long, env = "WORKSPACE_SIZE", default_value = "20Gi")]
    workspace_size: String,
    #[arg(long, env = "WORKSPACE_STORAGE_CLASS")]
    workspace_storage_class: Option<String>,
    #[arg(long, env = "WORKSPACE_ACCESS_MODE", default_value = "ReadWriteOnce",
        value_parser = ["ReadWriteOnce", "ReadWriteMany"])]
    workspace_access_mode: String,
    /// Seconds between reconcile passes.
    #[arg(long, env = "RECONCILE_INTERVAL_SECS", default_value_t = 10)]
    interval_secs: u64,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .json()
        .init();
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("installing the rustls crypto provider"))?;

    match Cli::parse().command {
        Command::Enroll { backend_url, code } => {
            let enrolled = api::enroll(&api::http_client()?, &backend_url, &code).await?;
            println!("host_id={}", enrolled.host_id);
            println!("machine_token={}", enrolled.machine_token);
            Ok(())
        }
        Command::Run(args) => run(*args).await,
    }
}

/// Everything a pass talks to, rebuilt from configuration on a restart.
struct Controller {
    portal: PortalClient,
    cluster: Cluster,
}

/// Read the machine credential and connect to the cluster afresh.
async fn connect(args: &RunArgs) -> Result<Controller> {
    let machine_token = std::fs::read_to_string(&args.machine_token_file)
        .with_context(|| format!("reading {}", args.machine_token_file.display()))?
        .trim()
        .to_owned();
    anyhow::ensure!(
        !machine_token.is_empty(),
        "the machine credential file is empty"
    );
    let portal = PortalClient::new(
        api::http_client()?,
        &args.backend_url,
        args.host_id,
        machine_token,
    );
    let client = kube::Client::try_default()
        .await
        .context("connecting to the cluster")?;
    let cluster = Cluster::new(client, &args.worker_namespace);
    // Prove the connection works before it is used or acknowledged.
    cluster.observe().await?;
    Ok(Controller { portal, cluster })
}

async fn run(args: RunArgs) -> Result<()> {
    let template = WorkerTemplate {
        image: args.worker_image.clone(),
        image_pull_policy: args.worker_image_pull_policy.clone(),
        backend_url: pods::worker_backend_url(&args.backend_url)?,
        cpu_request: args.worker_cpu_request.clone(),
        cpu_limit: args.worker_cpu_limit.clone(),
        memory_request: args.worker_memory_request.clone(),
        memory_limit: args.worker_memory_limit.clone(),
        workspace_size: args.workspace_size.clone(),
        workspace_storage_class: args.workspace_storage_class.clone(),
        workspace_access_mode: args.workspace_access_mode.clone(),
    };
    let mut controller = connect(&args).await?;
    info!(host = %args.host_id, namespace = %args.worker_namespace, "controller started");

    let mut state = State::default();
    let mut terminate = signal(SignalKind::terminate()).context("installing SIGTERM handler")?;
    let interval = Duration::from_secs(args.interval_secs.max(1));
    loop {
        match pass(&controller, &template, &mut state).await {
            Ok(Some(generation)) => match restart(&args, generation).await {
                Ok(fresh) => {
                    controller = fresh;
                    state.acknowledged_restart = Some(generation);
                    info!(generation, "controller reinitialized");
                }
                Err(error) => error!("reinitialization failed: {error:#}"),
            },
            Ok(None) => {}
            Err(error) => error!("reconcile pass failed: {error:#}"),
        }
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = terminate.recv() => {
                info!("SIGTERM: controller stopping; workers keep running");
                return Ok(());
            }
        }
    }
}

/// Reinitialize from configuration, then acknowledge the restart with the
/// fresh connection. Workers are not touched.
async fn restart(args: &RunArgs, generation: i64) -> Result<Controller> {
    let fresh = connect(args).await?;
    match fresh.portal.acknowledge_restart(generation).await? {
        Ok(()) | Err(Refusal::Stale) => Ok(fresh),
        Err(Refusal::Forbidden) => anyhow::bail!("restart acknowledgement forbidden"),
    }
}

/// What the controller remembers between passes. Losing it (a restart) only
/// means statuses are re-sent once.
#[derive(Default)]
struct State {
    reported: HashMap<Uuid, SharedWorkerStatus>,
    failed_starts: HashMap<(Uuid, i64), Instant>,
    acknowledged_restart: Option<i64>,
}

/// One reconcile pass. Returns a restart generation to acknowledge, if
/// Portal asked for one this controller hasn't done yet.
async fn pass(
    controller: &Controller,
    template: &WorkerTemplate,
    state: &mut State,
) -> Result<Option<i64>> {
    let Controller { portal, cluster } = controller;
    let pods = cluster.observe().await?;
    let running = pods
        .iter()
        .filter(|pod| !matches!(pod.state, reconcile::PodState::Exited { .. }))
        .count();
    let snapshot = portal
        .reconcile(u32::try_from(running).unwrap_or(u32::MAX))
        .await?;
    state
        .reported
        .retain(|id, _| snapshot.workers.iter().any(|w| w.session_id == *id));
    state
        .failed_starts
        .retain(|_, at| at.elapsed() < START_RETRY);

    let plan = reconcile::plan(&snapshot, &pods, &state.reported);
    for name in &plan.delete {
        if let Err(error) = cluster.delete(name).await {
            warn!("{error:#}");
        }
    }
    for spec in &plan.create {
        let key = (spec.session_id, spec.generation);
        if state.failed_starts.contains_key(&key) {
            continue;
        }
        if let Err(error) = start(portal, cluster, template, spec).await {
            warn!(session = %spec.session_id, "start failed: {error:#}");
            state.failed_starts.insert(key, Instant::now());
            let status = SharedWorkerStatus {
                generation: spec.generation,
                status: SharedWorkerPhase::Failed,
                reason: Some(format!("start failed: {error}")),
                exit_code: None,
            };
            report(portal, state, spec.session_id, status).await;
        }
    }
    for (session_id, status) in plan.report {
        report(portal, state, session_id, status).await;
    }

    let wanted: HashSet<String> = snapshot
        .workers
        .iter()
        .filter(|w| w.desired_running)
        .map(|w| pods::pod_name(w.session_id, w.generation))
        .collect();
    cluster
        .collect_orphaned_credentials(&cluster.observe().await?, &wanted)
        .await?;

    Ok(snapshot
        .restart_generation
        .filter(|generation| state.acknowledged_restart != Some(*generation)))
}

/// Claim with this generation's stored candidate, then start its pod. A
/// refused claim (stale generation, inactive grant, or a token mismatch) is
/// not an error: the next snapshot says what to do instead.
async fn start(
    portal: &PortalClient,
    cluster: &Cluster,
    template: &WorkerTemplate,
    spec: &api::SharedWorkerSpec,
) -> Result<()> {
    let candidate = cluster.candidate_credential(spec).await?;
    match portal
        .claim(spec.session_id, spec.generation, &candidate)
        .await?
    {
        Ok(credential) if credential.auth_token == candidate => {
            cluster.launch(template, spec).await
        }
        Ok(_) => anyhow::bail!("Portal returned a different credential than the candidate"),
        Err(refusal) => {
            info!(session = %spec.session_id, ?refusal, "claim refused");
            Ok(())
        }
    }
}

async fn report(
    portal: &PortalClient,
    state: &mut State,
    session_id: Uuid,
    status: SharedWorkerStatus,
) {
    match portal.status(session_id, &status).await {
        // A refused status is about a generation Portal has moved past; the
        // next snapshot supersedes it, so it is not retried either.
        Ok(Ok(())) | Ok(Err(Refusal::Stale)) | Ok(Err(Refusal::Forbidden)) => {
            state.reported.insert(session_id, status);
        }
        Err(error) => warn!(%session_id, "status report failed: {error:#}"),
    }
}
