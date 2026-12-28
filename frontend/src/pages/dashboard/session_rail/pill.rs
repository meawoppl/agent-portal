use crate::pages::dashboard::PortalSession;
use crate::portal_client::SessionKey;
use crate::utils::extract_folder;
use shared::SessionInfo;
use web_sys::MouseEvent;
use yew::prelude::*;

use super::sorted_prs;
use super::sparkline::{render_activity_sparkline, ActivityRef};

/// How long after a compaction marker the context bar keeps flashing.
const COMPACTION_FLASH_MS: f64 = 4_000.0;
/// Context fill above this reads amber; above [`CTX_HIGH`], red + pulse.
const CTX_MID: f64 = 0.6;
const CTX_HIGH: f64 = 0.85;

/// Render the top context-usage bar for a pill: a thin left→right fill sized to
/// the context fraction, colored green→amber→red, that drains smoothly on
/// compaction (CSS `width` transition) and flashes when one just landed.
/// Renders nothing when the fraction is unknown.
fn render_context_bar(fraction: Option<f64>, compacting: bool) -> Html {
    let Some(fraction) = fraction else {
        return html! {};
    };
    let pct = (fraction.clamp(0.0, 1.0)) * 100.0;
    let band = if fraction >= CTX_HIGH {
        "ctx-high"
    } else if fraction >= CTX_MID {
        "ctx-mid"
    } else {
        "ctx-low"
    };
    let bar_class = classes!("pill-context-bar", compacting.then_some("compacting"));
    let fill_class = classes!("pill-context-fill", band);
    html! {
        <div class={bar_class} title={format!("Context {:.0}% full", fraction * 100.0)}>
            <div class={fill_class} style={format!("width: {pct:.1}%")} />
        </div>
    }
}

/// Gentle green fill behind the pill's content, growing left→right with the
/// agent's progress bars (`agent-portal progress`). It sits under the text and
/// the activity ticks, and the pill's `overflow: hidden` clips it to the
/// rounded shape.
fn render_progress_fill(fraction: Option<f32>) -> Html {
    let Some(fraction) = fraction else {
        return html! {};
    };
    let pct = fraction.clamp(0.0, 1.0) * 100.0;
    html! {
        <span
            class="pill-progress-fill"
            style={format!("width: {pct:.0}%")}
            title={format!("Agent progress {pct:.0}%")}
            aria-hidden="true"
        />
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum VcsView {
    PullRequests(Vec<(i64, String)>),
    Branch(String),
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PillViewModel {
    pill_classes: Vec<&'static str>,
    watermark_class: &'static str,
    /// Compact model version (e.g. `"4.8"`) rendered as a faint watermark next
    /// to the agent logo, or `None` when the session has no known model yet.
    model_watermark: Option<String>,
    connection_class: &'static str,
    connection_symbol: &'static str,
    number_annotation: Option<String>,
    session_name: String,
    repo_label: String,
    repo_title: String,
    vcs: VcsView,
    agent_badge: Option<(&'static str, &'static str)>,
    hidden_badge: bool,
    role_badge_class: Option<String>,
}

#[derive(Properties, PartialEq)]
pub(super) struct SessionPillProps {
    pub index: usize,
    pub display_number: Option<usize>,
    pub session: PortalSession,
    pub is_focused: bool,
    pub is_awaiting: bool,
    pub is_working: bool,
    pub is_hidden: bool,
    pub is_connected: bool,
    pub nav_mode: bool,
    pub server_version: String,
    pub activity_timestamps: ActivityRef,
    /// Fraction (0.0..) of the model's context window occupied on this
    /// session's most recent turn, or `None` when unknown (no recent metrics /
    /// unknown window). Drives the top context-usage bar.
    #[prop_or_default]
    pub context_fraction: Option<f64>,
    /// Completion fraction (0.0..=1.0) of the agent's progress bars, or `None`
    /// when it has none running. Drives the green background fill.
    #[prop_or_default]
    pub progress_fraction: Option<f32>,
    pub is_broadcast_sender: bool,
    pub is_broadcast_receiver: bool,
    pub render_time: f64,
    pub on_select: Callback<usize>,
    pub on_toggle_menu: Callback<(SessionKey, MouseEvent)>,
}

/// Keep one background mark per session, in roster order.
pub(in crate::pages::dashboard) fn group_watermark(
    agents: impl Iterator<Item = (shared::AgentType, bool, bool)>,
) -> Html {
    const MARKS_PER_ROW: usize = 8;
    let agents: Vec<_> = agents.collect();
    html! {
        <span class={classes!("group-watermark", (agents.len() > MARKS_PER_ROW).then_some("two-rows"))}
            aria-hidden="true">
            { for agents.chunks(MARKS_PER_ROW).map(|row| html! {
                <span class="group-watermark-row" style={format!("--member-count: {}", row.len())}>
                    { for row.iter().map(|(agent, down, approval)| html! {
                        <span class={classes!("pill-watermark", agent.as_str(), down.then_some("member-down"), (*approval && !*down).then_some("member-approval"))} />
                    }) }
                </span>
            }) }
        </span>
    }
}

pub(super) fn broadcast_effect() -> Html {
    html! {
        <span class="pill-broadcast-effect" aria-hidden="true">
            <span class="pill-broadcast-strand strand-left-top" />
            <span class="pill-broadcast-strand strand-left-bottom" />
            <span class="pill-broadcast-strand strand-right-top" />
            <span class="pill-broadcast-strand strand-right-bottom" />
            <span class="pill-broadcast-core" />
        </span>
    }
}

#[function_component(SessionPill)]
pub(super) fn session_pill(props: &SessionPillProps) -> Html {
    let session = &props.session.info;
    let key = props.session.key;
    let view = PillViewModel::new(props);

    let on_click = {
        let on_select = props.on_select.clone();
        let index = props.index;
        Callback::from(move |_| on_select.emit(index))
    };

    let on_toggle_menu = {
        let on_toggle_menu = props.on_toggle_menu.clone();
        Callback::from(move |e: MouseEvent| on_toggle_menu.emit((key, e)))
    };

    let sparkline = render_activity_sparkline(&props.activity_timestamps, key, props.render_time);

    // Top context-usage bar: the counterpart to the bottom activity ticks, but
    // filling left→right with how full the model's context window is. Flashes
    // briefly when a compaction just landed (context drains) — reusing the same
    // compaction markers the bottom sparkline plots.
    let compacting =
        props
            .activity_timestamps
            .recent_compaction(key, props.render_time, COMPACTION_FLASH_MS);
    let context_bar = render_context_bar(props.context_fraction, compacting);

    html! {
        <div
            class={classes!(view.pill_classes)}
            onclick={on_click}
            key={key.to_string()}
            title={session.session_name.clone()}
            data-index={props.index.to_string()}
            data-session-key={key.to_string()}
        >
            { render_progress_fill(props.progress_fraction) }
            <span class={view.watermark_class} aria-hidden="true" />
            { broadcast_effect() }
            {
                if let Some(model) = &view.model_watermark {
                    html! { <span class="pill-model-watermark" aria-hidden="true">{ model }</span> }
                } else {
                    html! {}
                }
            }
            {
                if let Some(num) = &view.number_annotation {
                    html! { <span class="pill-number">{ num }</span> }
                } else {
                    html! {}
                }
            }
            <span class={view.connection_class}>
                { view.connection_symbol }
            </span>
            <span class="pill-name" title={view.repo_title.clone()}>
                if props.session.portal.is_linked() {
                    <span class="pill-portal" title={format!("{} · {}", props.session.portal.origin(), props.session.portal.account_label().unwrap_or(""))}>{props.session.portal.origin()}</span>
                }
                <span class="pill-session-name" title={session.session_name.clone()}>
                    { view.session_name }
                </span>
                <span class="pill-repo" title={view.repo_title.clone()}>
                    { view.repo_label }
                </span>
                { render_vcs(&view.vcs) }
            </span>
            // Codex text badge removed: the agent-type watermark behind the
            // pill (anthropic-mark.svg / openai-mark.png) carries this signal.
            {
                if let Some((class, label)) = view.agent_badge {
                    html! { <span class={classes!("pill-agent-badge", class)}>{ label }</span> }
                } else {
                    html! {}
                }
            }
            {
                if view.hidden_badge {
                    html! { <span class="pill-hidden-badge">{ "ᴴ" }</span> }
                } else {
                    html! {}
                }
            }
            {
                if let Some(role_class) = view.role_badge_class {
                    html! { <span class={role_class}>{ session.my_role.as_str() }</span> }
                } else {
                    html! {}
                }
            }
            <button type="button" class="pill-menu-toggle" onclick={on_toggle_menu}>
                { "▼" }
            </button>
            { context_bar }
            { sparkline }
        </div>
    }
}

impl PillViewModel {
    fn new(props: &SessionPillProps) -> Self {
        let session = &props.session.info;
        let is_status_disconnected = session.status.as_str() != "active";

        let mut pill_classes = vec!["session-pill"];
        if props.is_focused {
            pill_classes.push("focused");
        }
        if props.is_working {
            pill_classes.push("session-working");
        }
        if props.is_awaiting {
            pill_classes.push("awaiting");
        }
        if props.is_hidden {
            pill_classes.push("hidden");
        }
        if props.nav_mode {
            pill_classes.push("nav-mode");
        }
        if props.is_broadcast_sender {
            pill_classes.push("broadcast-sender");
        }
        if props.is_broadcast_receiver {
            pill_classes.push("broadcast-receiver");
        }
        if is_status_disconnected {
            pill_classes.push("status-disconnected");
        }

        let number_annotation = if props.nav_mode {
            props
                .display_number
                .filter(|&n| n < 9)
                .map(|n| format!("{}", n + 1))
        } else {
            None
        };

        let (repo_label, repo_title) = repo_context(session);

        let vcs = {
            let prs = sorted_prs(&session.open_prs);
            if !prs.is_empty() {
                VcsView::PullRequests(
                    prs.iter()
                        .map(|pr| (pr.number, pr.branch.clone()))
                        .collect(),
                )
            } else if let Some(branch) = &session.git_branch {
                VcsView::Branch(branch.clone())
            } else {
                VcsView::None
            }
        };

        let agent_badge = session.paused.then_some(("paused", "Paused"));

        let role_badge_class = (session.my_role != shared::SessionRole::Owner)
            .then(|| format!("pill-role-badge role-{}", session.my_role.as_str()));

        Self {
            pill_classes,
            watermark_class: match session.agent_type {
                shared::AgentType::Claude => "pill-watermark claude",
                shared::AgentType::Codex => "pill-watermark codex",
                shared::AgentType::Muse => "pill-watermark muse",
                shared::AgentType::Antigravity => "pill-watermark antigravity",
            },
            model_watermark: session
                .last_model
                .as_deref()
                .and_then(shared::compact_model_version),
            connection_class: if props.is_connected {
                "pill-status connected"
            } else {
                "pill-status disconnected"
            },
            connection_symbol: if props.is_connected { "●" } else { "○" },
            number_annotation,
            session_name: session.session_name.clone(),
            repo_label,
            repo_title,
            vcs,
            agent_badge,
            hidden_badge: props.is_hidden,
            role_badge_class,
        }
    }
}

fn repo_context(session: &SessionInfo) -> (String, String) {
    if let Some(repo_url) = session.repo_url.as_deref() {
        let label = repo_label_from_url(repo_url);
        if !label.is_empty() {
            return (label, repo_url.to_string());
        }
    }

    let fallback = extract_folder(&session.working_directory);
    (fallback.to_string(), session.working_directory.clone())
}

fn render_vcs(vcs: &VcsView) -> Html {
    match vcs {
        VcsView::PullRequests(prs) => html! {
            <span class="pill-branch pill-prs">
                { for prs.iter().map(|(number, branch)| html! {
                    <span class="pill-pr-num" title={branch.clone()}>
                        { format!("#{number}") }
                    </span>
                }) }
            </span>
        },
        VcsView::Branch(branch) => {
            html! { <span class="pill-branch" title={branch.clone()}>{ branch }</span> }
        }
        VcsView::None => html! { <span class="pill-branch pill-no-vcs">{ "No VCS" }</span> },
    }
}

fn repo_label_from_url(repo_url: &str) -> String {
    let trimmed = repo_url
        .trim()
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .trim_end_matches('/');

    let path = if let Some((_, path)) = trimmed.split_once("://") {
        path.split_once('/').map(|(_, path)| path).unwrap_or(path)
    } else if let Some((_, path)) = trimmed.split_once(':') {
        path
    } else {
        trimmed
    };

    let parts = path
        .split('/')
        .filter(|part| shared::strings::is_non_empty(part))
        .collect::<Vec<_>>();
    match parts.as_slice() {
        [.., owner, repo] => format!("{owner}/{repo}"),
        _ => path.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_label_from_url_uses_owner_and_repo() {
        assert_eq!(
            repo_label_from_url("https://github.com/meawoppl/agent-portal.git"),
            "meawoppl/agent-portal"
        );
        assert_eq!(
            repo_label_from_url("git@github.com:meawoppl/agent-portal.git"),
            "meawoppl/agent-portal"
        );
    }

    #[test]
    fn repo_label_from_url_strips_query_and_fragment() {
        assert_eq!(
            repo_label_from_url("https://github.com/meawoppl/agent-portal.git?tab=readme#main"),
            "meawoppl/agent-portal"
        );
    }

    #[test]
    fn render_vcs_prefers_pull_requests_over_branch() {
        let prs = VcsView::PullRequests(vec![(12, "feature/a".to_string())]);
        let branch = VcsView::Branch("main".to_string());
        let none = VcsView::None;

        assert_ne!(prs, branch);
        assert_ne!(branch, none);
    }
}
