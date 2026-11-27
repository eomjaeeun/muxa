//! `muxa snapshot` — save and restore tmux layouts and tracked agents.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use muxa::collaboration::{CollaborationOrigin, Participant, RoomContext};
use muxa::ipc::{Client, RuntimeError};
use serde::{Deserialize, Serialize};

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    #[command(subcommand)]
    action: SnapshotCommand,
}

#[derive(Debug, clap::Subcommand)]
enum SnapshotCommand {
    /// Save the current tmux session/window/pane layout and tracked agents to a JSON file.
    Save { file: PathBuf },
    /// Recreate tmux sessions/windows/panes and resume agents from a saved snapshot.
    Restore { file: PathBuf },
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Snapshot {
    sessions: Vec<SnapshotSession>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct SnapshotSession {
    name: String,
    windows: Vec<SnapshotWindow>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct SnapshotWindow {
    name: String,
    layout: String,
    panes: Vec<SnapshotPane>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct SnapshotPane {
    index: u32,
    session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(default, skip_serializing_if = "SnapshotCwd::is_missing")]
    cwd: SnapshotCwd,
    container: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    alias: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    roles: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SavedIdentity {
    alias: Option<String>,
    roles: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PaneAgentIdentity {
    pane: String,
    socket: Option<String>,
    agent_session_id: String,
}

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
#[serde(untagged)]
enum SnapshotCwd {
    #[default]
    Missing,
    Value(String),
    Null,
}

impl<'de> Deserialize<'de> for SnapshotCwd {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(Option::<String>::deserialize(deserializer)?.map_or(Self::Null, Self::Value))
    }
}

impl SnapshotCwd {
    fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }

    fn as_deref(&self) -> Option<&str> {
        match self {
            Self::Value(value) => Some(value),
            Self::Missing | Self::Null => None,
        }
    }
}

pub(crate) async fn run(args: Args, socket: PathBuf) -> Result<()> {
    match args.action {
        SnapshotCommand::Save { file } => save(&file, socket).await,
        SnapshotCommand::Restore { file } => restore(&file, socket).await,
    }
}

async fn save(path: &Path, socket: PathBuf) -> Result<()> {
    let panes = muxa::tmux::list_panes().context("listing tmux panes")?;
    let layouts = read_layouts()?;
    let client = Client::new(socket);
    let agents = client
        .snapshot()
        .await
        .context("reading tracked agents from muxad")?;
    let participants = match client.collaboration_context(&collaboration_origin()).await {
        Ok(context) => Some(context_participants(context)),
        Err(error) => {
            eprintln!("aliases not saved: {error}");
            None
        }
    };
    let pane_agents = pane_agent_identities(&panes, &agents);
    let identities = participants
        .as_deref()
        .map_or_else(HashMap::new, |participants| {
            match_saved_identities(&pane_agents, participants)
        });
    let snapshot = assemble_snapshot(&panes, &agents, &layouts, &identities);

    let json = serde_json::to_string_pretty(&snapshot).context("serializing snapshot")?;
    std::fs::write(path, json).with_context(|| format!("writing {}", path.display()))?;
    let pane_count = snapshot
        .sessions
        .iter()
        .flat_map(|s| &s.windows)
        .map(|w| w.panes.len())
        .sum::<usize>();
    let agent_count = snapshot
        .sessions
        .iter()
        .flat_map(|s| &s.windows)
        .flat_map(|w| &w.panes)
        .filter(|p| p.session_id.is_some())
        .count();
    let alias_count = snapshot
        .sessions
        .iter()
        .flat_map(|s| &s.windows)
        .flat_map(|w| &w.panes)
        .filter(|p| p.alias.is_some())
        .count();
    println!(
        "saved {pane_count} pane(s) ({agent_count} with an agent) across {} session(s) -> {} ({alias_count} alias(es))",
        snapshot.sessions.len(),
        path.display()
    );
    Ok(())
}

fn assemble_snapshot(
    panes: &[muxa::tmux::PaneInfo],
    agents: &[muxa::state::Agent],
    layouts: &HashMap<(String, String), String>,
    identities: &HashMap<String, SavedIdentity>,
) -> Snapshot {
    let agents_by_pane: HashMap<&str, &muxa::state::Agent> = agents
        .iter()
        .filter_map(|agent| agent.pane.as_deref().map(|pane| (pane, agent)))
        .collect();

    let mut session_order = Vec::new();
    let mut grouped: HashMap<String, HashMap<String, Vec<&muxa::tmux::PaneInfo>>> = HashMap::new();
    for pane in panes {
        if !grouped.contains_key(&pane.session) {
            session_order.push(pane.session.clone());
        }
        grouped
            .entry(pane.session.clone())
            .or_default()
            .entry(pane.window_index.clone())
            .or_default()
            .push(pane);
    }

    let mut snapshot = Snapshot {
        sessions: Vec::new(),
    };
    for session_name in session_order {
        let windows = grouped.remove(&session_name).unwrap_or_default();
        let mut window_indices: Vec<String> = windows.keys().cloned().collect();
        window_indices.sort_by_key(|index| index.parse::<u32>().unwrap_or(u32::MAX));
        let mut snapshot_windows = Vec::new();
        for window_index in window_indices {
            let mut window_panes = windows.get(&window_index).cloned().unwrap_or_default();
            window_panes.sort_by_key(|pane| pane.pane_index.parse::<u32>().unwrap_or(u32::MAX));
            let name = window_panes
                .first()
                .map_or_else(String::new, |pane| pane.window_name.clone());
            let panes = window_panes
                .into_iter()
                .map(|pane| {
                    let index = pane.pane_index.parse::<u32>().unwrap_or_default();
                    let container = muxa::process_tree::docker_container_for_pid(pane.pane_pid);
                    match agents_by_pane
                        .get(pane.pane_id.as_str())
                        .filter(|agent| !agent.session_id.is_empty())
                    {
                        Some(agent) => SnapshotPane {
                            index,
                            session_id: Some(agent.session_id.clone()),
                            kind: Some(agent.kind.to_string()),
                            title: Some(pane.title.replace('✳', "").trim().to_string()),
                            cwd: if container.is_some() {
                                SnapshotCwd::Null
                            } else {
                                SnapshotCwd::Value(pane.current_path.clone())
                            },
                            container,
                            alias: identities
                                .get(&pane.pane_id)
                                .and_then(|identity| identity.alias.clone()),
                            roles: identities
                                .get(&pane.pane_id)
                                .map_or_else(Vec::new, |identity| identity.roles.clone()),
                        },
                        None => SnapshotPane {
                            index,
                            session_id: None,
                            kind: None,
                            title: None,
                            cwd: SnapshotCwd::Missing,
                            container,
                            alias: None,
                            roles: Vec::new(),
                        },
                    }
                })
                .collect();
            snapshot_windows.push(SnapshotWindow {
                name,
                layout: layouts
                    .get(&(session_name.clone(), window_index))
                    .cloned()
                    .unwrap_or_default(),
                panes,
            });
        }
        snapshot.sessions.push(SnapshotSession {
            name: session_name,
            windows: snapshot_windows,
        });
    }

    snapshot
}

fn collaboration_origin() -> CollaborationOrigin {
    collaboration_origin_from(std::env::var("TMUX_PANE").ok(), std::env::var("TMUX").ok())
}

/// Snapshot identity discovery is an operator action, not an agent action.
///
/// Keeping a known pane gives room-scoped configurations the same provenance
/// as the watch console. The daemon represents the console with its own
/// endpoint, so an agent in that pane remains in `peers`. Outside tmux, the
/// pane-less console still receives every participant when scope is `host`.
fn collaboration_origin_from(pane: Option<String>, tmux: Option<String>) -> CollaborationOrigin {
    let pane = pane.filter(|pane| !pane.is_empty());
    let socket = pane.as_ref().and_then(|_| tmux_socket_name_from(tmux));
    CollaborationOrigin {
        pane: pane.unwrap_or_default(),
        socket,
        console: true,
    }
}

fn tmux_socket_name() -> Option<String> {
    tmux_socket_name_from(std::env::var("TMUX").ok())
}

fn tmux_socket_name_from(tmux: Option<String>) -> Option<String> {
    tmux.and_then(|value| {
        let path = value.split(',').next()?.trim();
        Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string)
    })
}

fn context_participants(context: RoomContext) -> Vec<Participant> {
    std::iter::once(context.current)
        .chain(context.peers)
        .collect()
}

fn sockets_match(left: Option<&str>, right: Option<&str>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left == right,
        _ => true,
    }
}

fn is_auto_minted_alias(alias: &str, kind: muxa::AgentKind) -> bool {
    let family = crate::watch::agent_kind_short(kind);
    alias
        .strip_prefix(family)
        .is_some_and(|suffix| suffix.bytes().all(|byte| byte.is_ascii_digit()))
}

fn pane_agent_identities(
    panes: &[muxa::tmux::PaneInfo],
    agents: &[muxa::state::Agent],
) -> Vec<PaneAgentIdentity> {
    panes
        .iter()
        .filter_map(|pane| {
            let agent = agents.iter().find(|agent| {
                agent.pane.as_deref() == Some(pane.pane_id.as_str())
                    && sockets_match(agent.tmux_socket.as_deref(), pane.socket.as_deref())
                    && !agent.session_id.is_empty()
            })?;
            Some(PaneAgentIdentity {
                pane: pane.pane_id.clone(),
                socket: pane.socket.clone(),
                agent_session_id: agent.session_id.clone(),
            })
        })
        .collect()
}

fn match_saved_identities(
    panes: &[PaneAgentIdentity],
    participants: &[Participant],
) -> HashMap<String, SavedIdentity> {
    let mut matched = HashMap::new();
    for pane in panes {
        let Some(participant) = participants.iter().find(|participant| {
            participant.pane == pane.pane
                && sockets_match(participant.socket.as_deref(), pane.socket.as_deref())
                && participant.agent_session_id == pane.agent_session_id
        }) else {
            continue;
        };
        let alias = participant
            .alias
            .as_deref()
            .filter(|alias| !is_auto_minted_alias(alias, participant.agent_kind))
            .map(str::to_string);
        if alias.is_some() || !participant.roles.is_empty() {
            matched.insert(
                pane.pane.clone(),
                SavedIdentity {
                    alias,
                    roles: participant.roles.clone(),
                },
            );
        }
    }
    matched
}

fn read_layouts() -> Result<HashMap<(String, String), String>> {
    let output = muxa::tmux::capture_control_on(
        None,
        &[
            "list-windows",
            "-a",
            "-F",
            "#{session_name}\t#{window_index}\t#{window_layout}",
        ],
    )
    .context("listing tmux window layouts")?;
    Ok(output
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '\t');
            Some((
                (fields.next()?.into(), fields.next()?.into()),
                fields.next()?.into(),
            ))
        })
        .collect())
}

async fn restore(path: &Path, socket: PathBuf) -> Result<()> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let snapshot: Snapshot =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let restore_identities = snapshot.sessions.iter().any(|session| {
        session.windows.iter().any(|window| {
            window
                .panes
                .iter()
                .any(|pane| pane.alias.is_some() || !pane.roles.is_empty())
        })
    });
    let client = restore_identities.then(|| Client::new(socket));
    let collaboration_socket = tmux_socket_name();
    let existing: HashSet<String> = match muxa::tmux::list_sessions() {
        Ok(sessions) => sessions.into_iter().map(|session| session.name).collect(),
        Err(error) if is_no_tmux_server(&error) => HashSet::new(),
        Err(error) => return Err(error).context("listing tmux sessions"),
    };

    for session in &snapshot.sessions {
        let reused = existing.contains(&session.name);
        if reused {
            println!("session '{}' already exists — reusing it", session.name);
        } else {
            control(&["new-session", "-d", "-s", &session.name])?;
        }
        for (window_number, window) in session.windows.iter().enumerate() {
            if window_number == 0 && !reused {
                control(&["rename-window", "-t", &session.name, &window.name])?;
            } else {
                control(&["new-window", "-t", &session.name, "-n", &window.name])?;
            }
            let target = format!("{}:{}", session.name, window.name);
            for _ in 0..window.panes.len().saturating_sub(1) {
                control(&["split-window", "-h", "-t", &target])?;
            }
            if !window.layout.is_empty() {
                control(&["select-layout", "-t", &target, &window.layout])?;
            }
            let output = muxa::tmux::capture_control_on(
                None,
                &[
                    "list-panes",
                    "-t",
                    &target,
                    "-F",
                    "#{pane_index} #{pane_id}",
                ],
            )?;
            let pane_ids: HashMap<u32, &str> = output
                .lines()
                .filter_map(|line| {
                    let (index, id) = line.split_once(' ')?;
                    Some((index.parse().ok()?, id))
                })
                .collect();
            let mut panes: Vec<&SnapshotPane> = window.panes.iter().collect();
            panes.sort_by_key(|pane| pane.index);
            for pane in panes {
                if let Some(pane_id) = pane_ids.get(&pane.index) {
                    populate_pane(
                        pane_id,
                        pane,
                        client.as_ref(),
                        collaboration_socket.as_deref(),
                    )
                    .await?;
                }
            }
        }
    }
    Ok(())
}

fn is_no_tmux_server(error: &muxa::tmux::TmuxError) -> bool {
    let muxa::tmux::TmuxError::NonZero(message) = error else {
        return false;
    };
    let message = message.trim();

    message.starts_with("no server running on ")
        || (message.starts_with("error connecting to ")
            && message.ends_with(" (No such file or directory)"))
}

fn control(args: &[&str]) -> Result<()> {
    muxa::tmux::run_control_on(None, args).with_context(|| format!("tmux {}", args.join(" ")))
}

fn send(pane_id: &str, text: &str) -> Result<()> {
    if !muxa::tmux::send_text_on(None, pane_id, text)
        || !muxa::tmux::send_text_on(None, pane_id, "\r")
    {
        bail!("failed to send command to tmux pane {pane_id}");
    }
    Ok(())
}

async fn populate_pane(
    pane_id: &str,
    pane: &SnapshotPane,
    client: Option<&Client>,
    socket: Option<&str>,
) -> Result<()> {
    // These heuristic waits preserve the proven startup sequencing of the old script.
    if let Some(container) = &pane.container {
        let entry = match container.as_str() {
            "je-dev" => "jedev".to_string(),
            "je-new" => "jenew".to_string(),
            _ => format!("docker exec -it {container} zsh"),
        };
        send(pane_id, &entry)?;
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    if let Some(cwd) = pane.cwd.as_deref() {
        send(pane_id, &format!("cd {cwd}"))?;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let Some(session_id) = pane.session_id.as_deref() else {
        return Ok(());
    };
    send(pane_id, &format!("claude --resume {session_id}"))?;
    tokio::time::sleep(Duration::from_secs(4)).await;
    let captured = muxa::tmux::capture_pane_on(None, pane_id)?;
    if captured.contains("trust this folder") || captured.contains("Yes, I trust") {
        control(&["send-keys", "-t", pane_id, "Down"])?;
        control(&["send-keys", "-t", pane_id, "Enter"])?;
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let short = |length| session_id.chars().take(length).collect::<String>();
    let label = pane
        .title
        .as_deref()
        .filter(|title| !title.is_empty())
        .map_or_else(|| short(8), str::to_string);
    println!("  {pane_id}: resumed {label} ({})", short(12));
    if let Some(client) = client.filter(|_| pane.alias.is_some() || !pane.roles.is_empty()) {
        restore_identity(client, pane_id, socket, pane).await;
    }
    Ok(())
}

fn is_retryable_identity_error(error: &RuntimeError) -> bool {
    matches!(error, RuntimeError::Daemon(message) if message.contains(
        "collaboration origin is not a hook-correlated tracked pane agent"
    ))
}

async fn restore_identity(
    client: &Client,
    pane_id: &str,
    socket: Option<&str>,
    pane: &SnapshotPane,
) {
    let origin = CollaborationOrigin {
        pane: pane_id.to_string(),
        socket: socket.map(str::to_string),
        console: false,
    };
    let alias_label = pane.alias.as_deref().unwrap_or("<none>");
    for attempt in 0..=15 {
        match client
            .collaboration_set_identity(&origin, pane.alias.as_deref(), &pane.roles)
            .await
        {
            Ok(_) => {
                println!("  {pane_id}: alias {alias_label}");
                return;
            }
            Err(error) if attempt < 15 && is_retryable_identity_error(&error) => {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(error) => {
                eprintln!("  {pane_id}: could not set alias {alias_label}: {error}");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_no_tmux_server_errors() {
        assert!(is_no_tmux_server(&muxa::tmux::TmuxError::NonZero(
            "no server running on /tmp/tmux-1001/default\n".into()
        )));
        assert!(is_no_tmux_server(&muxa::tmux::TmuxError::NonZero(
            "error connecting to /tmp/tmux-1001/default (No such file or directory)\n".into()
        )));
        assert!(is_no_tmux_server(&muxa::tmux::TmuxError::NonZero(
            "error connecting to /tmp/tmux-1001/default (No such file or directory)".into()
        )));
    }

    #[test]
    fn rejects_other_tmux_errors() {
        for message in ["tmux: command not found", "permission denied"] {
            assert!(!is_no_tmux_server(&muxa::tmux::TmuxError::NonZero(
                message.into()
            )));
        }
        assert!(!is_no_tmux_server(&muxa::tmux::TmuxError::Spawn(
            std::io::Error::new(std::io::ErrorKind::NotFound, "tmux: command not found")
        )));
    }

    #[test]
    fn collaboration_origin_is_always_an_operator_console() {
        assert_eq!(
            collaboration_origin_from(
                Some("%1".into()),
                Some("/tmp/tmux-1000/default,123,0".into()),
            ),
            CollaborationOrigin {
                pane: "%1".into(),
                socket: Some("default".into()),
                console: true,
            }
        );
        assert_eq!(
            collaboration_origin_from(None, Some("/tmp/tmux-1000/default,123,0".into())),
            CollaborationOrigin {
                pane: String::new(),
                socket: None,
                console: true,
            }
        );
    }

    #[test]
    fn snapshot_json_round_trip_preserves_python_schema() {
        let snapshot = Snapshot {
            sessions: vec![SnapshotSession {
                name: "work".into(),
                windows: vec![SnapshotWindow {
                    name: "main".into(),
                    layout: "layout".into(),
                    panes: vec![
                        SnapshotPane {
                            index: 0,
                            session_id: Some("abc".into()),
                            kind: Some("claude_code".into()),
                            title: Some("agent".into()),
                            cwd: SnapshotCwd::Value("/work".into()),
                            container: None,
                            alias: Some("builder".into()),
                            roles: vec!["implementation".into()],
                        },
                        SnapshotPane {
                            index: 1,
                            session_id: None,
                            kind: None,
                            title: None,
                            cwd: SnapshotCwd::Missing,
                            container: None,
                            alias: None,
                            roles: Vec::new(),
                        },
                        SnapshotPane {
                            index: 2,
                            session_id: Some("def".into()),
                            kind: Some("claude_code".into()),
                            title: Some("container".into()),
                            cwd: SnapshotCwd::Null,
                            container: Some("je-dev".into()),
                            alias: None,
                            roles: Vec::new(),
                        },
                    ],
                }],
            }],
        };
        let value = serde_json::to_value(&snapshot).unwrap();
        let panes = value["sessions"][0]["windows"][0]["panes"]
            .as_array()
            .unwrap();
        assert_eq!(panes[0]["cwd"], "/work");
        assert_eq!(panes[0]["alias"], "builder");
        assert_eq!(panes[0]["roles"][0], "implementation");
        assert!(!panes[1].as_object().unwrap().contains_key("kind"));
        assert!(!panes[1].as_object().unwrap().contains_key("title"));
        assert!(!panes[1].as_object().unwrap().contains_key("cwd"));
        assert!(!panes[1].as_object().unwrap().contains_key("alias"));
        assert!(!panes[1].as_object().unwrap().contains_key("roles"));
        assert!(panes[2].as_object().unwrap().contains_key("cwd"));
        assert!(panes[2]["cwd"].is_null());
        assert!(!panes[2].as_object().unwrap().contains_key("alias"));
        assert!(!panes[2].as_object().unwrap().contains_key("roles"));
        assert_eq!(serde_json::from_value::<Snapshot>(value).unwrap(), snapshot);
    }

    #[test]
    fn legacy_snapshot_without_identity_fields_deserializes() {
        let snapshot: Snapshot = serde_json::from_str(
            r#"{"sessions":[{"name":"work","windows":[{"name":"main","layout":"x","panes":[{"index":0,"session_id":"abc","container":null}]}]}]}"#,
        )
        .unwrap();
        let pane = &snapshot.sessions[0].windows[0].panes[0];
        assert_eq!(pane.alias, None);
        assert!(pane.roles.is_empty());
    }

    fn participant(pane: &str, session: &str, alias: Option<&str>, roles: &[&str]) -> Participant {
        Participant {
            agent_kind: muxa::AgentKind::ClaudeCode,
            agent_session_id: session.into(),
            pane: pane.into(),
            socket: Some("default".into()),
            pane_pid: None,
            room: muxa::collaboration::RoomId {
                host: "host".into(),
                socket: Some("default".into()),
                window_id: "@1".into(),
            },
            tmux_session_id: None,
            tmux_session_name: None,
            window_name: None,
            state: muxa::AgentState::Idle,
            cwd: None,
            alias: alias.map(str::to_string),
            roles: roles.iter().map(|role| (*role).to_string()).collect(),
            console: false,
        }
    }

    #[test]
    fn identities_match_pane_socket_and_agent_session() {
        let panes = vec![
            PaneAgentIdentity {
                pane: "%1".into(),
                socket: Some("default".into()),
                agent_session_id: "session-1".into(),
            },
            PaneAgentIdentity {
                pane: "%2".into(),
                socket: Some("default".into()),
                agent_session_id: "session-2".into(),
            },
            PaneAgentIdentity {
                pane: "%3".into(),
                socket: Some("default".into()),
                agent_session_id: "session-3".into(),
            },
            PaneAgentIdentity {
                pane: "%4".into(),
                socket: Some("other".into()),
                agent_session_id: "session-4".into(),
            },
            PaneAgentIdentity {
                pane: "%5".into(),
                socket: Some("default".into()),
                agent_session_id: "session-5".into(),
            },
        ];
        let participants = vec![
            participant("%1", "session-1", Some("builder"), &["implementation"]),
            participant("%2", "wrong-session", Some("reviewer"), &[]),
            participant("%3", "session-3", Some("claude2"), &[]),
            participant("%4", "session-4", Some("remote"), &[]),
        ];

        let matched = match_saved_identities(&panes, &participants);
        assert_eq!(
            matched.get("%1"),
            Some(&SavedIdentity {
                alias: Some("builder".into()),
                roles: vec!["implementation".into()],
            })
        );
        assert!(!matched.contains_key("%2"));
        assert!(!matched.contains_key("%3"));
        assert!(!matched.contains_key("%4"));
        assert!(!matched.contains_key("%5"));
    }

    #[test]
    fn classifies_only_unknown_origin_as_retryable() {
        assert!(is_retryable_identity_error(&RuntimeError::Daemon(
            "collaboration origin is not a hook-correlated tracked pane agent: %7; trigger an agent event or restart the agent".into()
        )));
        assert!(!is_retryable_identity_error(&RuntimeError::Daemon(
            "alias already in use: builder".into()
        )));
        assert!(!is_retryable_identity_error(&RuntimeError::Timeout(
            Duration::from_secs(1)
        )));
    }
}
