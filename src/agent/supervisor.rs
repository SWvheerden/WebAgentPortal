//! The agent registry: spawn, supervise, interrupt, stop, resume, delete.
//!
//! One [`Runner`] task owns each child process. Everything else talks to it
//! through a command channel, so the child's stdin has exactly one writer and
//! the status state machine has exactly one owner.

use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::FutureExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{RwLock, broadcast, mpsc};

use crate::config::Config;
use crate::db::{AgentRecord, Db, now_ms};
use crate::remote::Initiator;
use crate::repo::git;
use crate::uploads::{self, Attachment};

use super::process::{self, Action, ChildHandle, ExitInfo, ProcessMsg, SpawnConfig, Sweep};
use super::protocol::{
    self, EventKind, LaunchArgs, PermissionDecision, PermissionRequest, RateLimitInfo,
    SlashCommand, Subagent,
};
use super::resume;
use super::state::{PermissionMode, Status, Transition};

/// How long a child gets between SIGTERM and SIGKILL (§4).
pub const STOP_GRACE: Duration = Duration::from_secs(5);

/// Events pushed to every connected browser. The envelope is tagged with the
/// agent id so one socket serves the dashboard and every detail view (§7).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Event {
        agent_id: String,
        seq: i64,
        ts: i64,
        kind: String,
        payload: Value,
    },
    Status {
        agent_id: String,
        status: Status,
        status_detail: Option<String>,
        exit_code: Option<i64>,
        last_stderr: Option<String>,
        cost_usd: f64,
        /// Every subagent the running process has started, the finished ones
        /// included. Empty once the process is gone: its subagents went with it.
        #[serde(default)]
        subagents: Vec<Subagent>,
    },
    PermissionRequest {
        agent_id: String,
        request: PermissionRequest,
    },
    PermissionResolved {
        agent_id: String,
        request_id: String,
        behavior: String,
    },
    /// The agent's permission mode was changed after launch (§5). Sent to every
    /// browser, not just the agent's own page: the dashboard displays the mode
    /// too, and a stale one there reads as a promise the agent is not keeping.
    PermissionModeChanged {
        agent_id: String,
        mode: PermissionMode,
    },
    /// The agent's display name was changed after launch. Wide, like the mode:
    /// the dashboard card, the detail header and the browser tab all show the
    /// name, and a rename in one window must not leave the others stale.
    AgentRenamed {
        agent_id: String,
        name: String,
    },
    Partial {
        agent_id: String,
        payload: Value,
    },
    Commands {
        agent_id: String,
        commands: Vec<SlashCommand>,
    },
    Queued {
        agent_id: String,
        still_queued: Value,
    },
    AgentAdded {
        agent: Box<AgentRecord>,
    },
    AgentRemoved {
        agent_id: String,
    },
    CloneProgress {
        clone_id: String,
        line: String,
    },
    CloneDone {
        clone_id: String,
        path: Option<String>,
        error: Option<String>,
    },
    /// Account usage against the rate-limit windows. Account-wide rather than
    /// per-agent: whichever agent's CLI reported it last is speaking for all of
    /// them, so this carries no `agent_id`.
    RateLimit {
        info: Box<RateLimitInfo>,
    },
    /// Something worth telling the operator about: an unrecognised protocol
    /// event, a version mismatch, a failed git call.
    Notice {
        agent_id: Option<String>,
        level: String,
        text: String,
    },
}

/// What the spawn form sends.
#[derive(Debug, Clone, Deserialize)]
pub struct SpawnRequest {
    pub repo_path: String,
    pub task_name: String,
    #[serde(default)]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub max_budget_usd: Option<f64>,
    #[serde(default)]
    pub permission_mode: Option<PermissionMode>,
    /// Work in the main checkout instead of an isolated worktree (§6).
    #[serde(default)]
    pub in_place: bool,
    /// Check out this existing branch instead of creating a new one (§6). The
    /// name must already be a local branch; anything else is refused rather
    /// than created.
    #[serde(default)]
    pub existing_branch: Option<String>,
    /// Touch git not at all: run in the main checkout on whatever HEAD already
    /// is (§6). No worktree, no branch created, no checkout switched. Wins over
    /// `in_place`, `existing_branch` and `base_ref`, all of which ask for
    /// exactly the git work this mode refuses to do.
    #[serde(default)]
    pub no_branch: bool,
    #[serde(default)]
    pub add_dirs: Vec<String>,
    #[serde(default)]
    pub first_message: Option<String>,
    /// Spawn from this spec file, relative to the configured spec folder. The
    /// spec names the agent and becomes its first message, overriding
    /// `task_name` and `first_message`; the file is deleted with the agent.
    #[serde(default)]
    pub spec_file: Option<String>,
}

/// The answer to a spawn, including the soft-cap warning.
#[derive(Debug, Clone, Serialize)]
pub struct SpawnOutcome {
    pub agent: AgentRecord,
    pub warning: Option<String>,
}

/// An agent plus the live extras the UI needs.
#[derive(Debug, Clone, Serialize)]
pub struct AgentView {
    #[serde(flatten)]
    pub record: AgentRecord,
    pub running: bool,
    /// A terminal agent with no child process can be resumed (F7).
    pub resumable: bool,
    pub pending_permissions: Vec<PermissionRequest>,
    pub commands: Vec<SlashCommand>,
    /// The same list the live `status` message carries, so a page loaded
    /// mid-run starts from where the run is.
    pub subagents: Vec<Subagent>,
}

/// What a delete takes with it, beyond the agent itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeleteOptions {
    /// Go ahead even though uncommitted or unpushed work would be lost.
    pub force: bool,
    /// Delete the agent's local branch, if we created it.
    pub delete_branch: bool,
    /// Delete the agent's branch on its remote, if we created it.
    pub delete_remote_branch: bool,
    /// Remove the agent's worktree, if it has one. A kept worktree keeps its
    /// branch checked out, so it cannot be combined with `delete_branch`.
    pub delete_worktree: bool,
}

impl Default for DeleteOptions {
    /// What Delete always did: remove the worktree, keep the branches.
    fn default() -> Self {
        Self {
            force: false,
            delete_branch: false,
            delete_remote_branch: false,
            delete_worktree: true,
        }
    }
}

/// What a delete would destroy, when it is refused.
#[derive(Debug, Clone, Serialize)]
pub struct DeleteRefusal {
    pub report: git::SafetyReport,
    pub message: String,
}

#[derive(Debug)]
enum AgentCommand {
    /// A message to type at the agent, with the files attached to it. The
    /// attachments have already been checked against the agent's pending
    /// uploads; the runner only formats them.
    Send {
        text: String,
        attachments: Vec<Attachment>,
    },
    Decide {
        request_id: String,
        decision: PermissionDecision,
        /// Which client answered (§12).
        initiator: Initiator,
    },
    Interrupt,
    SetPermissionMode(PermissionMode),
    Stop,
}

struct RunnerHandle {
    tx: mpsc::UnboundedSender<AgentCommand>,
    commands: Arc<RwLock<Vec<SlashCommand>>>,
    /// The runner's subagent list, shared so a view can read it.
    subagents: Arc<RwLock<Vec<Subagent>>>,
    /// The runner's base status — what the transitions alone say, before an
    /// open prompt covers it. The auto-resume census reads it: an agent out of
    /// tokens under a prompt is stored as `awaiting_approval`, and must not
    /// read as one that has got going again.
    base_status: Arc<RwLock<Status>>,
    /// Which launch this handle belongs to. A runner only ever deregisters its
    /// own generation, so a stale task cannot evict a live one.
    generation: u64,
}

/// The registry of live agents.
pub struct Supervisor {
    db: Db,
    config: Arc<RwLock<Config>>,
    runners: Arc<RwLock<HashMap<String, RunnerHandle>>>,
    /// The pids of every live agent CLI. Each is its own group leader, and no
    /// agent may ever sweep another's group.
    agent_pids: Arc<RwLock<HashSet<i32>>>,
    next_generation: AtomicU64,
    /// The last rate-limit snapshot any agent's CLI reported. Kept so a browser
    /// that connects between two events still sees the numbers, rather than a
    /// blank panel until the next API call.
    rate_limit: Arc<RwLock<Option<(i64, RateLimitInfo)>>>,
    /// The auto-resume watcher, while one is running (§4). Held so shutdown can
    /// stop it: a tick during the teardown would type at a child that is on its
    /// way out. A plain mutex because it is taken for a handle and released,
    /// never across an await, and because starting the watcher is not async.
    auto_resume: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    bus: broadcast::Sender<ServerMsg>,
    /// Holds `uploads/<agent-id>/` (the agent's copies, which it may read
    /// through a `Read(//…/**)` allow rule) and `blobs/<agent-id>/` (the
    /// portal's private copies, which it is never given).
    files_root: PathBuf,
}

/// The most files one message may carry.
pub const MAX_ATTACHMENTS: usize = 32;

impl Supervisor {
    pub fn new(db: Db, config: Arc<RwLock<Config>>) -> Arc<Self> {
        // Tests never write into the real home, and never share a root: test
        // agents reuse ids like `agent-1`.
        let files_root = if cfg!(test) {
            std::env::temp_dir().join(format!(
                "claude-web-test-files-{}",
                uuid::Uuid::new_v4().simple()
            ))
        } else {
            crate::config::state_dir()
        };
        Self::with_files_root(db, config, files_root)
    }

    /// [`Supervisor::new`], keeping upload folders under `files_root`.
    pub fn with_files_root(db: Db, config: Arc<RwLock<Config>>, files_root: PathBuf) -> Arc<Self> {
        let (bus, _) = broadcast::channel(2048);
        Arc::new(Self {
            db,
            config,
            runners: Arc::new(RwLock::new(HashMap::new())),
            agent_pids: Arc::new(RwLock::new(HashSet::new())),
            next_generation: AtomicU64::new(1),
            rate_limit: Arc::new(RwLock::new(None)),
            auto_resume: std::sync::Mutex::new(None),
            bus,
            files_root,
        })
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    /// One agent's upload folder. Keyed by id, not slug: the id never changes
    /// and is never reused.
    pub fn uploads_dir(&self, agent_id: &str) -> PathBuf {
        self.files_root.join("uploads").join(agent_id)
    }

    /// The portal's private copies of one agent's uploads: outside anything
    /// the agent is given, so downloads and restores never trust its folder.
    pub fn blobs_dir(&self, agent_id: &str) -> PathBuf {
        self.files_root.join("blobs").join(agent_id)
    }

    /// The last rate-limit snapshot and when it was taken, for a freshly
    /// loaded page. `None` until some agent's CLI has reported one, or a stored
    /// one has been restored.
    pub async fn rate_limit(&self) -> Option<(i64, RateLimitInfo)> {
        self.rate_limit.read().await.clone()
    }

    /// Load the stored snapshot into memory at startup.
    ///
    /// Without this the panel is empty on every restart until an agent runs a
    /// turn — which is exactly backwards, because the moment the figure matters
    /// most is when the account is rate-limited and nothing *can* run. The
    /// windows carry absolute reset times, so a stored snapshot stays
    /// meaningful; the frontend is told how old it is and drops any window that
    /// has since reset.
    pub async fn restore_rate_limit(&self) {
        let stored = match self.db.run(|db| db.rate_limit()).await {
            Ok(stored) => stored,
            Err(err) => {
                tracing::warn!(?err, "could not read the stored rate limit");
                return;
            }
        };
        let Some((captured_at, value)) = stored else {
            return;
        };
        match serde_json::from_value::<RateLimitInfo>(value) {
            Ok(info) => {
                tracing::info!(captured_at, "restored the account's last known usage");
                *self.rate_limit.write().await = Some((captured_at, info));
            }
            Err(err) => tracing::warn!(?err, "the stored rate limit did not parse"),
        }
    }

    // -- auto-resume --------------------------------------------------------

    /// Start the watcher that types `resume where you left off` at every agent
    /// the account's token limit stopped, once there are tokens again (§4).
    ///
    /// A clock rather than a reaction to an event, because the event that would
    /// announce the reset does not exist: the CLI reports usage when it makes
    /// an API call, and an account with every agent out of tokens makes none.
    /// The watcher outlives every agent, so it is started once at boot; its
    /// handle is kept so [`Supervisor::shutdown`] can stop it rather than leave
    /// it typing at children that are being torn down.
    pub fn start_auto_resume(self: &Arc<Self>) {
        self.watch_every(resume::TICK);
    }

    /// [`Supervisor::start_auto_resume`] with the period exposed, so a test can
    /// watch the loop actually tick without waiting out half a minute.
    fn watch_every(self: &Arc<Self>, tick: Duration) {
        let sup = self.clone();
        let handle = tokio::spawn(async move {
            let mut stalls: HashMap<String, resume::Stall> = HashMap::new();
            loop {
                tokio::time::sleep(tick).await;
                // A pass that panics must not take the watcher down with it:
                // every later window reset would then go unnoticed, for the
                // life of the process, without a word.
                let pass = AssertUnwindSafe(sup.auto_resume_pass(&mut stalls, now_ms()))
                    .catch_unwind()
                    .await;
                if pass.is_err() {
                    tracing::error!("an auto-resume pass panicked; the watcher is carrying on");
                }
            }
        });
        if let Some(previous) = self
            .auto_resume
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(handle)
        {
            // Only a second call could produce one, which no caller makes; two
            // watchers would nudge each agent twice.
            previous.abort();
        }
    }

    /// Stop the watcher. Called at shutdown, before the children are asked to
    /// stop: a tick landing during the teardown would resume an agent whose
    /// child is already on its way out, persisting a message nothing will ever
    /// answer and flipping the status to `working` moments before every agent
    /// is marked stopped.
    pub fn stop_auto_resume(&self) {
        if let Some(handle) = self
            .auto_resume
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            handle.abort();
            tracing::debug!("the auto-resume watcher has been stopped");
        }
    }

    /// One look: tell every agent the limit stopped to carry on, where the
    /// account is known to have tokens and the agent's own budget allows it.
    /// Answers with the ids it spoke to.
    ///
    /// `stalls` is the watcher's memory between passes — when each agent
    /// stopped, how often it has been nudged, and whether it has since got
    /// anywhere ([`resume::Stall`]). `now` is passed in rather than read so the
    /// backoff can be tested across hours without waiting any.
    pub async fn auto_resume_pass(
        &self,
        stalls: &mut HashMap<String, resume::Stall>,
        now: i64,
    ) -> Vec<String> {
        if !self.config().await.auto_resume {
            stalls.clear();
            return Vec::new();
        }
        let (stalled, working, held) = self.stall_census().await;
        // An agent that is no longer running cannot be resumed and is not
        // remembered; one that has been working long enough to have got
        // somewhere has ended its stall, and its next one starts with a fresh
        // budget. One held under a prompt is left exactly as it was.
        stalls.retain(|id, _| stalled.contains(id) || working.contains(id) || held.contains(id));
        let recovered: Vec<String> = working
            .iter()
            .filter(|id| stalls.get_mut(*id).is_some_and(|s| s.working(now)))
            .cloned()
            .collect();
        for id in recovered {
            stalls.remove(&id);
        }
        if stalled.is_empty() {
            return Vec::new();
        }

        let snapshot = self.rate_limit().await;
        let snapshot = snapshot.as_ref().map(|(at, info)| (*at, info));
        let mut resumed = Vec::new();
        for id in stalled {
            let stall = stalls
                .entry(id.clone())
                .or_insert_with(|| resume::Stall::new(now));
            stall.stalled();
            let verdict = resume::verdict(snapshot, stall.since_ms, now);
            // Evidence that has just arrived hands the budget back: what the
            // budget bounds is guessing, and this is the refresh it was
            // standing in for.
            stall.saw(verdict);
            let evidence = match verdict {
                // The window has not reset. The common answer, and the one the
                // whole feature is waiting for.
                resume::Verdict::Held => continue,
                resume::Verdict::Tokens => true,
                resume::Verdict::NoEvidence => false,
            };
            if !stall.due(now, evidence) {
                continue;
            }
            // Which phase this nudge belongs to has to be read before it is
            // counted, since counting it is what ends the phase.
            let probe = stall.probing();
            // Counted before it is sent: a nudge that failed halfway still
            // spent its turn, and must not be free to repeat next tick.
            stall.nudged(now);
            let resets_at = snapshot.and_then(|(_, info)| resume::resets_at_ms(info));
            if self.nudge(&id, resets_at, evidence, probe).await {
                resumed.push(id.clone());
            }
            // Two different pieces of news, and the operator needs to be able
            // to tell them apart: the watcher has slowed to an hourly probe, or
            // it has stopped for good.
            if stall.stopped() {
                self.announce_stopped(&id).await;
            } else if !probe && stall.probing() {
                self.announce_slowed(&id).await;
            }
        }
        resumed
    }

    /// The live agents, split into the ones the token limit stopped and the
    /// ones doing anything else.
    ///
    /// Running in both cases: a record left at `rate_limited` by a server that
    /// died is the memory of an agent, and Resume is what brings those back
    /// (§10).
    ///
    /// A third list holds the ones out of tokens *under an open prompt*: stored
    /// as `awaiting_approval`, since the prompt is what the operator has to
    /// act on, but still out of tokens underneath. They are neither: not
    /// nudged — typing at an agent waiting on an answer resumes nothing — and
    /// not working, so their stall, its backoff and whether the watcher has
    /// given up on them all survive until the prompt clears.
    async fn stall_census(&self) -> (Vec<String>, Vec<String>, Vec<String>) {
        let records = match self.db.run(|db| db.list_agents()).await {
            Ok(records) => records,
            Err(err) => {
                tracing::warn!(?err, "could not read the agent list to auto-resume");
                return (Vec::new(), Vec::new(), Vec::new());
            }
        };
        let runners = self.runners.read().await;
        let mut stalled = Vec::new();
        let mut working = Vec::new();
        let mut held = Vec::new();
        for record in records {
            let Some(handle) = runners.get(&record.id) else {
                continue;
            };
            if record.status == Status::RateLimited {
                stalled.push(record.id);
            } else if *handle.base_status.read().await == Status::RateLimited {
                held.push(record.id);
            } else {
                working.push(record.id);
            }
        }
        (stalled, working, held)
    }

    /// Type the prompt at one agent, and say — in the agent's own log, not only
    /// in a toast — that it was ours. Answers whether it was delivered.
    ///
    /// The prompt is written to the child as an ordinary user message and is
    /// persisted as one, which is honest about what the agent was told but not
    /// about who told it; without the marker the transcript shows the operator
    /// typing at 4am. The marker is written *first* and awaited, so it cannot
    /// race the runner's own row and land after the message it annotates. That
    /// leaves one gap — a child that goes away in between — and a second line
    /// closes it rather than leaving the log claiming a resume that never
    /// happened.
    async fn nudge(
        &self,
        id: &str,
        resets_at_ms: Option<i64>,
        evidence: bool,
        probe: bool,
    ) -> bool {
        self.log_system(
            id,
            json!({
                "type": "system",
                "subtype": "auto_resume",
                "prompt": resume::RESUME_PROMPT,
                "resets_at_ms": resets_at_ms,
                // Whether the account was known to have tokens or the watcher
                // was guessing. The difference is worth having in the log when
                // the resume turns out to have been premature.
                "evidence": evidence,
                // A dense nudge, or one of the hourly probes that follow them.
                "phase": if probe { "probe" } else { "dense" },
            }),
        )
        .await;

        if let Err(err) = self.send_message(id, resume::RESUME_PROMPT, &[]).await {
            tracing::error!(agent = %id, ?err, "the auto-resume prompt was not delivered");
            self.log_system(
                id,
                json!({
                    "type": "system",
                    "subtype": "auto_resume_failed",
                    "error": format!("{err:#}"),
                }),
            )
            .await;
            self.broadcast(ServerMsg::Notice {
                agent_id: Some(id.to_string()),
                level: "warn".to_string(),
                text: format!("Could not auto-resume this agent: {err:#}"),
            });
            return false;
        }

        tracing::info!(agent = %id, evidence, "tokens are back; resumed the agent");
        self.broadcast(ServerMsg::Notice {
            agent_id: Some(id.to_string()),
            level: "info".to_string(),
            text: format!(
                "Tokens are back — told the agent to {}.",
                resume::RESUME_PROMPT
            ),
        });
        true
    }

    /// Say that the watcher has dropped to an hourly probe.
    ///
    /// Half an hour of nudges have gone unanswered, which is worth saying —
    /// but it is emphatically not giving up, and the line says so, because the
    /// operator reading it at midnight is deciding whether to stay up.
    async fn announce_slowed(&self, id: &str) {
        tracing::info!(agent = %id, "auto-resume has slowed to an hourly probe");
        self.log_system(
            id,
            json!({
                "type": "system",
                "subtype": "auto_resume_slowed",
                "tries": resume::DENSE_TRIES,
                "probe_ms": resume::PROBE_MS,
            }),
        )
        .await;
        self.broadcast(ServerMsg::Notice {
            agent_id: Some(id.to_string()),
            level: "info".to_string(),
            text: format!(
                "Still out of tokens after {} automatic attempts. Auto-resume is still \
                 watching, and will try again about once an hour.",
                resume::DENSE_TRIES
            ),
        });
    }

    /// Say that the budget is spent, once, as it is spent.
    ///
    /// Silence here is indistinguishable from patience: the dashboard says
    /// *Out of tokens* either way, and the transcript shows the same handful of
    /// markers whether the watcher is still waiting on the window or has given
    /// up on it. That is the difference between going to bed and not, so it is
    /// said rather than left to be inferred.
    ///
    /// Sent as the last nudge goes out rather than on the ticks that follow, so
    /// it lands once per stall — nothing hands [`resume::MAX_NUDGES`] back, so
    /// unlike the dense budget this really is the end of it.
    async fn announce_stopped(&self, id: &str) {
        tracing::warn!(agent = %id, "auto-resume has given up on this agent");
        self.log_system(
            id,
            json!({
                "type": "system",
                "subtype": "auto_resume_exhausted",
                "nudges": resume::MAX_NUDGES,
            }),
        )
        .await;
        self.broadcast(ServerMsg::Notice {
            agent_id: Some(id.to_string()),
            level: "warn".to_string(),
            text: format!(
                "Auto-resume has stopped after {} attempts and the agent is still out of \
                 tokens. Nothing further will be tried automatically — send it a message \
                 yourself once the account has tokens again.",
                resume::MAX_NUDGES
            ),
        });
    }

    /// Append a `system` event to an agent's log and put it on the bus.
    ///
    /// A failure is said out loud: this is the transcript's only record that
    /// the server, rather than the operator, typed something, and losing it
    /// silently recreates the confusion it exists to prevent.
    async fn log_system(&self, id: &str, payload: Value) {
        let agent_id = id.to_string();
        let payload_for_db = payload.clone();
        match self
            .db
            .run(move |db| db.append_event(&agent_id, EventKind::System, &payload_for_db))
            .await
        {
            Ok(seq) => self.broadcast(ServerMsg::Event {
                agent_id: id.to_string(),
                seq,
                ts: now_ms(),
                kind: EventKind::System.as_str().to_string(),
                payload,
            }),
            Err(err) => {
                tracing::error!(agent = %id, ?err, ?payload, "could not log a system event")
            }
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ServerMsg> {
        self.bus.subscribe()
    }

    pub fn broadcast(&self, msg: ServerMsg) {
        // A send error only means nobody is listening.
        let _ = self.bus.send(msg);
    }

    pub async fn config(&self) -> Config {
        self.config.read().await.clone()
    }

    pub async fn set_config(&self, cfg: Config) {
        *self.config.write().await = cfg;
    }

    pub async fn is_running(&self, id: &str) -> bool {
        self.runners.read().await.contains_key(id)
    }

    pub async fn running_count(&self) -> usize {
        self.runners.read().await.len()
    }

    /// Every agent with its live extras.
    pub async fn list(&self) -> Result<Vec<AgentView>> {
        let records = self.db.run(|db| db.list_agents()).await?;
        let mut out = Vec::with_capacity(records.len());
        for record in records {
            out.push(self.view(record).await?);
        }
        Ok(out)
    }

    pub async fn view(&self, record: AgentRecord) -> Result<AgentView> {
        let id = record.id.clone();
        let runners = self.runners.read().await;
        let (running, commands, subagents) = match runners.get(&id) {
            Some(handle) => (
                true,
                handle.commands.read().await.clone(),
                handle.subagents.read().await.clone(),
            ),
            None => (false, Vec::new(), Vec::new()),
        };
        drop(runners);
        // A dead process cannot be answered: its request ids died with it, so a
        // stopped agent shows no pending approvals even though they are still
        // on the event log.
        let pending = if running {
            let id = id.clone();
            self.db
                .run(move |db| db.pending_permissions(&id))
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Ok(AgentView {
            resumable: !running && record.status.is_terminal(),
            running: running && record.status.is_live(),
            record,
            pending_permissions: pending,
            commands,
            subagents,
        })
    }

    // -- spawning -----------------------------------------------------------

    /// Create an agent: allocate names, prepare the worktree, launch the child.
    pub async fn spawn_agent(&self, req: SpawnRequest) -> Result<SpawnOutcome> {
        let cfg = self.config().await;
        if let Some(model) = req.model.as_deref().filter(|m| !m.trim().is_empty()) {
            protocol::validate_cli_value("model", model)?;
        }
        if let Some(effort) = req.effort.as_deref().filter(|e| !e.trim().is_empty()) {
            protocol::validate_cli_value("effort", effort)?;
        }

        // The repository, and every extra directory the agent is given, must be
        // inside the configured roots. Otherwise a spawn is an arbitrary-path
        // primitive: a non-git directory becomes the work path verbatim, and
        // `--add-dir /` hands the agent the whole filesystem.
        let roots = cfg.roots();
        let requested = crate::config::expand_tilde(&req.repo_path);
        let extra: Vec<PathBuf> = req
            .add_dirs
            .iter()
            .filter(|d| !d.trim().is_empty())
            .map(|d| crate::config::expand_tilde(d))
            .collect();
        let roots_for_check = roots.clone();
        let state_for_check = self.files_root.clone();
        let (repo_path, add_dirs, target) = tokio::task::spawn_blocking(move || -> Result<_> {
            let repo = crate::config::confine_to_roots(&requested, &roots_for_check)
                .context("the repository")?;
            if !repo.is_dir() {
                bail!("{} is not a directory", repo.display());
            }
            // Pointing at a root itself is a rootless spawn (§6). Decided from
            // the resolved path, so it is the same answer however the caller
            // spelled it and whatever flags the request carried.
            let target = if crate::config::is_configured_root(&repo, &roots_for_check) {
                SpawnTarget::Root
            } else {
                SpawnTarget::Repo
            };
            crate::config::refuse_overlap("the repository", &repo, &state_for_check)?;
            let mut dirs = Vec::with_capacity(extra.len());
            for dir in extra {
                let dir = crate::config::confine_to_roots(&dir, &roots_for_check)
                    .with_context(|| format!("extra directory {}", dir.display()))?;
                crate::config::refuse_overlap("extra directory", &dir, &state_for_check)?;
                dirs.push(dir.to_string_lossy().to_string());
            }
            Ok((repo, dirs, target))
        })
        .await
        .context("path check panicked")??;

        // A spec decides the name and the first message, so it is read before
        // either is used. Confined to the spec folder by the resolver.
        let mut req = req;
        let spec_file = match req.spec_file.as_deref().filter(|s| !s.trim().is_empty()) {
            None => None,
            Some(relative) => {
                let Some(dir) = cfg.spec_dir() else {
                    bail!("no spec folder is configured");
                };
                let relative = relative.to_string();
                let spec =
                    tokio::task::spawn_blocking(move || crate::specs::resolve(&dir, &relative))
                        .await
                        .context("spec read panicked")??;
                req.task_name = spec.agent_name;
                req.first_message = Some(spec.first_message);
                Some(spec.path.to_string_lossy().to_string())
            }
        };

        let taken_slugs: HashSet<String> = self
            .db
            .run(|db| db.taken_names())
            .await?
            .into_iter()
            .collect();

        let task_name = if req.task_name.trim().is_empty() {
            repo_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "agent".to_string())
        } else {
            req.task_name.trim().to_string()
        };

        let prefix = cfg.branch_prefix.clone();
        let repo_for_prep = repo_path.clone();
        let req_for_prep = req.clone();
        let name_for_prep = task_name.clone();
        // All git and filesystem work happens off the runtime.
        let prepared = tokio::task::spawn_blocking(move || {
            prepare_workspace(
                &repo_for_prep,
                &name_for_prep,
                &prefix,
                &taken_slugs,
                &req_for_prep,
                target,
            )
        })
        .await
        .context("workspace preparation panicked")??;

        let id = uuid::Uuid::new_v4().to_string();
        let now = now_ms();
        let record = AgentRecord {
            id: id.clone(),
            name: task_name,
            slug: prepared.slug,
            repo_path: repo_path.to_string_lossy().to_string(),
            work_path: prepared.work_path.to_string_lossy().to_string(),
            is_git: prepared.is_git,
            branch: prepared.branch,
            base_ref: prepared.base_ref,
            uses_worktree: prepared.uses_worktree,
            branch_is_new: prepared.branch_is_new,
            is_root: prepared.is_root,
            permission_mode: req.permission_mode.unwrap_or(cfg.default_permission_mode),
            model: req
                .model
                .clone()
                .or_else(|| Some(cfg.default_model.clone())),
            effort: req.effort.clone(),
            max_budget_usd: req.max_budget_usd,
            add_dirs,
            spec_file,
            status: Status::Starting,
            status_detail: None,
            exit_code: None,
            last_stderr: None,
            cost_usd: 0.0,
            created_at: now,
            last_active_at: now,
        };

        {
            let record = record.clone();
            self.db.run(move |db| db.insert_agent(&record)).await?;
        }
        {
            let path = record.repo_path.clone();
            self.db.run(move |db| db.touch_repo(&path)).await.ok();
        }

        let mut warnings: Vec<String> = Vec::new();
        let running = self.running_count().await;
        if running >= cfg.max_agents {
            warnings.push(format!(
                "{running} agents are already running (soft cap {}). Spawned anyway.",
                cfg.max_agents
            ));
        }
        // A root agent's cwd contains `<root>/.worktrees`, so it can reach the
        // in-flight checkouts of every other agent in that root (§6, "What a
        // root agent can reach"). Named here because the scanner skips
        // dot-directories, so this is otherwise invisible.
        //
        // Returned to the caller only, never broadcast. `Notice` is not
        // subscription-filtered, so broadcasting would toast this at every open
        // socket — including clients watching an unrelated agent — while the
        // one operator who needs it navigates away before the toast is read.
        // The spawn response carries it to the agent page instead, which shows
        // it as a warnbox that stays put.
        if record.is_root {
            let neighbours = match self.db.run(|db| db.list_agents()).await {
                Ok(agents) => worktrees_under_root(&repo_path, &agents, &record.id),
                Err(err) => {
                    // A safety warning that cannot be computed must not read as
                    // "there is nothing to warn about".
                    tracing::warn!(
                        agent = %record.slug,
                        ?err,
                        "could not check for other agents' worktrees under the root; \
                         spawning without that warning"
                    );
                    Vec::new()
                }
            };
            if let Some(text) = root_worktree_warning(&record.repo_path, &neighbours) {
                warnings.push(text);
            }
        }
        let warning = (!warnings.is_empty()).then(|| warnings.join(" "));

        self.broadcast(ServerMsg::AgentAdded {
            agent: Box::new(record.clone()),
        });

        self.launch(&record, false, req.first_message.clone())
            .await?;

        Ok(SpawnOutcome {
            agent: record,
            warning,
        })
    }

    /// Resume a stopped agent with `--resume <session_id>` (F7).
    pub async fn resume(&self, id: &str) -> Result<()> {
        if self.is_running(id).await {
            bail!("agent is already running");
        }
        let record = self.require_agent(id).await?;
        self.launch(&record, true, None).await
    }

    async fn launch(
        &self,
        record: &AgentRecord,
        resume: bool,
        first: Option<String>,
    ) -> Result<()> {
        // An agent made before this check, or a root edited since, may name a
        // folder overlapping the portal's state folder: it is refused here, on
        // every launch and resume, rather than run.
        let state = self.files_root.clone();
        let mut paths = vec![
            ("its repository", record.repo_path.clone()),
            ("its working directory", record.work_path.clone()),
        ];
        paths.extend(
            record
                .add_dirs
                .iter()
                .map(|d| ("an extra directory", d.clone())),
        );
        tokio::task::spawn_blocking(move || -> Result<()> {
            for (what, path) in paths {
                crate::config::refuse_overlap(what, Path::new(&path), &state)?;
            }
            Ok(())
        })
        .await
        .context("path check panicked")??;

        let cfg = self.config().await;
        let work_path = PathBuf::from(&record.work_path);
        // The agent reads its attachments from its upload folder. It is not
        // given the folder with `--add-dir`, which would make it a
        // configuration root (its `.claude/`, `CLAUDE.md` and the rest would
        // be loaded) and auto-approve Write and Edit there; it gets a rule
        // allowing Read of the folder and nothing else. Derived from the id on
        // every launch and resume, never stored.
        let uploads = self.uploads_dir(&record.id);
        let spawn_config = SpawnConfig {
            claude_bin: cfg.claude_bin.clone(),
            cwd: work_path,
            args: launch_args(record, &cfg, resume, Some(&uploads)),
        };

        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let commands = Arc::new(RwLock::new(Vec::new()));
        let subagents = Arc::new(RwLock::new(Vec::new()));
        let shared_base = Arc::new(RwLock::new(Status::Starting));

        // Claim the registry slot before anything else happens. Checking
        // `is_running` and inserting separately would let two concurrent
        // resumes both pass the check and start two children on one session id;
        // claiming first also means nothing below this line runs twice, so a
        // losing resume changes no state at all before it bails.
        {
            let mut runners = self.runners.write().await;
            if runners.contains_key(&record.id) {
                bail!("agent {} is already running", record.slug);
            }
            runners.insert(
                record.id.clone(),
                RunnerHandle {
                    tx: cmd_tx,
                    commands: commands.clone(),
                    subagents: subagents.clone(),
                    base_status: shared_base.clone(),
                    generation,
                },
            );
        }

        // Approvals left outstanding by an earlier process died with it: their
        // request ids mean nothing to the new child, so close them before it
        // starts rather than showing the operator a card that can never be
        // answered (§5).
        let id_for_expiry = record.id.clone();
        let expired = self
            .db
            .run(move |db| db.expire_pending_permissions(&id_for_expiry))
            .await
            .unwrap_or_default();
        for request_id in expired {
            self.broadcast(ServerMsg::PermissionResolved {
                agent_id: record.id.clone(),
                request_id,
                behavior: "expired".to_string(),
            });
        }

        let (child, msgs) = match process::spawn(&spawn_config) {
            Ok(pair) => pair,
            Err(err) => {
                // Give the slot back, or the agent could never be launched again.
                deregister(&self.runners, &record.id, generation).await;
                let text = format!("{err:#}");
                let id = record.id.clone();
                let text_for_db = text.clone();
                self.db
                    .run(move |db| {
                        db.set_status(&id, Status::Failed, None, None, Some(&text_for_db))
                    })
                    .await
                    .ok();
                self.broadcast(ServerMsg::Status {
                    agent_id: record.id.clone(),
                    status: Status::Failed,
                    status_detail: None,
                    exit_code: None,
                    last_stderr: Some(text),
                    cost_usd: record.cost_usd,
                    subagents: Vec::new(),
                });
                return Err(err);
            }
        };

        self.agent_pids.write().await.insert(child.pid as i32);

        let mut runner = Runner {
            id: record.id.clone(),
            agent_pids: self.agent_pids.clone(),
            db: self.db.clone(),
            bus: self.bus.clone(),
            child,
            msgs,
            cmd_rx,
            cmd_closed: false,
            status: Status::Starting,
            base_status: Status::Starting,
            shared_base,
            status_detail: None,
            cost_usd: record.cost_usd,
            pending: HashMap::new(),
            next_request_id: 1,
            outstanding: HashSet::new(),
            init_request_id: None,
            commands,
            subagents,
            stop_requested: false,
            last_stderr: None,
            sweep: Arc::new(RwLock::new(Sweep::default())),
            last_refresh: std::time::Instant::now(),
            seen_table_ms: Arc::new(std::sync::atomic::AtomicI64::new(i64::MIN)),
            grace: STOP_GRACE,
            recently_sent: std::collections::VecDeque::new(),
            rate_limit: self.rate_limit.clone(),
        };

        // Status starts at Starting for both a first launch and a resume.
        runner.set_status(Transition::Spawned).await;
        // Ask for the slash command list up front (F9). The answer doubles as
        // the readiness signal that moves the agent to `Idle`, so remember
        // which request it is.
        let init_id = runner.send_control(protocol::initialize_request);
        runner.init_request_id = Some(init_id);
        if let Some(text) = first
            && !text.trim().is_empty()
        {
            runner.send_user_message(&text, &[]).await;
        }

        let runners = self.runners_ref();
        let id = record.id.clone();
        let agent_pids = self.agent_pids.clone();
        let child_pid = runner.child.pid as i32;
        tokio::spawn(async move {
            runner.run().await;
            agent_pids.write().await.remove(&child_pid);
            deregister(&runners, &id, generation).await;
        });
        Ok(())
    }

    /// The registry is shared with each runner task so it can deregister
    /// itself when the child exits.
    fn runners_ref(&self) -> Arc<RwLock<HashMap<String, RunnerHandle>>> {
        self.runners.clone()
    }

    // -- verbs --------------------------------------------------------------

    /// Type `text` at the agent, with the named uploads attached.
    ///
    /// Each name must be one of this agent's pending uploads; the client
    /// names files and never supplies a path. Once the message is handed to
    /// the runner the files are marked sent, which takes them out of the
    /// composer for good.
    pub async fn send_message(&self, id: &str, text: &str, attachments: &[String]) -> Result<()> {
        let mut seen = HashSet::new();
        let names: Vec<String> = attachments
            .iter()
            .filter(|name| seen.insert(name.as_str()))
            .cloned()
            .collect();
        if names.len() > MAX_ATTACHMENTS {
            bail!("a message can carry at most {MAX_ATTACHMENTS} attachments");
        }
        // Claimed before anything is sent, all or none: a second tab sending
        // the same file, or a withdraw racing this send, loses here rather
        // than leaving a trailer that names a file that is gone.
        let claimed = if names.is_empty() {
            Vec::new()
        } else {
            let agent_id = id.to_string();
            let to_claim = names.clone();
            self.db
                .run(move |db| db.claim_uploads(&agent_id, &to_claim))
                .await?
        };
        // The agent can rewrite its copies, so each is checked against what
        // was uploaded and rewritten from the private copy if it has changed:
        // the trailer only ever names the bytes the operator sent.
        if !claimed.is_empty() {
            let blob_dir = self.blobs_dir(id);
            let agent_dir = self.uploads_dir(id);
            let rows = claimed.clone();
            let checked = match tokio::task::spawn_blocking(move || -> Result<()> {
                for row in &rows {
                    if !uploads::agent_copy_matches(&agent_dir, &row.name, row.size, &row.sha256) {
                        uploads::restore_copy(
                            &blob_dir,
                            &agent_dir,
                            &row.name,
                            row.size,
                            &row.sha256,
                        )
                        .with_context(|| format!("{} could not be restored", row.name))?;
                    }
                }
                Ok(())
            })
            .await
            {
                Ok(result) => result,
                Err(err) => Err(anyhow!(err)),
            };
            if let Err(err) = checked {
                let agent_id = id.to_string();
                let names = names.clone();
                self.db
                    .run(move |db| db.release_uploads(&agent_id, &names))
                    .await
                    .ok();
                return Err(err);
            }
        }
        let dir = self.uploads_dir(id);
        let files = claimed
            .into_iter()
            .map(|row| Attachment {
                path: dir.join(&row.name).to_string_lossy().to_string(),
                name: row.name,
                size: row.size,
            })
            .collect();
        let sent = self
            .command(
                id,
                AgentCommand::Send {
                    text: text.to_string(),
                    attachments: files,
                },
            )
            .await;
        if sent.is_err() && !names.is_empty() {
            // Never reached the agent: back to pending, for the next send.
            let agent_id = id.to_string();
            self.db
                .run(move |db| db.release_uploads(&agent_id, &names))
                .await
                .ok();
        }
        sent
    }

    /// Answer a prompt the agent is waiting on.
    ///
    /// Deliberately not gated on the permission mode. Every mode launches with
    /// the prompt tool attached (§5), and a mode that skips the *checks* can
    /// still put a request in the queue — `AskUserQuestion` is the model asking
    /// the operator a question, and the CLI routes it through the same channel
    /// whatever the mode. Refusing to answer on the strength of the mode left
    /// such an agent stuck in `AwaitingApproval` with no way out. What may not
    /// be answered is a request that is not outstanding, and the runner — which
    /// holds the pending map — is what says so.
    pub async fn decide(
        &self,
        id: &str,
        request_id: &str,
        decision: PermissionDecision,
        initiator: Initiator,
    ) -> Result<()> {
        self.require_agent(id).await?;
        self.command(
            id,
            AgentCommand::Decide {
                request_id: request_id.to_string(),
                decision,
                initiator,
            },
        )
        .await
    }

    pub async fn interrupt(&self, id: &str) -> Result<()> {
        self.command(id, AgentCommand::Interrupt).await
    }

    /// Change an agent's permission mode.
    ///
    /// Relaxing it is a security decision: it must be confirmed explicitly, and
    /// it is written into the agent's own event log with who asked for it, so a
    /// switch is visible in the transcript rather than silent.
    pub async fn set_permission_mode(
        &self,
        id: &str,
        mode: PermissionMode,
        confirmed: bool,
        initiator: Initiator,
    ) -> Result<()> {
        let record = self.require_agent(id).await?;
        let current = record.permission_mode;
        if mode == current {
            return Ok(());
        }
        if mode.relaxes(current) && !confirmed {
            bail!(
                "switching from `{current}` to `{mode}` gives the agent more freedom; \
                 confirm the change explicitly"
            );
        }
        let running = self.is_running(id).await;
        if running && mode.control_value().is_none() {
            // `--dangerously-skip-permissions` is a launch flag with no runtime
            // equivalent. Recording it while sending nothing would leave the
            // displayed mode diverging from the one in force, and every prompt
            // the child kept asking would then be refused.
            bail!(
                "`{mode}` can only be applied at launch: stop the agent and resume it in that mode"
            );
        }

        {
            let id = id.to_string();
            self.db
                .run(move |db| db.set_permission_mode(&id, mode))
                .await?;
        }
        let agent_id = id.to_string();
        let payload = json!({
            "type": "system",
            "subtype": "permission_mode_change",
            "from": current.as_str(),
            "to": mode.as_str(),
            // Only a credentialed client can reach this: the endpoint requires
            // the per-boot token or a paired device key, neither of which an
            // agent is given. Which of the two it was is recorded (§12).
            "initiator": initiator.label(),
            "relaxed": mode.relaxes(current),
        });
        let payload_for_db = payload.clone();
        if let Ok(seq) = self
            .db
            .run(move |db| db.append_event(&agent_id, EventKind::System, &payload_for_db))
            .await
        {
            self.broadcast(ServerMsg::Event {
                agent_id: id.to_string(),
                seq,
                ts: now_ms(),
                kind: EventKind::System.as_str().to_string(),
                payload,
            });
        }
        self.broadcast(ServerMsg::PermissionModeChanged {
            agent_id: id.to_string(),
            mode,
        });
        tracing::info!(
            agent = %id,
            %current,
            %mode,
            channel = initiator.channel(),
            peer = ?initiator.peer(),
            "operator changed the permission mode"
        );

        // A running agent is switched live; a stopped one picks it up on resume.
        self.command(id, AgentCommand::SetPermissionMode(mode))
            .await
            .ok();
        Ok(())
    }

    pub async fn stop(&self, id: &str) -> Result<()> {
        self.command(id, AgentCommand::Stop).await
    }

    pub async fn rename(&self, id: &str, name: &str) -> Result<AgentRecord> {
        let name = name.trim().to_string();
        if name.is_empty() {
            bail!("name cannot be empty");
        }
        let agent_id = id.to_string();
        let stored = name.clone();
        self.db
            .run(move |db| db.rename_agent(&agent_id, &stored))
            .await?;
        self.broadcast(ServerMsg::AgentRenamed {
            agent_id: id.to_string(),
            name,
        });
        self.require_agent(id).await
    }

    async fn command(&self, id: &str, cmd: AgentCommand) -> Result<()> {
        let runners = self.runners.read().await;
        let handle = runners
            .get(id)
            .ok_or_else(|| anyhow!("agent {id} is not running"))?;
        handle
            .tx
            .send(cmd)
            .map_err(|_| anyhow!("agent {id} is shutting down"))
    }

    async fn require_agent(&self, id: &str) -> Result<AgentRecord> {
        let agent_id = id.to_string();
        self.db
            .run(move |db| db.get_agent(&agent_id))
            .await?
            .ok_or_else(|| anyhow!("no such agent: {id}"))
    }

    // -- delete -------------------------------------------------------------

    /// Inspect what a delete would cost, without changing anything.
    pub async fn delete_preview(&self, id: &str) -> Result<git::SafetyReport> {
        let record = self.require_agent(id).await?;
        let mut report = safety_for(&record, None).await;
        report.uploads = self.uploads_note(id).await;
        Ok(report)
    }

    /// "N uploaded files (X MB) will be deleted", or nothing if there are none.
    ///
    /// Files the agent saved in its upload folder itself go too, so they are
    /// counted separately.
    async fn uploads_note(&self, id: &str) -> Option<String> {
        let agent_id = id.to_string();
        let rows = self
            .db
            .run(move |db| db.list_uploads(&agent_id, false))
            .await
            .ok()?;
        let count = rows.len() as u64;
        let bytes: u64 = rows.iter().map(|r| r.size).sum();
        let names: HashSet<String> = rows.into_iter().map(|r| r.name).collect();
        let dir = self.uploads_dir(id);
        let walked = tokio::task::spawn_blocking(move || uploads::other_files(&dir, &names))
            .await
            .unwrap_or_default();
        // A walk that could not finish gives lower bounds, and says so; one
        // that found nothing it could count says that, never "0".
        let at_least = if walked.complete { "" } else { "at least " };
        let other_bytes = walked.bytes;
        let others = walked.count;
        let unknown = !walked.complete && others == 0;
        let files = |n: u64| if n == 1 { "file" } else { "files" };
        let uploaded = format!(
            "{count} uploaded {} ({})",
            files(count),
            uploads::human_size(bytes)
        );
        let saved = if unknown {
            "other files the agent saved there (they could not be counted)".to_string()
        } else {
            format!(
                "{at_least}{others} other {} the agent saved there ({at_least}{})",
                files(others),
                uploads::human_size(other_bytes)
            )
        };
        let any_others = others > 0 || unknown;
        match (count, any_others) {
            (0, false) => None,
            (_, false) => Some(format!("{uploaded} will be deleted")),
            (0, true) if unknown => Some(
                "files the agent saved in its upload folder (they could not be counted) will \
                 be deleted"
                    .to_string(),
            ),
            (0, true) => Some(format!(
                "{at_least}{others} {} the agent saved in its upload folder ({at_least}{}) \
                 will be deleted",
                files(others),
                uploads::human_size(other_bytes)
            )),
            _ => Some(format!("{uploaded} and {saved} will be deleted")),
        }
    }

    /// The remote branch Delete would offer to remove: the agent's branch on
    /// its remote, if we created that branch and the remote is known to have
    /// it. Nothing contacts the remote.
    pub async fn delete_remote_preview(&self, id: &str) -> Result<Option<git::RemoteBranch>> {
        let record = self.require_agent(id).await?;
        Ok(remote_branch_for(&record).await)
    }

    /// Remove an agent, its events and (when safe, unless asked to keep it)
    /// its worktree.
    ///
    /// Never commits and never pushes work; the only push is the explicit
    /// deletion of the remote branch. Both branches survive by default.
    pub async fn delete(&self, id: &str, opts: DeleteOptions) -> Result<(), DeleteError> {
        let DeleteOptions {
            force,
            delete_branch,
            delete_remote_branch,
            delete_worktree,
        } = opts;
        let record = self
            .require_agent(id)
            .await
            .map_err(|e| DeleteError::Other(format!("{e:#}")))?;

        let has_worktree = record.uses_worktree && record.is_git;
        let keep_worktree = has_worktree && !delete_worktree;
        if keep_worktree && delete_branch && record.branch.is_some() {
            return Err(DeleteError::Other(format!(
                "The branch {} is checked out in the worktree, so it cannot be deleted while \
                 the worktree is kept.",
                record.branch.as_deref().unwrap_or_default()
            )));
        }

        if self.is_running(id).await {
            self.stop(id).await.ok();
            self.await_stop(id, Self::teardown_deadline()).await;
        }

        // Looked up before anything is deleted: the upstream is recorded on the
        // local branch, and goes with it.
        let remote = if delete_remote_branch {
            remote_branch_for(&record).await
        } else {
            None
        };

        // A kept worktree keeps its changes and its branch, so nothing is lost.
        // Otherwise, a commit is only safe on the remote branch if that branch
        // is staying — or the local branch is, and still holds it.
        let mut report = if keep_worktree {
            git::SafetyReport {
                safe: true,
                ..Default::default()
            }
        } else {
            let going = remote.as_ref().filter(|_| delete_branch);
            safety_for(&record, going).await
        };
        report.uploads = self.uploads_note(id).await;
        if !report.safe && !force {
            let message = report
                .blocker()
                .unwrap_or_else(|| "the worktree is not clean".to_string());
            return Err(DeleteError::Unsafe(Box::new(DeleteRefusal {
                report,
                message: format!(
                    "Refusing to delete: {message}. Nothing was committed or pushed — \
                     confirm to delete anyway."
                ),
            })));
        }

        if has_worktree && delete_worktree {
            let repo = PathBuf::from(&record.repo_path);
            let work = PathBuf::from(&record.work_path);
            let result =
                tokio::task::spawn_blocking(move || git::remove_worktree(&repo, &work, force))
                    .await
                    .map_err(|e| DeleteError::Other(e.to_string()))?;
            if let Err(err) = result {
                // git's own stderr is the useful part here — typically
                // "contains modified or untracked files" or a process still
                // holding the checkout — so it is passed through verbatim
                // rather than flattened into a generic failure.
                if !force {
                    return Err(DeleteError::Other(format!("{err:#}")));
                }
                tracing::warn!(?err, "forced delete continued past worktree removal");
                self.broadcast(ServerMsg::Notice {
                    agent_id: Some(record.id.clone()),
                    level: "warn".to_string(),
                    text: format!(
                        "The agent was deleted, but its worktree at {} could not be removed \
                         cleanly: {err:#}",
                        record.work_path
                    ),
                });
            }
        }

        // A branch we did not create is not ours to delete, whatever the
        // request or the force flag says — locally or on the remote.
        if (delete_branch || delete_remote_branch) && record.is_git && !record.branch_is_new {
            self.broadcast(ServerMsg::Notice {
                agent_id: None,
                level: "warn".to_string(),
                text: format!(
                    "Branch was kept: {} existed before this agent, so deleting the agent \
                     does not delete it.",
                    record.branch.as_deref().unwrap_or("the branch")
                ),
            });
        } else {
            // The remote first, while the local branch still names its upstream.
            if delete_remote_branch && let (true, Some(branch)) = (record.is_git, &record.branch) {
                self.delete_remote(&record.repo_path, branch, remote)
                    .await?;
            }
            if delete_branch && let (true, Some(branch)) = (record.is_git, record.branch.clone()) {
                self.delete_local_branch(&record.repo_path, branch, force)
                    .await?;
            }
        }

        let agent_id = record.id.clone();
        self.db
            .run(move |db| db.delete_agent(&agent_id))
            .await
            .map_err(|e| DeleteError::Other(format!("{e:#}")))?;
        // The uploads go with the agent, whatever kind it was. The rows went
        // with `delete_agent`; a folder that will not go is reported, not
        // fatal — the agent itself is already gone.
        let dir = self.uploads_dir(&record.id);
        let blobs = self.blobs_dir(&record.id);
        // The private copies first — the agent cannot write there, so nothing
        // it did can stop them going — and both are always tried.
        let wiped = match tokio::task::spawn_blocking(move || {
            let private = uploads::wipe_dir(&blobs);
            let agent = uploads::wipe_dir(&dir);
            match (private, agent) {
                (Ok(()), Ok(())) => Ok(()),
                (Err(err), Ok(())) | (Ok(()), Err(err)) => Err(err),
                (Err(private), Err(agent)) => Err(anyhow!("{private:#}; {agent:#}")),
            }
        })
        .await
        {
            Ok(result) => result,
            Err(err) => Err(anyhow!(err)),
        };
        if let Err(err) = wiped {
            tracing::warn!(?err, "could not remove the agent's uploads");
            self.broadcast(ServerMsg::Notice {
                agent_id: None,
                level: "warn".to_string(),
                text: format!(
                    "The agent was deleted, but its uploads could not be removed: {err:#}"
                ),
            });
        }
        // The spec the agent was spawned from goes with it. Re-confined to the
        // spec folder as configured now; anything that will not go is reported,
        // not fatal — the agent itself is already gone.
        if let Some(spec) = record.spec_file.clone() {
            let dir = self.config().await.spec_dir();
            let result = match dir {
                None => Err(anyhow!("no spec folder is configured")),
                Some(dir) => tokio::task::spawn_blocking(move || {
                    crate::specs::delete(&dir, Path::new(&spec))
                })
                .await
                .unwrap_or_else(|err| Err(anyhow!(err))),
            };
            if let Err(err) = result {
                tracing::warn!(?err, "could not delete the agent's spec file");
                self.broadcast(ServerMsg::Notice {
                    agent_id: None,
                    level: "warn".to_string(),
                    text: format!(
                        "The agent was deleted, but its spec file {} was not: {err:#}",
                        record.spec_file.as_deref().unwrap_or_default()
                    ),
                });
            }
        }
        self.broadcast(ServerMsg::AgentRemoved {
            agent_id: record.id.clone(),
        });
        Ok(())
    }

    /// Delete a branch on its remote. A failure is reported, not fatal.
    async fn delete_remote(
        &self,
        repo: &str,
        branch: &str,
        remote: Option<git::RemoteBranch>,
    ) -> Result<(), DeleteError> {
        let Some(target) = remote else {
            self.broadcast(ServerMsg::Notice {
                agent_id: None,
                level: "warn".to_string(),
                text: format!(
                    "No remote branch was deleted: {branch} has no known counterpart on a \
                     remote. Fetch first if it was pushed from elsewhere."
                ),
            });
            return Ok(());
        };
        let repo = PathBuf::from(repo);
        let shown = target.to_string();
        let result = tokio::task::spawn_blocking(move || git::delete_remote_branch(&repo, &target))
            .await
            .map_err(|e| DeleteError::Other(e.to_string()))?;
        if let Err(err) = result {
            tracing::warn!(?err, "could not delete the remote branch");
            self.broadcast(ServerMsg::Notice {
                agent_id: None,
                level: "warn".to_string(),
                text: format!("Remote branch {shown} was kept: {err:#}"),
            });
        }
        Ok(())
    }

    /// Delete a local branch. A failure is reported, not fatal.
    async fn delete_local_branch(
        &self,
        repo: &str,
        branch: String,
        force: bool,
    ) -> Result<(), DeleteError> {
        let repo = PathBuf::from(repo);
        let result = tokio::task::spawn_blocking(move || git::delete_branch(&repo, &branch, force))
            .await
            .map_err(|e| DeleteError::Other(e.to_string()))?;
        if let Err(err) = result {
            tracing::warn!(?err, "could not delete branch");
            self.broadcast(ServerMsg::Notice {
                agent_id: None,
                level: "warn".to_string(),
                text: format!("Branch was kept: {err:#}"),
            });
        }
        Ok(())
    }

    /// How long a caller may have to wait for an agent to finish dying: the
    /// child's own SIGTERM→SIGKILL grace, then the runner's teardown of any
    /// process groups its tool calls left running.
    pub fn teardown_deadline() -> Duration {
        STOP_GRACE * 2 + Duration::from_secs(1)
    }

    async fn await_stop(&self, id: &str, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        while self.is_running(id).await {
            if tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// SIGTERM every child, then wait out the grace period (§4).
    pub async fn shutdown(&self) {
        // Before anything is asked to stop: a tick that lands mid-teardown
        // resumes an agent whose child is already dying (§4).
        self.stop_auto_resume();
        let ids: Vec<String> = self.runners.read().await.keys().cloned().collect();
        for id in &ids {
            self.stop(id).await.ok();
        }
        // Wait for every runner to finish, not merely for the children to die:
        // a runner is still tearing down the process groups its tool calls left
        // running, and returning here would drop the runtime and cancel that.
        let deadline = tokio::time::Instant::now() + Self::teardown_deadline();
        loop {
            if self.running_count().await == 0 || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        if self.running_count().await > 0 {
            tracing::warn!("shutting down with agents still finishing their teardown");
        }
        self.db.run(|db| db.mark_all_stopped()).await.ok();
    }
}

/// Remove a runner's registry entry, but only if it is still that runner's.
///
/// An unconditional remove would let a doomed runner evict the handle of the
/// launch that replaced it, killing a healthy child.
async fn deregister(
    runners: &Arc<RwLock<HashMap<String, RunnerHandle>>>,
    id: &str,
    generation: u64,
) {
    let mut map = runners.write().await;
    if map.get(id).is_some_and(|h| h.generation == generation) {
        map.remove(id);
    }
}

/// Why a delete was refused.
#[derive(Debug)]
pub enum DeleteError {
    Unsafe(Box<DeleteRefusal>),
    Other(String),
}

impl std::fmt::Display for DeleteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeleteError::Unsafe(r) => f.write_str(&r.message),
            DeleteError::Other(msg) => f.write_str(msg),
        }
    }
}

/// The safety check, with every failure mode folded into an unsafe report.
///
/// A check that could not run must never read as "nothing would be lost".
/// A rootless agent (§6) and a plain folder land in the same arm: neither has a
/// branch, a worktree or a repository to ask, so there is nothing on disk that
/// Delete would take away.
///
/// `going` is a remote branch the delete will remove along with the local one:
/// commits only it holds count as lost.
async fn safety_for(record: &AgentRecord, going: Option<&git::RemoteBranch>) -> git::SafetyReport {
    if !record.is_git {
        return git::SafetyReport {
            safe: true,
            branch_empty_or_merged: true,
            ..Default::default()
        };
    }
    let work = PathBuf::from(&record.work_path);
    let repo = PathBuf::from(&record.repo_path);
    let branch = record.branch.clone();
    let base = record.base_ref.clone();
    let going = going.cloned();
    match tokio::task::spawn_blocking(move || {
        git::safety_report(
            &work,
            &repo,
            branch.as_deref(),
            base.as_deref(),
            going.as_ref(),
        )
    })
    .await
    {
        Ok(Ok(report)) => report,
        Ok(Err(err)) => git::SafetyReport::failed(format!("{err:#}")),
        Err(err) => git::SafetyReport::failed(err),
    }
}

/// The agent's branch on its remote, if the branch is ours to delete and the
/// repository has seen it there.
async fn remote_branch_for(record: &AgentRecord) -> Option<git::RemoteBranch> {
    if !record.is_git || !record.branch_is_new {
        return None;
    }
    let branch = record.branch.clone()?;
    let repo = PathBuf::from(&record.repo_path);
    tokio::task::spawn_blocking(move || git::remote_branch(&repo, &branch))
        .await
        .ok()
        .flatten()
}

/// The slugs of other agents whose worktree sits under `root`.
///
/// `git worktree add` puts every worktree at `<root>/.worktrees/<repo>/<slug>`
/// (§6), which is *inside* a root agent's own working directory. Pure, so the
/// notice can be asserted without a supervisor or a filesystem.
fn worktrees_under_root(root: &Path, agents: &[AgentRecord], spawning_id: &str) -> Vec<String> {
    agents
        .iter()
        .filter(|a| {
            a.uses_worktree && a.id != spawning_id && Path::new(&a.work_path).starts_with(root)
        })
        .map(|a| a.slug.clone())
        .collect()
}

/// How many neighbours to name before the message stops listing them.
const NAMED_NEIGHBOURS: usize = 3;

/// The notice a root spawn carries when it is not alone under its root.
///
/// `None` when there is nothing to warn about, so the caller neither builds a
/// string nor broadcasts one.
fn root_worktree_warning(root: &str, slugs: &[String]) -> Option<String> {
    if slugs.is_empty() {
        return None;
    }
    let named = slugs
        .iter()
        .take(NAMED_NEIGHBOURS)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    let rest = slugs.len().saturating_sub(NAMED_NEIGHBOURS);
    let more = if rest > 0 {
        format!(" and {rest} more")
    } else {
        String::new()
    };
    Some(format!(
        "{} other agent worktrees live under {root}/.worktrees ({named}{more}). This agent \
         starts above them, so it can read and write those checkouts while their own agents \
         are working in them, and nothing stops it.",
        slugs.len()
    ))
}

/// The workspace an agent will run in.
#[derive(Debug)]
struct Prepared {
    slug: String,
    branch: Option<String>,
    base_ref: Option<String>,
    work_path: PathBuf,
    is_git: bool,
    uses_worktree: bool,
    branch_is_new: bool,
    is_root: bool,
}

/// What the spawn was pointed at: one repository, or the folder they all sit in.
///
/// Derived from the resolved path rather than taken from the request — a client
/// that could nominate either shape for any directory could ask for worktree
/// work in a folder that is not a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpawnTarget {
    /// A directory under a configured root: the ordinary case.
    Repo,
    /// A configured root itself. The agent is tied to no repository, so no git
    /// work is done for it at all (§6).
    Root,
}

/// Blocking: allocate names and create the worktree or in-place branch.
fn prepare_workspace(
    repo_path: &Path,
    task_name: &str,
    prefix: &str,
    taken_slugs: &HashSet<String>,
    req: &SpawnRequest,
    target: SpawnTarget,
) -> Result<Prepared> {
    // A root is a container of repositories, not one of them. It gets the
    // rootless workspace whatever it happens to contain: running git in it
    // would either fail (a plain folder) or bind the agent to a repository the
    // operator did not pick (a root that is itself a checkout). Every git
    // option on the request is inert here, exactly as `no_branch` makes them
    // inert — each one asks for the work this mode declines to do.
    if target == SpawnTarget::Root {
        // The one git question a root spawn does ask, and it reads config files
        // only. A root that is itself a working tree can declare a
        // command-valued key we cannot disarm, and the agent's CLI runs git in
        // its cwd the moment it starts — so a root that declares one is refused
        // a spawn, exactly as a repository under it would be (§7). Without this
        // the guard is never built for a root and never fires.
        //
        // Only the declared commands, though: we run no git here ourselves, and
        // a config git will not open is one git will not honour for the child
        // either. See [`git::RepoGuard::check_declared_commands`].
        git::RepoGuard::read(repo_path).check_declared_commands(repo_path)?;
        let slug = git::unique_name(&git::slugify(task_name), |c| taken_slugs.contains(c));
        return Ok(Prepared {
            slug,
            branch: None,
            base_ref: None,
            work_path: repo_path.to_path_buf(),
            is_git: false,
            uses_worktree: false,
            branch_is_new: false,
            is_root: true,
        });
    }

    let is_git = git::is_git_repo(repo_path);
    if !is_git {
        // Non-git folders spawn normally, with no branch. Never `git init` (§6).
        let slug = git::unique_name(&git::slugify(task_name), |c| taken_slugs.contains(c));
        return Ok(Prepared {
            slug,
            branch: None,
            base_ref: None,
            work_path: repo_path.to_path_buf(),
            is_git: false,
            uses_worktree: false,
            branch_is_new: false,
            is_root: false,
        });
    }

    // "Leave git alone": the agent runs in the main checkout on the branch that
    // is already checked out. Nothing is created and nothing is switched, so
    // there is no worktree to remove at delete time and no branch that is ours
    // to delete — the current branch is recorded (so the safety check still
    // reports its unpushed work) but never as new.
    if req.no_branch {
        let slug = git::unique_name(&git::slugify(task_name), |c| taken_slugs.contains(c));
        return Ok(Prepared {
            slug,
            // None on a detached HEAD, which is a state to report rather than
            // to fix: this mode does not touch the checkout either way.
            branch: git::current_branch(repo_path),
            base_ref: None,
            work_path: repo_path.to_path_buf(),
            is_git: true,
            uses_worktree: false,
            branch_is_new: false,
            is_root: false,
        });
    }

    let existing: HashSet<String> = git::list_branches(repo_path).into_iter().collect();
    let reused = req
        .existing_branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty());

    // Reusing a branch and naming a base ref are contradictory: the branch
    // already has a head, and a start point would move it. The base is dropped
    // rather than silently applied, and stored as None so the delete-time
    // safety check reports the branch's whole unpushed history — none of which
    // this agent created.
    let (branch, base_ref, branch_is_new) = match reused {
        Some(name) => {
            // Membership, not just shape: a name that is not already a branch
            // must never reach git, or "reuse" would quietly create one.
            if !existing.contains(name) {
                bail!("`{name}` is not a branch of this repository");
            }
            (name.to_string(), None, false)
        }
        None => {
            let base = req
                .base_ref
                .clone()
                .filter(|b| !b.trim().is_empty())
                .or_else(|| git::current_branch(repo_path))
                .unwrap_or_else(|| "HEAD".to_string());
            // Refuse an option-shaped base ref before anything is created or
            // stored; it would otherwise be replayed by every later delete
            // preview.
            git::validate_ref(&base).with_context(|| format!("base ref `{base}`"))?;
            (String::new(), Some(base), true)
        }
    };

    // The slug names the agent and its worktree directory, so it is allocated
    // from the task name either way — only a *new* branch takes its name from it.
    let (slug, branch) = if branch_is_new {
        git::allocate_names(task_name, prefix, taken_slugs, &existing)
    } else {
        let slug = git::unique_name(&git::slugify(task_name), |c| taken_slugs.contains(c));
        (slug, branch)
    };

    if req.in_place {
        if branch_is_new {
            git::create_branch_in_place(repo_path, &branch, base_ref.as_deref())?;
        } else {
            git::checkout_existing_branch(repo_path, &branch)?;
        }
        return Ok(Prepared {
            slug,
            branch: Some(branch),
            base_ref,
            work_path: repo_path.to_path_buf(),
            is_git: true,
            uses_worktree: false,
            branch_is_new,
            is_root: false,
        });
    }

    let root = repo_path
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| anyhow!("repository has no parent directory"))?;
    let repo_name = repo_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "repo".to_string());
    let work_path = git::worktree_path(&root, &repo_name, &slug);
    if branch_is_new {
        git::add_worktree(repo_path, &work_path, &branch, base_ref.as_deref())?;
    } else {
        git::add_worktree_on_branch(repo_path, &work_path, &branch)?;
    }

    Ok(Prepared {
        slug,
        branch: Some(branch),
        base_ref,
        work_path,
        is_git: true,
        uses_worktree: true,
        branch_is_new,
        is_root: false,
    })
}

// ---------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------

struct Runner {
    id: String,
    db: Db,
    bus: broadcast::Sender<ServerMsg>,
    /// Every live agent's pid, so a sweep never adopts a sibling's group.
    agent_pids: Arc<RwLock<HashSet<i32>>>,
    child: ChildHandle,
    msgs: mpsc::UnboundedReceiver<ProcessMsg>,
    cmd_rx: mpsc::UnboundedReceiver<AgentCommand>,
    /// Set once the command channel is closed. A closed `UnboundedReceiver`
    /// returns `None` immediately and forever, so it must stop being polled or
    /// the select loop spins.
    cmd_closed: bool,
    /// The status as published: [`Runner::base_status`] corrected by whether
    /// a prompt is outstanding.
    status: Status,
    /// The status the transitions alone have produced, never
    /// `AwaitingApproval`. Kept apart so that clearing the last prompt returns
    /// to what lies beneath it — `Idle` after a turn that ended under the
    /// prompt, `RateLimited` after a limit — rather than to a guess.
    base_status: Status,
    /// [`Runner::base_status`], shared with the [`RunnerHandle`] for the
    /// auto-resume census.
    shared_base: Arc<RwLock<Status>>,
    /// The live sub-label naming the current tool (§4). Held here so an
    /// unrelated status transition does not wipe it.
    status_detail: Option<String>,
    cost_usd: f64,
    pending: HashMap<String, PermissionRequest>,
    next_request_id: u64,
    /// Control requests we have sent and not yet seen answered. A response for
    /// anything else is not ours to act on.
    outstanding: HashSet<String>,
    /// The id of the `initialize` handshake sent at launch, until it is
    /// answered. Answering it is what moves the agent out of `Starting`.
    init_request_id: Option<String>,
    commands: Arc<RwLock<Vec<SlashCommand>>>,
    /// The subagent list, as last reported by the dispatcher. Shared with the
    /// [`RunnerHandle`] so a page loaded mid-run gets it too.
    subagents: Arc<RwLock<Vec<Subagent>>>,
    stop_requested: bool,
    last_stderr: Option<String>,
    /// Process groups started by this agent's tool calls, accumulated as the
    /// session runs. Shared with the refresher tasks. `claude` puts each Bash
    /// tool call in a new group, and by the time the CLI is gone its
    /// descendants have reparented to init — so the list has to be built while
    /// the agent is alive, not looked up when it dies.
    sweep: Arc<RwLock<Sweep>>,
    /// When the sweep was last refreshed, so activity can keep the ownership
    /// proof fresh without a `ps` per event.
    last_refresh: std::time::Instant,
    /// The `read_ms` of the newest process table this agent's sweeps have used.
    /// A sweep that is meant to discover a group refuses to be handed that same
    /// table again (`process::shared_process_table_after`). Shared with the
    /// refresher tasks.
    seen_table_ms: Arc<std::sync::atomic::AtomicI64>,
    /// How long a process group gets between SIGTERM and SIGKILL. A field so
    /// tests can drive the escalation without waiting out the real grace.
    grace: Duration,
    /// Messages we wrote to stdin and already persisted. The CLI echoes user
    /// lines back on stdout; without this the transcript shows them twice.
    recently_sent: std::collections::VecDeque<String>,
    /// The supervisor's rate-limit snapshot, written through on every
    /// `rate_limit_event` this agent's CLI reports.
    rate_limit: Arc<RwLock<Option<(i64, RateLimitInfo)>>>,
}

impl Runner {
    async fn run(mut self) {
        loop {
            let listening = !self.cmd_closed;
            tokio::select! {
                msg = self.msgs.recv() => match msg {
                    Some(ProcessMsg::Action(action)) => self.on_action(action).await,
                    Some(ProcessMsg::Exited(info)) => {
                        self.on_exit(info).await;
                        break;
                    }
                    None => {
                        self.on_exit(ExitInfo { code: None, signal: None, requested: self.stop_requested }).await;
                        break;
                    }
                },
                cmd = self.cmd_rx.recv(), if listening => match cmd {
                    Some(cmd) => self.on_command(cmd).await,
                    // Every sender is gone; the supervisor is going away. Ask
                    // the child to stop once, then stop polling this channel —
                    // it would return `None` forever — and drain `msgs` until
                    // the exit arrives.
                    None => {
                        self.cmd_closed = true;
                        self.stop_requested = true;
                        let known = self.sweep_snapshot().await;
                        let forbidden = self.forbidden_groups().await;
                        self.child.stop(STOP_GRACE, known, forbidden);
                    }
                },
            }
        }
        self.drop_unsent().await;
    }

    /// The child is gone; anything still queued for it never will be sent.
    ///
    /// Closing the channel first makes every later `command` fail, so a send
    /// that loses this race is refused (and releases its own claim) rather
    /// than queued into nothing. A send that was already queued had claimed
    /// its uploads: they go back to pending, and an error notice tells the
    /// page, which puts the chips back.
    async fn drop_unsent(&mut self) {
        self.cmd_rx.close();
        let mut dropped = 0;
        let mut names: Vec<String> = Vec::new();
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            if let AgentCommand::Send { attachments, .. } = cmd {
                dropped += 1;
                names.extend(attachments.into_iter().map(|a| a.name));
            }
        }
        if dropped == 0 {
            return;
        }
        if !names.is_empty() {
            let id = self.id.clone();
            if let Err(err) = self.db.run(move |db| db.release_uploads(&id, &names)).await {
                tracing::warn!(agent = %self.id, ?err, "could not release unsent uploads");
            }
        }
        self.emit(ServerMsg::Notice {
            agent_id: Some(self.id.clone()),
            level: "error".to_string(),
            text: format!(
                "{dropped} message(s) were not delivered: the agent exited first. \
                 Any attached files are back in the composer."
            ),
        });
    }

    fn emit(&self, msg: ServerMsg) {
        let _ = self.bus.send(msg);
    }

    async fn persist(&self, kind: EventKind, payload: Value) {
        let id = self.id.clone();
        let payload_for_db = payload.clone();
        match self
            .db
            .run(move |db| db.append_event(&id, kind, &payload_for_db))
            .await
        {
            Ok(seq) => self.emit(ServerMsg::Event {
                agent_id: self.id.clone(),
                seq,
                ts: now_ms(),
                kind: kind.as_str().to_string(),
                payload,
            }),
            Err(err) => tracing::error!(?err, agent = %self.id, "failed to persist event"),
        }
    }

    async fn set_status(&mut self, transition: Transition) {
        let Some(applied) = self.base_status.apply(transition) else {
            tracing::debug!(agent = %self.id, ?transition, status = %self.base_status, "ignored transition");
            return;
        };
        // The approval transitions say nothing about the status underneath:
        // whether a prompt is out is the pending map's to say, below. Applied
        // to the base they would leave it at `AwaitingApproval`, and clearing
        // the last prompt could then only guess at what lies beneath.
        if !matches!(
            transition,
            Transition::PermissionRequested | Transition::PermissionResolved
        ) {
            self.base_status = applied;
            *self.shared_base.write().await = applied;
        }
        // Whatever the transitions say, a prompt still outstanding means the
        // agent is awaiting approval and none means it is not (§5).
        let next = self.base_status.with_approvals(!self.pending.is_empty());
        if transition == Transition::Spawned {
            self.status_detail = None;
            self.status = next;
            self.publish_status().await;
            return;
        }
        // A transition that lands where it already was is not news. Several
        // arrive per turn — every line the CLI produces reasserts that the
        // agent is working — and each one would otherwise cost a write and a
        // broadcast to tell every browser what it already shows.
        if next == self.status {
            return;
        }
        self.status = next;
        self.publish_status().await;
    }

    /// Set the `Working` sub-label. `None` clears it — which only the end of a
    /// turn does.
    async fn set_detail(&mut self, detail: Option<String>) {
        self.status_detail = detail.clone();
        let id = self.id.clone();
        self.db
            .run(move |db| db.set_status_detail(&id, detail.as_deref()))
            .await
            .ok();
        self.emit(ServerMsg::Status {
            agent_id: self.id.clone(),
            status: self.status,
            status_detail: self.status_detail.clone(),
            exit_code: None,
            last_stderr: self.last_stderr.clone(),
            cost_usd: self.cost_usd,
            subagents: self.subagents.read().await.clone(),
        });
    }

    /// Bring the status back in line with the prompts actually held, after the
    /// pending map changed by some route other than a transition — a prompt
    /// arriving, answered or withdrawn.
    async fn sync_approvals(&mut self) {
        let next = self.base_status.with_approvals(!self.pending.is_empty());
        if next == self.status {
            return;
        }
        self.status = next;
        self.publish_status().await;
    }

    /// Store the dispatcher's subagent list and tell every page.
    async fn set_subagents(&mut self, subagents: Vec<Subagent>) {
        *self.subagents.write().await = subagents;
        self.emit(ServerMsg::Status {
            agent_id: self.id.clone(),
            status: self.status,
            status_detail: self.status_detail.clone(),
            exit_code: None,
            last_stderr: self.last_stderr.clone(),
            cost_usd: self.cost_usd,
            subagents: self.subagents.read().await.clone(),
        });
    }

    /// Write and announce the current status, carrying the sub-label with it.
    async fn publish_status(&self) {
        let id = self.id.clone();
        let status = self.status;
        let stderr = self.last_stderr.clone();
        let detail = self.status_detail.clone();
        let detail_for_db = detail.clone();
        let stderr_for_db = stderr.clone();
        self.db
            .run(move |db| {
                db.set_status(
                    &id,
                    status,
                    detail_for_db.as_deref(),
                    None,
                    stderr_for_db.as_deref(),
                )
            })
            .await
            .ok();
        self.emit(ServerMsg::Status {
            agent_id: self.id.clone(),
            status: self.status,
            status_detail: detail,
            exit_code: None,
            last_stderr: stderr,
            cost_usd: self.cost_usd,
            subagents: self.subagents.read().await.clone(),
        });
    }

    /// Read the accumulated sweep.
    async fn sweep_snapshot(&self) -> Sweep {
        self.sweep.read().await.clone()
    }

    /// Process groups no sweep may ever adopt: every other live agent's.
    async fn forbidden_groups(&self) -> Vec<i32> {
        self.agent_pids.read().await.iter().copied().collect()
    }

    /// Run a snapshot cycle and fold the result into what we already know.
    ///
    /// Scheduled off the runner loop so a table read never delays event
    /// handling. The read itself goes through the process-wide shared snapshot
    /// (`process::shared_process_table`), so the samples that follow a tool
    /// call — and the bursts of several agents arriving at once — cost one `ps`
    /// between them rather than one each (DESIGN.md §4).
    ///
    /// `establishing` marks a sweep that can discover a group we do not yet
    /// know about — one that will read a table no earlier sweep has seen. The
    /// rest re-prove what we already hold, and are skipped when we hold
    /// nothing: the same gate `refresh_on_activity` applies, moved inside the
    /// spawned task so it is judged when the sweep runs rather than when it is
    /// scheduled.
    fn refresh_sweep(&self, delay: Duration, establishing: bool) {
        let pid = self.child.pid as i32;
        if pid <= 0 {
            return;
        }
        let shared = self.sweep.clone();
        let siblings = self.agent_pids.clone();
        let seen = self.seen_table_ms.clone();
        tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            // Held across the cycle so two refreshes cannot interleave and undo
            // each other's pruning.
            let forbidden: Vec<i32> = siblings.read().await.iter().copied().collect();
            let mut guard = shared.write().await;
            if !establishing && guard.is_empty() {
                return;
            }
            let known = guard.clone();
            if let Ok(updated) = tokio::task::spawn_blocking(move || {
                process::refresh_sweep(known, pid, &forbidden, &seen, establishing)
            })
            .await
            {
                *guard = updated;
            }
        });
    }

    /// SIGTERM, grace, SIGKILL for the process groups this agent's tool calls
    /// started. Returns the groups it acted on, for the exit record.
    ///
    /// This runs on **every** exit path — an operator Stop, a crash, a budget
    /// exhaustion, a non-zero exit — and it is awaited, so `run()` does not
    /// return (and the agent is not deregistered) until the escalation has had
    /// its chance. Shutdown waits on exactly that.
    async fn tear_down_groups(&mut self) -> Vec<i32> {
        let sweep = self.sweep_snapshot().await;
        if sweep.is_empty() {
            return Vec::new();
        }
        let probe = sweep.clone();
        let alive = tokio::task::spawn_blocking(move || process::surviving_groups(&probe))
            .await
            .unwrap_or_default();
        tracing::debug!(
            agent = %self.id,
            known = ?sweep.group_ids(),
            ?alive,
            "tearing down tool-call process groups"
        );
        if alive.is_empty() {
            return Vec::new();
        }

        tracing::info!(agent = %self.id, groups = ?alive, "terminating process groups left by tool calls");
        self.child
            .signal_groups(&alive, nix::sys::signal::Signal::SIGTERM);

        // Poll rather than sleeping out the whole grace: a group that dies on
        // SIGTERM — nearly all of them — should not hold the agent open, and
        // hold the operator's Resume with it, for five seconds.
        let poll = Duration::from_millis(250).min(self.grace);
        let deadline = tokio::time::Instant::now() + self.grace;
        loop {
            tokio::time::sleep(poll).await;
            let probe = sweep.clone();
            let left = tokio::task::spawn_blocking(move || process::surviving_groups(&probe))
                .await
                .unwrap_or_default();
            if left.is_empty() {
                return alive;
            }
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(agent = %self.id, groups = ?left, "process groups ignored SIGTERM; sending SIGKILL");
                self.child
                    .signal_groups(&left, nix::sys::signal::Signal::SIGKILL);
                return alive;
            }
        }
    }

    /// Keep the ownership proof fresh while the agent is doing anything.
    ///
    /// A group is only provably ours while something in it predates our last
    /// proof, so a long-lived process that forks workers and then loses its
    /// parent stays reachable only if the proof keeps moving. Throttled, and
    /// skipped entirely until there is something to keep proof of.
    fn refresh_on_activity(&mut self) {
        const EVERY: Duration = Duration::from_secs(2);
        if self.last_refresh.elapsed() < EVERY {
            return;
        }
        let tracking = self
            .sweep
            .try_read()
            .map(|sweep| !sweep.is_empty())
            .unwrap_or(false);
        if !tracking {
            return;
        }
        self.last_refresh = std::time::Instant::now();
        self.refresh_sweep(Duration::ZERO, false);
    }

    async fn on_action(&mut self, action: Action) {
        match action {
            Action::Persist { kind, payload } => {
                if kind == EventKind::User && self.is_echo(&payload) {
                    return;
                }
                self.refresh_on_activity();
                match kind {
                    // A tool call is starting. Sample a few times over the
                    // first quarter-second: what matters is catching a child
                    // that is still running later.
                    //
                    // Which of these can *discover* a group decides which are
                    // gated, and the answer falls out of the snapshot TTL. The
                    // samples at 8/20/45/90ms land inside the TTL of the one at
                    // 0ms, so they read the identical table and structurally
                    // cannot see anything new — they are pure re-proof, and are
                    // skipped when there is nothing to keep proof of.
                    //
                    // The last one is the sample that catches a long-running
                    // *foreground* tool call on an agent tracking nothing — the
                    // case with no `tool_result` to fall back on — so it is
                    // never gated. It also carries a watermark, because "the
                    // TTL will have expired by 250ms" is not a guarantee: the
                    // TTL runs from the moment a read *completes*, so under
                    // load this sample can land back inside it and re-read the
                    // table the sample at 0ms took.
                    //
                    // None of them are a fix for a job backgrounded with `&` —
                    // measured against the real CLI those reparent to pid 1
                    // before the first sample can run and are not swept.
                    EventKind::ToolUse => {
                        self.refresh_sweep(Duration::ZERO, true);
                        for ms in [8, 20, 45, 90] {
                            self.refresh_sweep(Duration::from_millis(ms), false);
                        }
                        self.refresh_sweep(Duration::from_millis(250), true);
                    }
                    // A tool call returned, or the turn ended. Anything still
                    // running under the CLI now — a dev server, a build — is
                    // exactly what has to be caught, and is what the teardown
                    // reliably reaches. This is where a group is actually
                    // established, so it is never gated.
                    EventKind::ToolResult | EventKind::Result => {
                        self.refresh_sweep(Duration::ZERO, true)
                    }
                    _ => {}
                }
                if kind == EventKind::Stderr {
                    self.last_stderr = payload
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                self.persist(kind, payload).await;
            }
            Action::Partial(payload) => self.emit(ServerMsg::Partial {
                agent_id: self.id.clone(),
                payload,
            }),
            Action::Transition(t) => self.set_status(t).await,
            Action::StatusDetail(detail) => self.set_detail(detail).await,
            Action::Cost(cost) => {
                self.cost_usd = cost;
                let id = self.id.clone();
                self.db.run(move |db| db.set_cost(&id, cost)).await.ok();
            }
            Action::Permission(request) => {
                if self.pending.contains_key(&request.request_id) {
                    // Request ids are the child's to choose. Overwriting a live
                    // entry would let a second prompt inherit the operator's
                    // answer to the first.
                    tracing::warn!(
                        agent = %self.id,
                        request_id = %request.request_id,
                        "ignored a permission request reusing a pending id"
                    );
                    self.emit(ServerMsg::Notice {
                        agent_id: Some(self.id.clone()),
                        level: "warn".to_string(),
                        text: format!(
                            "The agent asked twice with the same request id ({}); the second was ignored.",
                            request.request_id
                        ),
                    });
                    return;
                }
                self.pending
                    .insert(request.request_id.clone(), (*request).clone());
                self.emit(ServerMsg::PermissionRequest {
                    agent_id: self.id.clone(),
                    request: *request,
                });
                self.sync_approvals().await;
            }
            Action::CancelPermission(request_id) => self.withdraw(&request_id).await,
            Action::Subagents(subagents) => self.set_subagents(subagents).await,
            Action::ControlResponse {
                request_id,
                payload,
                is_error,
            } => {
                if !self.outstanding.remove(&request_id) {
                    tracing::warn!(
                        agent = %self.id,
                        %request_id,
                        "ignored a control response to a request we never sent"
                    );
                    return;
                }
                if is_error {
                    tracing::warn!(agent = %self.id, %request_id, ?payload, "control request failed");
                }
                if payload.get("still_queued").is_some() {
                    self.emit(ServerMsg::Queued {
                        agent_id: self.id.clone(),
                        still_queued: payload["still_queued"].clone(),
                    });
                }
                // The child answering our handshake is the only readiness
                // signal a launch is guaranteed to get: `system/init` is
                // emitted at the *start of a turn*, not at process start, so an
                // agent launched with no first message -- every resume -- would
                // otherwise sit at `Starting` until someone typed something.
                // An error reply still proves it is reading stdin and writing
                // stdout, which is all `Idle` claims.
                if self.init_request_id.as_deref() == Some(request_id.as_str()) {
                    self.init_request_id = None;
                    self.set_status(Transition::Initialized).await;
                }
            }
            Action::Commands {
                request_id,
                commands,
            } => {
                // Only a list answering a request of ours: an unsolicited one
                // would drive the operator's slash-command autocomplete.
                if !request_id.is_some_and(|id| self.outstanding.contains(&id)) {
                    tracing::warn!(agent = %self.id, "ignored an unsolicited command list");
                    return;
                }
                *self.commands.write().await = commands.clone();
                self.emit(ServerMsg::Commands {
                    agent_id: self.id.clone(),
                    commands,
                });
            }
            Action::SessionId(_) => {}
            Action::RateLimit(info) => {
                // Last writer wins: every agent's CLI reports the same account.
                let captured_at = now_ms();
                *self.rate_limit.write().await = Some((captured_at, (*info).clone()));
                // Written through so it survives a restart. One small upsert
                // per API request, against an events table that takes several
                // rows in the same span.
                if let Ok(value) = serde_json::to_value(&*info) {
                    self.db
                        .run(move |db| db.set_rate_limit(&value, captured_at))
                        .await
                        .ok();
                }
                self.emit(ServerMsg::RateLimit { info });
            }
            Action::Notice { level, text } => {
                tracing::info!(agent = %self.id, %level, %text, "agent notice");
                self.emit(ServerMsg::Notice {
                    agent_id: Some(self.id.clone()),
                    level,
                    text,
                });
            }
            Action::Unrecognised { kind, reason } => {
                tracing::warn!(agent = %self.id, %kind, %reason, "unrecognised protocol event");
                self.emit(ServerMsg::Notice {
                    agent_id: Some(self.id.clone()),
                    level: "warn".to_string(),
                    text: format!("Unrecognised protocol event `{kind}`: {reason}"),
                });
            }
        }
    }

    async fn on_command(&mut self, cmd: AgentCommand) {
        match cmd {
            AgentCommand::Send { text, attachments } => {
                self.send_user_message(&text, &attachments).await
            }
            AgentCommand::Decide {
                request_id,
                decision,
                initiator,
            } => self.decide(&request_id, decision, &initiator).await,
            AgentCommand::Interrupt => {
                self.send_control(protocol::interrupt_request);
            }
            AgentCommand::SetPermissionMode(mode) => {
                if let Some(value) = mode.control_value() {
                    let id = self.take_request_id();
                    let request = protocol::set_permission_mode_request(&id, value);
                    self.write(request);
                }
            }
            AgentCommand::Stop => {
                self.stop_requested = true;
                let known = self.sweep_snapshot().await;
                let forbidden = self.forbidden_groups().await;
                self.child.stop(STOP_GRACE, known, forbidden);
            }
        }
    }

    /// Is this `user` line the CLI repeating something we just sent?
    fn is_echo(&mut self, payload: &Value) -> bool {
        let Ok(msg) = serde_json::from_value::<protocol::MessageLine>(payload.clone()) else {
            return false;
        };
        let text = msg.text();
        if text.is_empty() {
            return false;
        }
        if let Some(pos) = self.recently_sent.iter().position(|t| *t == text) {
            self.recently_sent.remove(pos);
            return true;
        }
        false
    }

    /// Send a message to the CLI and record it.
    ///
    /// The CLI gets the text with the attachment trailer; the event log gets
    /// what was typed plus the attachments as data, so the transcript shows
    /// the message as written with download chips under it. The echo check
    /// compares against what the CLI actually received.
    async fn send_user_message(&mut self, text: &str, attachments: &[Attachment]) {
        let sent = uploads::with_trailer(text, attachments);
        self.recently_sent.push_back(sent.clone());
        if self.recently_sent.len() > 32 {
            self.recently_sent.pop_front();
        }
        self.write(protocol::user_message(&sent));
        let mut payload = json!({"type": "user", "message": {"role": "user", "content": text}});
        if !attachments.is_empty() {
            payload["attachments"] = json!(attachments);
        }
        self.persist(EventKind::User, payload).await;
        self.set_status(Transition::TurnStarted).await;
    }

    async fn decide(
        &mut self,
        request_id: &str,
        decision: PermissionDecision,
        initiator: &Initiator,
    ) {
        // Only a prompt that is actually outstanding may be answered: an
        // `allow` for anything else is a decision nobody asked for.
        let Some(request) = self.pending.remove(request_id) else {
            tracing::warn!(agent = %self.id, %request_id, "refused a decision for an unknown request");
            self.emit(ServerMsg::Notice {
                agent_id: Some(self.id.clone()),
                level: "warn".to_string(),
                text: "That approval is no longer outstanding — it was already answered, or \
                       belonged to a process that has since exited."
                    .to_string(),
            });
            return;
        };

        let requested_input = request.input.clone();
        let sent_input = match &decision {
            PermissionDecision::Allow { updated_input } => updated_input
                .clone()
                .unwrap_or_else(|| requested_input.clone()),
            PermissionDecision::Deny { .. } => Value::Null,
        };
        let modified =
            matches!(decision, PermissionDecision::Allow { .. }) && sent_input != requested_input;

        self.write(protocol::permission_response(
            request_id,
            &decision,
            &requested_input,
        ));
        // The log records what was actually approved, not merely that something
        // was: `updated_input` replaces the tool input outright, and a decision
        // that only said "allow" would misstate what ran.
        self.persist(
            EventKind::PermissionDecision,
            json!({
                "request_id": request_id,
                "behavior": decision.behavior(),
                "tool_name": request.tool_name,
                "input": sent_input,
                "input_modified": modified,
                // Which client answered. With two credential paths this is the
                // only visibility into which devices are acting (§12).
                "initiator": initiator.label(),
            }),
        )
        .await;
        self.emit(ServerMsg::PermissionResolved {
            agent_id: self.id.clone(),
            request_id: request_id.to_string(),
            behavior: decision.behavior().to_string(),
        });
        self.set_status(Transition::PermissionResolved).await;
    }

    /// The CLI withdrew a prompt (`control_cancel_request`): its tool call was
    /// aborted, or something else answered it first. Nobody can answer it
    /// now, so it leaves the queue the way an answered one does — logged, and
    /// announced to every page — and the status stops claiming the agent is
    /// waiting on it.
    async fn withdraw(&mut self, request_id: &str) {
        // The CLI cancels its other control requests the same way; only a
        // prompt we are holding is ours to close.
        let Some(request) = self.pending.remove(request_id) else {
            return;
        };
        self.persist(
            EventKind::PermissionDecision,
            json!({
                "request_id": request_id,
                "behavior": "withdrawn",
                "tool_name": request.tool_name,
            }),
        )
        .await;
        self.emit(ServerMsg::PermissionResolved {
            agent_id: self.id.clone(),
            request_id: request_id.to_string(),
            behavior: "withdrawn".to_string(),
        });
        self.sync_approvals().await;
    }

    fn take_request_id(&mut self) -> String {
        let id = format!("req_{}", self.next_request_id);
        self.next_request_id += 1;
        self.outstanding.insert(id.clone());
        // A misbehaving child could otherwise make this grow without bound.
        if self.outstanding.len() > 256 {
            self.outstanding.clear();
            self.outstanding.insert(id.clone());
        }
        id
    }

    fn send_control(&mut self, build: fn(&str) -> Value) -> String {
        let id = self.take_request_id();
        let value = build(&id);
        self.write(value);
        id
    }

    fn write(&self, value: Value) {
        if let Err(err) = self.child.send(value) {
            tracing::warn!(?err, agent = %self.id, "could not write to child");
        }
    }

    async fn on_exit(&mut self, info: ExitInfo) {
        let requested = info.requested || self.stop_requested;
        let (transition, fallback) = if requested {
            (Transition::Exited, Status::Stopped)
        } else {
            (Transition::Errored, Status::Failed)
        };
        let status = self.base_status.apply(transition).unwrap_or(fallback);
        self.base_status = status;
        *self.shared_base.write().await = status;
        self.status = status;
        let code = info.code.map(i64::from);
        let stderr = self.last_stderr.clone();
        let detail = info
            .signal
            .map(|s| format!("terminated by signal {s}"))
            .or_else(|| info.code.map(|c| format!("exited with code {c}")));
        self.status_detail = detail.clone();

        // Its subagents ran inside it and are gone with it.
        self.subagents.write().await.clear();

        // Whatever this process was still asking permission for can never be
        // answered now: close it out so the next launch starts clean (§5).
        let outstanding: Vec<String> = self.pending.keys().cloned().collect();
        for request_id in outstanding {
            let tool = self
                .pending
                .remove(&request_id)
                .map(|r| r.tool_name)
                .unwrap_or_default();
            self.persist(
                EventKind::PermissionDecision,
                json!({
                    "request_id": request_id,
                    "behavior": "expired",
                    "tool_name": tool,
                }),
            )
            .await;
            self.emit(ServerMsg::PermissionResolved {
                agent_id: self.id.clone(),
                request_id,
                behavior: "expired".to_string(),
            });
        }

        let id = self.id.clone();
        let detail_for_db = detail.clone();
        let stderr_for_db = stderr.clone();
        self.db
            .run(move |db| {
                db.set_status(
                    &id,
                    status,
                    detail_for_db.as_deref(),
                    code,
                    stderr_for_db.as_deref(),
                )
            })
            .await
            .ok();

        // Whatever the agent's tool calls left running is torn down here, not
        // in the Stop path: a crash, a budget exhaustion or a non-zero exit
        // leaks the same process groups as an ignored Stop would.
        let swept = self.tear_down_groups().await;

        self.persist(
            EventKind::System,
            json!({
                "type": "system",
                "subtype": "process_exit",
                "code": info.code,
                "signal": info.signal,
                "requested": requested,
                "swept_groups": swept,
            }),
        )
        .await;

        self.emit(ServerMsg::Status {
            agent_id: self.id.clone(),
            status,
            status_detail: detail,
            exit_code: code,
            last_stderr: stderr,
            cost_usd: self.cost_usd,
            subagents: Vec::new(),
        });
        // No auto-restart: an unexpected exit waits for a human (§4).
        if !requested {
            tracing::warn!(agent = %self.id, ?info, "agent exited unexpectedly");
        }
    }
}

/// The launch argument list for `record` under `cfg`.
///
/// Split out of [`Supervisor::launch`] so the config-to-command-line wiring can
/// be asserted without spawning anything — the process itself is [`process`]'s
/// business, and the argv's shape is [`LaunchArgs::to_argv`]'s.
fn launch_args(
    record: &AgentRecord,
    cfg: &Config,
    resume: bool,
    uploads: Option<&Path>,
) -> LaunchArgs {
    // Read-only access to the upload folder, as an allow rule rather than
    // `--add-dir` (see `launch`). Appended to whatever else is allowed.
    let mut allowed_tools = Vec::new();
    if let Some(dir) = uploads {
        match uploads::read_rule(dir) {
            Some(rule) => allowed_tools.push(rule),
            None => tracing::warn!(
                dir = %dir.display(),
                "the upload folder's path cannot be written as a permission rule; \
                 reading attachments will ask for approval"
            ),
        }
    }
    LaunchArgs {
        session_id: record.id.clone(),
        resume,
        permission_mode: record.permission_mode,
        // Resolved here, not at spawn: the record keeps the name typed, and an
        // alias moved to a new version in config applies on the next resume.
        model: record.model.as_deref().map(|m| cfg.resolve_model(m)),
        effort: record.effort.clone(),
        max_budget_usd: record.max_budget_usd,
        add_dirs: record.add_dirs.clone(),
        allowed_tools,
        // Read from the config at launch rather than stored on the agent: the
        // toggle is a property of this machine's deployment, so an agent
        // resumed after it is turned off comes back without it — and one
        // resumed after it is turned on picks it up. The slug is already
        // `[a-z0-9_]{1,40}`, so it needs no laundering before the command line.
        remote_control: cfg.remote_control.then(|| record.slug.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::process::ChildHandle;
    use crate::db::now_ms;
    use tokio::sync::broadcast::Receiver;

    fn agent_record(id: &str, work_path: &Path) -> AgentRecord {
        AgentRecord {
            id: id.to_string(),
            name: "Test agent".to_string(),
            slug: format!("slug_{id}"),
            repo_path: work_path.to_string_lossy().to_string(),
            work_path: work_path.to_string_lossy().to_string(),
            is_git: false,
            branch: None,
            base_ref: None,
            uses_worktree: false,
            branch_is_new: true,
            is_root: false,
            permission_mode: PermissionMode::Ask,
            model: None,
            effort: None,
            max_budget_usd: None,
            add_dirs: Vec::new(),
            spec_file: None,
            status: Status::Stopped,
            status_detail: None,
            exit_code: None,
            last_stderr: None,
            cost_usd: 0.0,
            created_at: now_ms(),
            last_active_at: now_ms(),
        }
    }

    /// A runner wired to a child that does not exist, so the supervision logic
    /// can be driven directly from synthetic process messages.
    struct Harness {
        db: Db,
        id: String,
        /// The runner's accumulated sweep, so a test can watch what the
        /// snapshot cycles actually recorded.
        sweep: Arc<RwLock<Sweep>>,
        msgs: mpsc::UnboundedSender<ProcessMsg>,
        cmds: Option<mpsc::UnboundedSender<AgentCommand>>,
        events: Receiver<ServerMsg>,
        /// The runner's subagent list, as a view would read it.
        subagents: Arc<RwLock<Vec<Subagent>>>,
        stops: Arc<std::sync::atomic::AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
        _stdin: mpsc::UnboundedReceiver<Value>,
    }

    impl Harness {
        fn start() -> Self {
            Self::start_with(0, Sweep::default())
        }

        fn start_with(pid: u32, sweep: Sweep) -> Self {
            Self::start_with_grace(pid, sweep, Duration::from_millis(20))
        }

        fn start_with_grace(pid: u32, sweep: Sweep, grace: Duration) -> Self {
            let db = Db::open_in_memory().expect("db");
            let dir = std::env::temp_dir();
            let record = agent_record("agent-1", &dir);
            db.insert_agent(&record).expect("insert");

            let (bus, events) = broadcast::channel(256);
            let (child, stdin, stops) = ChildHandle::detached_with_pid(pid);
            let (msg_tx, msg_rx) = mpsc::unbounded_channel();
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();

            let sweep = Arc::new(RwLock::new(sweep));
            let subagents = Arc::new(RwLock::new(Vec::new()));
            let runner = Runner {
                id: record.id.clone(),
                db: db.clone(),
                bus,
                agent_pids: Arc::new(RwLock::new(HashSet::new())),
                child,
                msgs: msg_rx,
                cmd_rx,
                cmd_closed: false,
                status: Status::Starting,
                base_status: Status::Starting,
                shared_base: Arc::new(RwLock::new(Status::Starting)),
                status_detail: None,
                cost_usd: 0.0,
                pending: HashMap::new(),
                next_request_id: 1,
                outstanding: HashSet::new(),
                init_request_id: None,
                commands: Arc::new(RwLock::new(Vec::new())),
                subagents: subagents.clone(),
                stop_requested: false,
                last_stderr: None,
                sweep: sweep.clone(),
                last_refresh: std::time::Instant::now(),
                seen_table_ms: Arc::new(std::sync::atomic::AtomicI64::new(i64::MIN)),
                grace,
                recently_sent: std::collections::VecDeque::new(),
                rate_limit: Arc::new(RwLock::new(None)),
            };

            Self {
                db,
                id: record.id,
                sweep,
                msgs: msg_tx,
                cmds: Some(cmd_tx),
                events,
                subagents,
                stops,
                task: tokio::spawn(runner.run()),
                _stdin: stdin,
            }
        }

        fn action(&self, action: Action) {
            self.msgs
                .send(ProcessMsg::Action(action))
                .expect("runner is alive");
        }

        /// Wait for the next status broadcast — the runner's own acknowledgement
        /// that it processed what we sent, so no test needs a sleep.
        async fn next_status(&mut self) -> (Status, Option<String>) {
            loop {
                match self.events.recv().await.expect("bus is alive") {
                    ServerMsg::Status {
                        status,
                        status_detail,
                        ..
                    } => return (status, status_detail),
                    _ => continue,
                }
            }
        }

        async fn finish(mut self) -> Db {
            self.msgs
                .send(ProcessMsg::Exited(ExitInfo {
                    code: Some(0),
                    signal: None,
                    requested: true,
                }))
                .ok();
            self.task.await.expect("runner should finish");
            self.cmds.take();
            self.db
        }
    }

    // -- the command channel closing must end the loop, not spin on it -------

    #[tokio::test]
    async fn a_closed_command_channel_stops_the_child_once_and_terminates() {
        let mut harness = Harness::start();
        let cmds = harness.cmds.take().expect("sender");
        drop(cmds);

        // Give the runner every chance to spin. A loop that keeps polling a
        // closed receiver would ask the child to stop on every iteration.
        for _ in 0..500 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            harness.stops.load(std::sync::atomic::Ordering::Acquire),
            1,
            "a closed command channel must ask for a stop exactly once"
        );

        // And the loop is still able to finish when the child exits.
        harness
            .msgs
            .send(ProcessMsg::Exited(ExitInfo {
                code: Some(143),
                signal: Some(15),
                requested: true,
            }))
            .expect("runner is alive");
        harness.task.await.expect("runner should terminate");
    }

    // -- the Working sub-label survives unrelated transitions ----------------

    #[tokio::test]
    async fn status_detail_survives_an_unrelated_transition() {
        let mut harness = Harness::start();

        harness.action(Action::StatusDetail(Some("Bash: cargo test".to_string())));
        let (_, detail) = harness.next_status().await;
        assert_eq!(detail.as_deref(), Some("Bash: cargo test"));

        // Asking for permission must not wipe the label naming the tool. The
        // prompt is queued first, as the dispatcher does: awaiting nothing is
        // not awaiting approval.
        harness.action(Action::Permission(Box::new(prompt("x", None))));
        harness.action(Action::Transition(Transition::PermissionRequested));
        let (status, detail) = harness.next_status().await;
        assert_eq!(status, Status::AwaitingApproval);
        assert_eq!(
            detail.as_deref(),
            Some("Bash: cargo test"),
            "the sub-label must survive the transition"
        );

        let id = harness.id.clone();
        let db = harness.finish().await;
        let stored = db.get_agent(&id).expect("get").expect("present");
        assert_eq!(stored.status, Status::Stopped);

        // A turn ending is the one thing that clears it.
        let mut harness = Harness::start();
        harness.action(Action::StatusDetail(Some("Read: /a".to_string())));
        harness.next_status().await;
        harness.action(Action::StatusDetail(None));
        let (_, detail) = harness.next_status().await;
        assert_eq!(detail, None);
        harness.finish().await;
    }

    // -- approvals do not outlive the process that asked --------------------

    #[tokio::test]
    async fn pending_approvals_do_not_survive_the_process_that_asked() {
        let mut harness = Harness::start();
        harness.action(Action::Permission(Box::new(PermissionRequest {
            request_id: "77".to_string(),
            tool_name: "Write".to_string(),
            display_name: None,
            description: None,
            tool_use_id: None,
            agent_id: None,
            input: json!({"file_path": "/tmp/x"}),
            permission_suggestions: Value::Null,
        })));
        harness.action(Action::Persist {
            kind: EventKind::PermissionRequest,
            payload: json!({"request_id": "77", "tool_name": "Write", "input": {}}),
        });
        harness.action(Action::Transition(Transition::PermissionRequested));
        let (status, _) = harness.next_status().await;
        assert_eq!(status, Status::AwaitingApproval);

        let id = harness.id.clone();
        let db = harness.finish().await;

        let pending = db.pending_permissions(&id).expect("pending");
        assert!(
            pending.is_empty(),
            "an approval the dead process asked for can never be answered: {pending:?}"
        );
        let decisions: Vec<_> = db
            .events_after(&id, 0, 100)
            .expect("events")
            .into_iter()
            .filter(|e| e.kind == "permission_decision")
            .collect();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].payload["behavior"], json!("expired"));
    }

    #[tokio::test]
    async fn a_relaunch_clears_approvals_left_over_from_a_crashed_process() {
        let db = Db::open_in_memory().expect("db");
        let dir = tempfile::tempdir().expect("tempdir");
        let record = agent_record("agent-2", dir.path());
        db.insert_agent(&record).expect("insert");
        // As if the server had died mid-approval, before on_exit could run.
        db.append_event(
            &record.id,
            EventKind::PermissionRequest,
            &json!({"request_id": "9", "tool_name": "Bash", "input": {}}),
        )
        .expect("append");
        assert_eq!(
            db.pending_permissions(&record.id).expect("pending").len(),
            1
        );

        let sup = Supervisor::new(db.clone(), Arc::new(RwLock::new(missing_binary_config())));
        // The launch itself fails (there is no CLI), but the stale approval is
        // cleared before the child would ever have started.
        sup.resume(&record.id).await.expect_err("no such binary");
        assert!(
            db.pending_permissions(&record.id)
                .expect("pending")
                .is_empty()
        );
    }

    fn missing_binary_config() -> Config {
        Config {
            claude_bin: "/nonexistent/claude-web-test-binary".to_string(),
            ..Config::default()
        }
    }

    // -- one child per agent, whatever the interleaving ----------------------

    /// A stand-in CLI that ignores its arguments and stays alive until its
    /// stdin closes or it is signalled. No `claude`, no network, no timers.
    fn stub_cli(dir: &Path) -> Option<String> {
        let path = dir.join("stub-cli");
        std::fs::write(&path, "#!/bin/sh\nexec cat >/dev/null\n").ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).ok()?;
        }
        if !Path::new("/bin/sh").exists() {
            return None;
        }
        Some(path.to_string_lossy().to_string())
    }

    /// The config toggle of §9 is only worth anything if it reaches the command
    /// line, and the *name* is the part that is easy to lose: without it every
    /// agent on this machine would offer itself under the same hostname.
    ///
    /// Asserted on the argument list rather than on a spawned child, because a
    /// child that outlives the assertion is a stray process the rest of the
    /// suite has to sweep, and the sweeps are what starve its wall-clock tests.
    #[test]
    fn the_remote_control_toggle_reaches_the_launch_named_after_the_agent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let record = agent_record("agent-rc", dir.path());
        let off = Config::default();
        let on = Config {
            remote_control: true,
            ..Config::default()
        };

        assert!(
            !launch_args(&record, &off, false, None)
                .to_argv()
                .iter()
                .any(|a| a == "--remote-control"),
            "off by default, and off means absent"
        );

        for resume in [false, true] {
            let argv = launch_args(&record, &on, resume, None).to_argv();
            assert!(
                argv.windows(2)
                    .any(|w| w == ["--remote-control", record.slug.as_str()]),
                "resume = {resume}: {argv:?}"
            );
        }
    }

    /// A model alias is resolved from the config at launch, so a stored
    /// `Mythos` follows whatever version the config names now, on resume too.
    #[test]
    fn model_alias_is_resolved_from_config_at_launch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut record = agent_record("agent-alias", dir.path());
        record.model = Some("Mythos".to_string());
        let mut cfg = Config::default();
        cfg.model_aliases
            .insert("mythos".into(), "claude-mythos-6".into());

        for resume in [false, true] {
            let argv = launch_args(&record, &cfg, resume, None).to_argv();
            assert!(
                argv.windows(2).any(|w| w == ["--model", "claude-mythos-6"]),
                "resume = {resume}: {argv:?}"
            );
        }
        assert_eq!(record.model.as_deref(), Some("Mythos"), "record unchanged");
    }

    /// A CLI that answers the `initialize` handshake and nothing else — which
    /// is exactly what a resumed session does until it is sent a message.
    fn handshake_only_cli(dir: &Path) -> Option<String> {
        let path = dir.join("handshake-cli");
        std::fs::write(
            &path,
            "#!/bin/sh\n\
             while IFS= read -r line; do\n\
             id=$(printf '%s' \"$line\" | sed -n 's/.*\"request_id\":\"\\([^\"]*\\)\".*/\\1/p')\n\
             [ -n \"$id\" ] && printf '{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"%s\",\"response\":{}}}\\n' \"$id\"\n\
             done\n",
        )
        .ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).ok()?;
        }
        if !Path::new("/bin/sh").exists() {
            return None;
        }
        Some(path.to_string_lossy().to_string())
    }

    /// A resume sends no first message, and the CLI emits `system/init` only at
    /// the start of a turn — so nothing but the handshake reply can move the
    /// agent out of `Starting`. Without that, Resume left the agent showing
    /// "starting" for as long as it ran.
    /// The panel was empty after every restart until an agent happened to run a
    /// turn — worst exactly when the account is rate-limited and nothing can.
    #[tokio::test]
    async fn the_last_known_usage_is_restored_at_startup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agents.db");
        let db = Db::open(&path).expect("db");
        db.set_rate_limit(
            &json!({
                "status": "rejected",
                "unifiedWindows": {"five_hour": {"utilization": 0.99, "resetsAt": 1787846400i64}},
            }),
            1_787_800_000_000,
        )
        .expect("store");

        let sup = Supervisor::new(db, Arc::new(RwLock::new(Config::default())));
        assert!(
            sup.rate_limit().await.is_none(),
            "nothing is assumed before it is asked for"
        );

        sup.restore_rate_limit().await;
        let (captured_at, info) = sup.rate_limit().await.expect("restored");
        assert_eq!(captured_at, 1_787_800_000_000, "the age has to survive too");
        assert_eq!(info.status, "rejected");
        assert_eq!(
            info.unified_windows["five_hour"].utilization,
            Some(0.99),
            "the windows are what the meters draw"
        );
    }

    // -- auto-resume --------------------------------------------------------

    /// A supervisor holding one agent in `status`, registered as running with
    /// its command channel in the test's hands — so what the watcher types at
    /// it can be read off the wire.
    async fn one_agent(status: Status) -> (Arc<Supervisor>, mpsc::UnboundedReceiver<AgentCommand>) {
        let db = Db::open_in_memory().expect("db");
        let mut record = agent_record("agent-limited", &std::env::temp_dir());
        record.status = status;
        db.insert_agent(&record).expect("insert");
        let sup = Supervisor::new(db, Arc::new(RwLock::new(Config::default())));
        let (tx, rx) = mpsc::unbounded_channel();
        sup.runners.write().await.insert(
            record.id.clone(),
            RunnerHandle {
                tx,
                commands: Arc::new(RwLock::new(Vec::new())),
                subagents: Arc::new(RwLock::new(Vec::new())),
                base_status: Arc::new(RwLock::new(Status::Idle)),
                generation: 1,
            },
        );
        (sup, rx)
    }

    fn rejection(resets_at_secs: i64) -> RateLimitInfo {
        serde_json::from_value(json!({"status": "rejected", "resetsAt": resets_at_secs}))
            .expect("rate limit info")
    }

    /// What the watcher typed, or `None` if it stayed quiet.
    fn typed(rx: &mut mpsc::UnboundedReceiver<AgentCommand>) -> Option<String> {
        match rx.try_recv() {
            Ok(AgentCommand::Send { text, .. }) => Some(text),
            Ok(other) => panic!("unexpected command: {other:?}"),
            Err(_) => None,
        }
    }

    async fn logged(sup: &Supervisor, subtype: &str) -> usize {
        sup.db
            .run(|db| db.events_after("agent-limited", 0, 500))
            .await
            .expect("events")
            .iter()
            .filter(|e| e.payload.get("subtype").and_then(Value::as_str) == Some(subtype))
            .count()
    }

    /// The whole point: an agent stopped mid-task by the token limit is waiting
    /// on the clock, not on the operator, so when the window resets it is told
    /// to carry on rather than left for someone to find hours later.
    #[tokio::test]
    async fn an_agent_the_limit_stopped_is_told_to_carry_on_once_the_window_resets() {
        let (sup, mut rx) = one_agent(Status::RateLimited).await;
        let now = now_ms();
        let mut stalls = HashMap::new();

        // Still inside the window: nothing to say, and saying it would spend a
        // turn to be refused again.
        *sup.rate_limit.write().await = Some((now, rejection(now / 1_000 + 3_600)));
        assert!(sup.auto_resume_pass(&mut stalls, now).await.is_empty());
        assert_eq!(typed(&mut rx), None);

        // The window has since reset.
        let later = now + 3_700_000;
        assert_eq!(
            sup.auto_resume_pass(&mut stalls, later).await,
            vec!["agent-limited"]
        );
        assert_eq!(typed(&mut rx).as_deref(), Some(resume::RESUME_PROMPT));

        // And not again a moment later: a snapshot nothing refreshes keeps
        // reading as "there are tokens", so the backoff is what stops it.
        assert!(
            sup.auto_resume_pass(&mut stalls, later + 1_000)
                .await
                .is_empty()
        );
        assert_eq!(typed(&mut rx), None);

        // The resume is in the agent's own log, not only in a toast that is
        // gone by morning: the prompt is persisted as an ordinary user message,
        // which would otherwise read as the operator typing at 4am.
        assert_eq!(logged(&sup, "auto_resume").await, 1);
    }

    /// Out of tokens under an open prompt: stored as `awaiting_approval`, but
    /// still out of tokens underneath. The watcher must neither type at it nor
    /// count it as working — that would end the stall after `PROGRESS_MS`, and
    /// the prompt clearing would start a fresh one with a fresh budget, after
    /// the watcher had already given up.
    #[tokio::test]
    async fn a_limit_under_an_open_prompt_keeps_its_stall() {
        let (sup, mut rx) = one_agent(Status::AwaitingApproval).await;
        let handle_base = sup.runners.read().await["agent-limited"]
            .base_status
            .clone();
        *handle_base.write().await = Status::RateLimited;
        let now = now_ms();
        let mut stalls = HashMap::new();
        let mut spent = resume::Stall::new(now - 3_600_000);
        spent.nudges = 7;
        spent.last_ms = now - 60_000;
        stalls.insert("agent-limited".to_string(), spent);
        *sup.rate_limit.write().await = Some((now, rejection(now / 1_000 - 60)));

        for later in [
            now,
            now + resume::PROGRESS_MS + 1,
            now + 2 * resume::PROGRESS_MS,
        ] {
            assert!(sup.auto_resume_pass(&mut stalls, later).await.is_empty());
            assert_eq!(typed(&mut rx), None, "nothing is typed at a prompt");
        }
        assert_eq!(
            stalls.get("agent-limited"),
            Some(&spent),
            "the stall and its spent budget are kept as they were"
        );

        // The prompt clears and the limit shows again: the same stall carries
        // on, with the budget it had.
        sup.db
            .run(|db| db.set_status("agent-limited", Status::RateLimited, None, None, None))
            .await
            .expect("store");
        sup.auto_resume_pass(&mut stalls, now + 2 * resume::PROGRESS_MS + 1)
            .await;
        let stall = stalls.get("agent-limited").expect("still stalled");
        assert_eq!(stall.since_ms, spent.since_ms, "not a fresh stall");
        assert!(stall.nudges >= 7, "not a fresh budget");
    }

    /// Only the agents the limit stopped, and only the ones still there. An
    /// idle agent has nothing to resume, and a record left at `rate_limited` by
    /// a server that died is a memory of an agent, not one — Resume is what
    /// brings those back (§10).
    #[tokio::test]
    async fn nothing_else_is_typed_at() {
        let now = now_ms();
        let (sup, mut rx) = one_agent(Status::Idle).await;
        *sup.rate_limit.write().await = Some((now, rejection(now / 1_000 - 3_600)));
        assert!(
            sup.auto_resume_pass(&mut HashMap::new(), now)
                .await
                .is_empty()
        );
        assert_eq!(typed(&mut rx), None);

        let (sup, mut rx) = one_agent(Status::RateLimited).await;
        sup.runners.write().await.clear();
        assert!(
            sup.auto_resume_pass(&mut HashMap::new(), now)
                .await
                .is_empty()
        );
        assert_eq!(typed(&mut rx), None);
    }

    /// Turned off, the watcher does not so much as look: the operator who set
    /// it that way wants the agent left exactly where the limit stopped it.
    #[tokio::test]
    async fn auto_resume_off_leaves_the_agent_where_it_stopped() {
        let (sup, mut rx) = one_agent(Status::RateLimited).await;
        sup.set_config(Config {
            auto_resume: false,
            ..Config::default()
        })
        .await;
        let now = now_ms();
        *sup.rate_limit.write().await = Some((now, rejection(now / 1_000 - 3_600)));
        assert!(
            sup.auto_resume_pass(&mut HashMap::new(), now)
                .await
                .is_empty()
        );
        assert_eq!(typed(&mut rx), None);
    }

    /// A reading taken *since* the agent stopped means somebody was served, so
    /// the account has tokens whatever a stale reset time says. One taken
    /// before it means nothing: the snapshot is account-wide, last-writer-wins
    /// and restored from disk at startup, so the reading in hand when a limit
    /// lands is routinely an `allowed` one from just before it.
    #[tokio::test]
    async fn only_a_reading_taken_since_the_stall_releases_the_agent() {
        let now = now_ms();
        let allowed: RateLimitInfo =
            serde_json::from_value(json!({"status": "allowed"})).expect("info");

        let (sup, mut rx) = one_agent(Status::RateLimited).await;
        *sup.rate_limit.write().await = Some((now - 60_000, allowed.clone()));
        let mut stalls = HashMap::new();
        assert!(
            sup.auto_resume_pass(&mut stalls, now).await.is_empty(),
            "an allowed reading from before the stall is not evidence it is over"
        );
        assert_eq!(typed(&mut rx), None);

        *sup.rate_limit.write().await = Some((now + 1_000, allowed));
        assert_eq!(
            sup.auto_resume_pass(&mut stalls, now + 2_000).await,
            vec!["agent-limited"]
        );
        assert_eq!(typed(&mut rx).as_deref(), Some(resume::RESUME_PROMPT));
    }

    /// What the flat one-a-minute spacing could not bound: a snapshot that
    /// never refreshes reads the same way forever. Five hours of ticks must
    /// cost a handful of messages, not one a minute — each is an API call, a
    /// transcript row and context in the child.
    ///
    /// But it must not stop watching either. When every agent on the account is
    /// out of tokens — the case the feature was built for — the nudges are the
    /// only thing that can refresh the snapshot, so the dense phase gives way
    /// to an hourly probe rather than to silence.
    #[tokio::test]
    async fn an_unknown_account_is_guessed_at_and_then_probed_hourly() {
        let (sup, mut rx) = one_agent(Status::RateLimited).await;
        // Nothing has ever been reported: no snapshot at all.
        let start = now_ms();
        let mut stalls = HashMap::new();
        let mut sent = 0;
        let mut first = None;
        let mut now = start;
        while now < start + 5 * 3_600_000 {
            let nudged = sup.auto_resume_pass(&mut stalls, now).await.len();
            if nudged > 0 && first.is_none() {
                first = Some(now - start);
            }
            sent += nudged;
            now += resume::TICK.as_millis() as i64;
        }
        // The first guess waited: one made a tick after the limit landed is the
        // behaviour the feature exists to avoid.
        assert_eq!(first, Some(resume::PATIENCE_MS));
        // Six dense nudges inside the first hour, then one an hour.
        let expected = resume::DENSE_TRIES as usize + 4;
        assert_eq!(
            sent, expected,
            "five hours of guessing must cost {expected} messages"
        );
        assert!(
            sent < resume::MAX_NUDGES as usize,
            "and stay under the ceiling"
        );
        let mut delivered = 0;
        while typed(&mut rx).is_some() {
            delivered += 1;
        }
        assert_eq!(delivered, expected);
        assert_eq!(logged(&sup, "auto_resume").await, expected);

        // And the log says it was a guess, which is the thing worth knowing
        // when a resume turns out to have been premature.
        let marker = sup
            .db
            .run(|db| db.events_after("agent-limited", 0, 500))
            .await
            .expect("events")
            .into_iter()
            .find(|e| e.payload.get("subtype").and_then(Value::as_str) == Some("auto_resume"))
            .expect("a first nudge");
        assert_eq!(
            marker.payload.get("evidence").and_then(Value::as_bool),
            Some(false)
        );

        // Slowing down is said out loud, once, and is not the same news as
        // giving up: the dashboard says "Out of tokens" throughout, and the
        // operator deciding whether to stay up needs to tell "still watching,
        // slowly" from "abandoned".
        assert_eq!(logged(&sup, "auto_resume_slowed").await, 1);
        assert_eq!(
            logged(&sup, "auto_resume_exhausted").await,
            0,
            "the ceiling is not reached by an ordinary stall"
        );

        // And a spent budget is not a life sentence: hours later the window
        // really does reset, some agent's CLI reports it, and the verdict says
        // so. Refusing to act on that is the 4am state this feature exists to
        // remove.
        let allowed: RateLimitInfo =
            serde_json::from_value(json!({"status": "allowed"})).expect("info");
        *sup.rate_limit.write().await = Some((now, allowed));
        assert!(
            sup.auto_resume_pass(&mut stalls, now).await.is_empty(),
            "a re-arm does not let a nudge jump the queue: the last probe was \
             minutes ago, and a flapping snapshot would nudge on every tick"
        );
        let rescued = now + resume::REARM_FLOOR_MS;
        assert_eq!(
            sup.auto_resume_pass(&mut stalls, rescued).await,
            vec!["agent-limited"],
            "evidence has to hand the budget back"
        );
        assert_eq!(typed(&mut rx).as_deref(), Some(resume::RESUME_PROMPT));
    }

    /// The ceiling, end to end. A sibling served on a window this agent is not
    /// on flips the account-wide snapshot back and forth, and every flip hands
    /// the dense budget back — so without a total cap the re-arm is the flat
    /// retry again, by a third route. At the cap the watcher says so and stops
    /// for good, which unlike slowing down nothing undoes.
    #[tokio::test]
    async fn a_flapping_account_cannot_nudge_forever_and_says_when_it_stops() {
        let (sup, mut rx) = one_agent(Status::RateLimited).await;
        let allowed: RateLimitInfo =
            serde_json::from_value(json!({"status": "allowed"})).expect("info");
        let refused: RateLimitInfo =
            serde_json::from_value(json!({"status": "rejected"})).expect("info");
        let start = now_ms();
        let mut stalls = HashMap::new();
        let mut sent = 0;
        let mut now = start;
        let mut tokens = false;
        // Seven hours, because the floor holds the flapping to one nudge per
        // half hour and the point is to reach the ceiling, not approach it.
        while now < start + 7 * 3_600_000 {
            tokens = !tokens;
            // Alternating: a sibling served a moment ago, which is newer than
            // the stall and reads `Tokens`; then this agent's own refusal,
            // carrying no reset time (F13 makes it optional), which reads
            // `NoEvidence`.
            let info = if tokens {
                allowed.clone()
            } else {
                refused.clone()
            };
            *sup.rate_limit.write().await = Some((now, info));
            sent += sup.auto_resume_pass(&mut stalls, now).await.len();
            now += resume::TICK.as_millis() as i64;
        }
        assert_eq!(sent, resume::MAX_NUDGES as usize);
        let mut delivered = 0;
        while typed(&mut rx).is_some() {
            delivered += 1;
        }
        assert_eq!(delivered, resume::MAX_NUDGES as usize);
        assert_eq!(logged(&sup, "auto_resume_exhausted").await, 1);

        // And it stays stopped: the ceiling is the one thing evidence does not
        // hand back.
        *sup.rate_limit.write().await = Some((now, allowed));
        assert!(sup.auto_resume_pass(&mut stalls, now).await.is_empty());
        assert_eq!(typed(&mut rx), None);
    }

    /// The case the spacing is load-bearing for, and the one a
    /// `retain`-on-every-pass forgot: a nudge moves the agent to `Working`, and
    /// the resumed turn can be refused again seconds later. If leaving
    /// `RateLimited` handed back the budget, the backoff would never apply to
    /// the loop it exists to stop.
    #[tokio::test]
    async fn a_turn_that_starts_and_dies_again_does_not_earn_a_fresh_budget() {
        let (sup, mut rx) = one_agent(Status::RateLimited).await;
        let stalled_at = now_ms();
        // Refused, with the window reopening a minute later.
        *sup.rate_limit.write().await = Some((stalled_at, rejection(stalled_at / 1_000 + 60)));
        let mut stalls = HashMap::new();
        assert!(
            sup.auto_resume_pass(&mut stalls, stalled_at)
                .await
                .is_empty(),
            "the window is still shut"
        );
        let now = stalled_at + 120_000;
        assert_eq!(sup.auto_resume_pass(&mut stalls, now).await.len(), 1);
        assert!(typed(&mut rx).is_some());

        // The resumed turn started, ran for a tick, and hit the same limit.
        let id = "agent-limited".to_string();
        let working = id.clone();
        sup.db
            .run(move |db| db.set_status(&working, Status::Working, None, None, None))
            .await
            .expect("working");
        assert!(
            sup.auto_resume_pass(&mut stalls, now + 30_000)
                .await
                .is_empty()
        );
        let limited = id.clone();
        sup.db
            .run(move |db| db.set_status(&limited, Status::RateLimited, None, None, None))
            .await
            .expect("rate limited");

        assert!(
            sup.auto_resume_pass(&mut stalls, now + 60_000 - 1)
                .await
                .is_empty(),
            "the nudge that caused this still counts against the next one"
        );
        assert_eq!(typed(&mut rx), None);
        assert_eq!(
            sup.auto_resume_pass(&mut stalls, now + 60_000).await.len(),
            1
        );

        // Real work, on the other hand, ends the stall: the record is dropped
        // and the next limit starts from nothing. It has to be seen working
        // across the passes in between — a single late look cannot tell an
        // agent that worked all morning from one that started a second ago.
        let working = id.clone();
        sup.db
            .run(move |db| db.set_status(&working, Status::Working, None, None, None))
            .await
            .expect("working");
        let got_going = now + 61_000;
        sup.auto_resume_pass(&mut stalls, got_going).await;
        assert_eq!(stalls.len(), 1, "one look is not yet progress");
        assert!(
            sup.auto_resume_pass(&mut stalls, got_going + resume::PROGRESS_MS)
                .await
                .is_empty()
        );
        assert!(stalls.is_empty(), "the stall is over: {stalls:?}");
    }

    /// A gone agent is not remembered either — the map is the watcher's only
    /// state, and it must not grow for the life of the process.
    #[tokio::test]
    async fn the_watcher_forgets_an_agent_that_is_no_longer_running() {
        let (sup, _rx) = one_agent(Status::RateLimited).await;
        let now = now_ms();
        let mut stalls = HashMap::new();
        sup.auto_resume_pass(&mut stalls, now).await;
        assert_eq!(stalls.len(), 1);
        sup.runners.write().await.clear();
        sup.auto_resume_pass(&mut stalls, now + 1_000).await;
        assert!(stalls.is_empty());
    }

    /// The loop itself: it has to tick without being asked, and it has to stop
    /// when it is told to — a tick landing during shutdown resumes an agent
    /// whose child is already being torn down.
    #[tokio::test]
    async fn the_watcher_ticks_on_its_own_and_stops_when_it_is_told_to() {
        let (sup, mut rx) = one_agent(Status::RateLimited).await;
        // A reading taken since the stall — a sibling agent was served — so the
        // verdict does not turn on a reset time the test would have to wait out
        // in real seconds.
        let allowed: RateLimitInfo =
            serde_json::from_value(json!({"status": "allowed"})).expect("info");
        *sup.rate_limit.write().await = Some((now_ms() + 60_000, allowed));
        sup.watch_every(Duration::from_millis(5));

        let mut text = None;
        for _ in 0..200 {
            text = typed(&mut rx);
            if text.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            text.as_deref(),
            Some(resume::RESUME_PROMPT),
            "the watcher never ticked"
        );

        sup.stop_auto_resume();
        assert!(
            sup.auto_resume
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none()
        );
        // Whatever the backoff would have allowed, nothing more arrives.
        tokio::time::sleep(Duration::from_millis(50)).await;
        while typed(&mut rx).is_some() {}
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(typed(&mut rx), None, "the watcher is still running");
    }

    /// A child that went away between the listing and the send leaves the log
    /// claiming a resume that did not happen, unless the failure is written
    /// down too.
    #[tokio::test]
    async fn a_prompt_that_cannot_be_delivered_is_admitted_in_the_log() {
        let (sup, rx) = one_agent(Status::RateLimited).await;
        drop(rx);
        let stalled_at = now_ms();
        *sup.rate_limit.write().await = Some((stalled_at, rejection(stalled_at / 1_000 + 60)));
        let mut stalls = HashMap::new();
        assert!(
            sup.auto_resume_pass(&mut stalls, stalled_at)
                .await
                .is_empty(),
            "the window is still shut"
        );
        assert!(
            sup.auto_resume_pass(&mut stalls, stalled_at + 120_000)
                .await
                .is_empty(),
            "an undelivered prompt is not a resume"
        );
        assert_eq!(logged(&sup, "auto_resume").await, 1);
        assert_eq!(logged(&sup, "auto_resume_failed").await, 1);
    }

    #[tokio::test]
    async fn a_resume_reaches_idle_without_a_message() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _no_crossfire = crate::agent::process::CHILD_SPAWNERS.lock().await;
        let Some(bin) = handshake_only_cli(dir.path()) else {
            return;
        };
        let db = Db::open_in_memory().expect("db");
        let record = agent_record("agent-resume-idle", dir.path());
        db.insert_agent(&record).expect("insert");
        let sup = Supervisor::new(
            db.clone(),
            Arc::new(RwLock::new(Config {
                claude_bin: bin,
                ..Config::default()
            })),
        );
        let mut rx = sup.subscribe();
        sup.resume(&record.id).await.expect("launch");

        let idle = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(ServerMsg::Status { status, .. }) = rx.recv().await
                    && status == Status::Idle
                {
                    return;
                }
            }
        })
        .await;
        assert!(
            idle.is_ok(),
            "the handshake reply must take the agent out of `starting`"
        );
        assert_eq!(
            db.get_agent(&record.id)
                .expect("get")
                .expect("present")
                .status,
            Status::Idle,
            "and the status has to be persisted, not only broadcast"
        );

        sup.shutdown().await;
    }

    #[tokio::test]
    async fn two_concurrent_resumes_start_exactly_one_child() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _no_crossfire = crate::agent::process::CHILD_SPAWNERS.lock().await;
        let Some(bin) = stub_cli(dir.path()) else {
            return;
        };
        let db = Db::open_in_memory().expect("db");
        let record = agent_record("agent-3", dir.path());
        db.insert_agent(&record).expect("insert");
        let sup = Supervisor::new(
            db.clone(),
            Arc::new(RwLock::new(Config {
                claude_bin: bin,
                ..Config::default()
            })),
        );

        // A double-click on Resume: both requests are in flight at once.
        let (first, second) = tokio::join!(sup.resume(&record.id), sup.resume(&record.id));
        assert!(
            first.is_ok() ^ second.is_ok(),
            "exactly one resume may win: {first:?} / {second:?}"
        );
        let loser = first.err().or(second.err()).expect("one must lose");
        assert!(
            format!("{loser:#}").contains("already running"),
            "{loser:#}"
        );
        assert_eq!(sup.running_count().await, 1, "one agent, one child");
        assert!(
            sup.is_running(&record.id).await,
            "the winner must still be registered"
        );

        sup.shutdown().await;
    }

    #[tokio::test]
    async fn a_stale_runner_cannot_deregister_the_launch_that_replaced_it() {
        let runners: Arc<RwLock<HashMap<String, RunnerHandle>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let (tx, _rx) = mpsc::unbounded_channel();
        runners.write().await.insert(
            "a".to_string(),
            RunnerHandle {
                tx,
                commands: Arc::new(RwLock::new(Vec::new())),
                subagents: Arc::new(RwLock::new(Vec::new())),
                base_status: Arc::new(RwLock::new(Status::Idle)),
                generation: 2,
            },
        );

        // The older, doomed runner finishes and tries to clean up.
        deregister(&runners, "a", 1).await;
        assert!(
            runners.read().await.contains_key("a"),
            "generation 1 must not evict generation 2"
        );

        // The current runner's own cleanup does remove it.
        deregister(&runners, "a", 2).await;
        assert!(!runners.read().await.contains_key("a"));
    }

    #[tokio::test]
    async fn a_failed_launch_leaves_no_registry_entry_and_marks_the_agent_failed() {
        let db = Db::open_in_memory().expect("db");
        let dir = tempfile::tempdir().expect("tempdir");
        let record = agent_record("agent-4", dir.path());
        db.insert_agent(&record).expect("insert");
        let sup = Supervisor::new(db.clone(), Arc::new(RwLock::new(missing_binary_config())));

        sup.resume(&record.id).await.expect_err("no such binary");
        assert_eq!(sup.running_count().await, 0);
        let stored = db.get_agent(&record.id).expect("get").expect("present");
        assert_eq!(stored.status, Status::Failed);
        assert!(stored.last_stderr.is_some());
    }

    #[tokio::test]
    async fn add_dirs_are_persisted_so_a_resume_keeps_them() {
        let db = Db::open_in_memory().expect("db");
        let dir = tempfile::tempdir().expect("tempdir");
        let mut record = agent_record("agent-5", dir.path());
        record.add_dirs = vec!["/extra/one".to_string(), "/extra/two".to_string()];
        db.insert_agent(&record).expect("insert");

        // Reading the agent back is what a resume does, and the launch argv is
        // built from exactly that.
        let stored = db.get_agent(&record.id).expect("get").expect("present");
        let argv = LaunchArgs {
            session_id: stored.id.clone(),
            resume: true,
            permission_mode: stored.permission_mode,
            model: stored.model.clone(),
            effort: stored.effort.clone(),
            max_budget_usd: stored.max_budget_usd,
            add_dirs: stored.add_dirs.clone(),
            allowed_tools: Vec::new(),
            remote_control: None,
        }
        .to_argv();
        assert_eq!(argv.iter().filter(|a| *a == "--add-dir").count(), 2);
        assert!(argv.iter().any(|a| a == "/extra/two"));
    }

    /// A mode that skips the ordinary checks still surfaces the prompts the CLI
    /// routes through the permission tool regardless of mode — `AskUserQuestion`
    /// being the one that matters. Gating the answer on the mode stranded those
    /// agents in `AwaitingApproval`, so the mode must not be what decides.
    #[tokio::test]
    async fn a_bypassing_agent_may_still_be_answered() {
        let db = Db::open_in_memory().expect("db");
        let dir = tempfile::tempdir().expect("tempdir");
        let mut record = agent_record("agent-6", dir.path());
        record.permission_mode = PermissionMode::Dangerous;
        db.insert_agent(&record).expect("insert");
        let sup = Supervisor::new(db, Arc::new(RwLock::new(Config::default())));

        let err = sup
            .decide(
                &record.id,
                "1",
                PermissionDecision::Allow {
                    updated_input: None,
                },
                Initiator::Local,
            )
            .await
            .expect_err("this one is not running");
        let err = format!("{err:#}");
        assert!(err.contains("not running"), "{err}");
        assert!(
            !err.contains("dangerous"),
            "the mode may not be what refuses a decision: {err}"
        );
    }

    // -- teardown on every exit path, and shutdown waiting for it ------------

    /// A real, throwaway process in a process group of its own — the shape a
    /// Bash tool call leaves behind. No `claude`, no network, no ports.
    struct GroupLeader {
        child: std::process::Child,
    }

    impl GroupLeader {
        fn start() -> Option<Self> {
            use std::os::unix::process::CommandExt;
            if !Path::new("/bin/sh").exists() {
                return None;
            }
            let mut command = std::process::Command::new("/bin/sh");
            command.args(["-c", "sleep 30"]);
            command.process_group(0);
            command.spawn().ok().map(|child| Self { child })
        }

        fn pid(&self) -> i32 {
            self.child.id() as i32
        }

        /// `process_group(0)` makes the child its own group leader, so the
        /// group id is the pid. Recorded as seen just now, exactly as a live
        /// snapshot would have.
        fn sweep(&self) -> Sweep {
            Sweep {
                groups: vec![crate::agent::process::GroupRecord {
                    pgid: self.pid(),
                    first_seen_ms: crate::db::now_ms(),
                    witness_pid: self.pid(),
                    witness_started_ms: crate::db::now_ms(),
                    proven_ms: crate::db::now_ms(),
                }],
            }
        }

        fn is_alive(&self) -> bool {
            nix::sys::signal::kill(nix::unistd::Pid::from_raw(self.pid()), None).is_ok()
        }

        /// Wait for the process to be reaped, bounded so a failure is a failure
        /// rather than a hang.
        async fn wait_until_gone(&mut self) -> bool {
            for _ in 0..400 {
                // A zombie is still "alive" to kill(2) until it is waited on.
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    return true;
                }
                if !self.is_alive() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            false
        }
    }

    impl Drop for GroupLeader {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// Some of a tool call's samples are gated on there already being something
    /// to keep proof of, and four of them read a snapshot the first one took.
    /// The ungated, past-the-TTL sample has to be enough on its own, or an
    /// agent that is tracking nothing — where every session starts — never
    /// records the group at all, and a CLI that then crashes leaves it running.
    ///
    /// The first sample is denied any sight of the group on purpose: the shared
    /// snapshot is warmed *before* the group exists, so the sample at 0ms reads
    /// a table without it and the four gated samples read that same table. Only
    /// the last sample can see it, and only because it refuses a table it has
    /// already been given. That is the CLI-crash case in miniature — a long
    /// foreground tool call, no `tool_result` to fall back on (DESIGN.md §4).
    #[tokio::test]
    async fn a_group_that_appears_after_the_first_sample_is_still_recorded() {
        // The shared snapshot is a singleton, and this test both perturbs it
        // and asserts on what the sweeps were given.
        let _observing = crate::agent::process::SNAPSHOT_OBSERVERS.lock().await;
        crate::agent::process::shared_process_table();

        let _no_crossfire = crate::agent::process::CHILD_SPAWNERS.lock().await;
        let Some(leader) = GroupLeader::start() else {
            return;
        };
        let harness = Harness::start_with(std::process::id(), Sweep::default());
        assert!(
            harness.sweep.read().await.is_empty(),
            "the agent starts out tracking nothing"
        );
        harness.action(Action::Persist {
            kind: EventKind::ToolUse,
            payload: json!({"tool_name": "Bash"}),
        });

        // The sample that can see this group runs at 250ms; give it a few
        // times that and no more, so a genuine failure is quick.
        let mut found = Vec::new();
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            found = harness.sweep.read().await.group_ids();
            if found.contains(&leader.pid()) {
                break;
            }
        }
        assert!(
            found.contains(&leader.pid()),
            "the last sample must record the group; saw {found:?}"
        );
        harness.finish().await;
    }

    #[tokio::test]
    async fn a_cli_that_exits_on_its_own_still_gets_its_tool_groups_swept() {
        let _no_crossfire = crate::agent::process::CHILD_SPAWNERS.lock().await;
        let Some(mut leader) = GroupLeader::start() else {
            return;
        };
        assert!(
            leader.is_alive(),
            "the stand-in tool process should be running"
        );

        // The runner knows about the group (it was snapshotted while the agent
        // ran) and the CLI now dies on its own — a crash, not a Stop.
        let harness = Harness::start_with(std::process::id(), leader.sweep());
        let id = harness.id.clone();
        harness
            .msgs
            .send(ProcessMsg::Exited(ExitInfo {
                code: Some(9),
                signal: None,
                requested: false,
            }))
            .expect("runner is alive");
        harness.task.await.expect("runner should finish");

        assert!(
            leader.wait_until_gone().await,
            "a process group left by a tool call must be torn down even when the CLI was never Stopped"
        );

        // The teardown is recorded in the agent's own log, not just in tracing.
        let exit = harness
            .db
            .events_after(&id, 0, 100)
            .expect("events")
            .into_iter()
            .find(|e| e.payload["subtype"] == json!("process_exit"))
            .expect("an exit event");
        assert_eq!(
            exit.payload["requested"],
            json!(false),
            "not an operator Stop"
        );
        assert_eq!(
            exit.payload["swept_groups"],
            json!([leader.pid()]),
            "the swept groups belong in the record"
        );
    }

    #[tokio::test]
    async fn the_teardown_finishes_before_the_runner_reports_itself_done() {
        let _no_crossfire = crate::agent::process::CHILD_SPAWNERS.lock().await;
        let Some(mut leader) = GroupLeader::start() else {
            return;
        };
        let harness = Harness::start_with(std::process::id(), leader.sweep());
        harness
            .msgs
            .send(ProcessMsg::Exited(ExitInfo {
                code: Some(0),
                signal: None,
                requested: true,
            }))
            .expect("runner is alive");

        // The ordering shutdown depends on: run() returning means the teardown
        // is done, which means deregistration means running_count() == 0.
        harness.task.await.expect("runner should finish");
        assert!(
            matches!(leader.child.try_wait(), Ok(Some(_))) || !leader.is_alive(),
            "the group must already be gone by the time the runner reports done"
        );
    }

    #[tokio::test]
    async fn shutdown_does_not_return_until_every_runner_has_finished() {
        let db = Db::open_in_memory().expect("db");
        let sup = Supervisor::new(db, Arc::new(RwLock::new(Config::default())));
        let (tx, mut rx) = mpsc::unbounded_channel();
        sup.runners.write().await.insert(
            "a".to_string(),
            RunnerHandle {
                tx,
                commands: Arc::new(RwLock::new(Vec::new())),
                subagents: Arc::new(RwLock::new(Vec::new())),
                base_status: Arc::new(RwLock::new(Status::Idle)),
                generation: 7,
            },
        );

        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let runners = sup.runners.clone();
        let flag = finished.clone();
        tokio::spawn(async move {
            // The Stop that shutdown() sends.
            assert!(matches!(rx.recv().await, Some(AgentCommand::Stop)));
            // Stand-in for the teardown: signal, grace, escalate.
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
            flag.store(true, std::sync::atomic::Ordering::Release);
            deregister(&runners, "a", 7).await;
        });

        sup.shutdown().await;
        assert!(
            finished.load(std::sync::atomic::Ordering::Acquire),
            "shutdown must not return while a runner is still tearing down"
        );
        assert_eq!(sup.running_count().await, 0);
    }

    // -- what a decision records --------------------------------------------

    #[tokio::test]
    async fn an_edited_approval_records_what_was_actually_sent() {
        let mut harness = Harness::start();
        harness.action(Action::Permission(Box::new(PermissionRequest {
            request_id: "abc".to_string(),
            tool_name: "Bash".to_string(),
            display_name: None,
            description: None,
            tool_use_id: None,
            agent_id: None,
            input: json!({"command": "cargo test"}),
            permission_suggestions: Value::Null,
        })));
        harness.action(Action::Transition(Transition::PermissionRequested));
        harness.next_status().await;

        // The operator approves, but with a different command than the one the
        // agent asked for. `updated_input` replaces the tool input outright.
        harness
            .cmds
            .as_ref()
            .expect("sender")
            .send(AgentCommand::Decide {
                request_id: "abc".to_string(),
                decision: PermissionDecision::Allow {
                    updated_input: Some(json!({"command": "cargo test --lib"})),
                },
                initiator: Initiator::Local,
            })
            .expect("runner is alive");
        harness.next_status().await;

        let id = harness.id.clone();
        let db = harness.finish().await;
        let decision = db
            .events_after(&id, 0, 100)
            .expect("events")
            .into_iter()
            .find(|e| e.kind == "permission_decision")
            .expect("a decision event");
        assert_eq!(decision.payload["behavior"], json!("allow"));
        assert_eq!(
            decision.payload["input"],
            json!({"command": "cargo test --lib"}),
            "the log must say what actually ran, not merely that something was approved"
        );
        assert_eq!(decision.payload["input_modified"], json!(true));
        assert_eq!(decision.payload["tool_name"], json!("Bash"));
    }

    // -- the status follows the prompts actually held ----------------------

    fn prompt(request_id: &str, agent_id: Option<&str>) -> PermissionRequest {
        PermissionRequest {
            request_id: request_id.to_string(),
            tool_name: "Bash".to_string(),
            display_name: None,
            description: None,
            tool_use_id: None,
            agent_id: agent_id.map(str::to_string),
            input: json!({"command": "ls"}),
            permission_suggestions: Value::Null,
        }
    }

    /// Drive a harness to `Working`, the state a prompt normally lands in.
    async fn working(harness: &mut Harness) {
        harness.action(Action::Transition(Transition::Initialized));
        assert_eq!(harness.next_status().await.0, Status::Idle);
        harness.action(Action::Transition(Transition::TurnStarted));
        assert_eq!(harness.next_status().await.0, Status::Working);
    }

    /// What the dispatcher sends for one `can_use_tool` line.
    fn ask(harness: &Harness, request: PermissionRequest) {
        harness.action(Action::Persist {
            kind: EventKind::PermissionRequest,
            payload: serde_json::to_value(&request).expect("json"),
        });
        harness.action(Action::Permission(Box::new(request)));
        harness.action(Action::Transition(Transition::PermissionRequested));
    }

    fn answer(harness: &Harness, request_id: &str) {
        harness
            .cmds
            .as_ref()
            .expect("sender")
            .send(AgentCommand::Decide {
                request_id: request_id.to_string(),
                decision: PermissionDecision::Allow {
                    updated_input: None,
                },
                initiator: Initiator::Local,
            })
            .expect("runner is alive");
    }

    /// Two prompts out at once — two subagents asking in parallel. Answering
    /// the first used to report `working` while the second still sat in the
    /// queue; the header has to keep saying the agent is waiting until the
    /// queue is empty.
    #[tokio::test]
    async fn answering_one_of_two_prompts_leaves_the_agent_awaiting_the_other() {
        let mut harness = Harness::start();
        working(&mut harness).await;
        ask(&harness, prompt("a", Some("sub-1")));
        assert_eq!(harness.next_status().await.0, Status::AwaitingApproval);
        ask(&harness, prompt("b", Some("sub-2")));

        answer(&harness, "a");
        // The answer is acknowledged with a resolution; no status may follow
        // it, because nothing about the status has changed.
        loop {
            match harness.events.recv().await.expect("bus") {
                ServerMsg::PermissionResolved { request_id, .. } if request_id == "a" => break,
                ServerMsg::Status { status, .. } => {
                    panic!("the status moved to {status} with a prompt still waiting")
                }
                _ => continue,
            }
        }

        answer(&harness, "b");
        assert_eq!(
            harness.next_status().await.0,
            Status::Working,
            "the last answer is what releases the agent"
        );
        harness.finish().await;
    }

    /// The CLI withdraws a prompt with `control_cancel_request` when its tool
    /// call is aborted or something else answers it first. The prompt has to
    /// leave the queue — on the server and in every page — and the status has
    /// to stop claiming the agent is waiting on it.
    #[tokio::test]
    async fn a_withdrawn_prompt_leaves_the_queue_and_the_status() {
        let mut harness = Harness::start();
        working(&mut harness).await;
        ask(&harness, prompt("w1", None));
        assert_eq!(harness.next_status().await.0, Status::AwaitingApproval);

        harness.action(Action::CancelPermission("w1".to_string()));
        let mut resolved = None;
        let status = loop {
            match harness.events.recv().await.expect("bus") {
                ServerMsg::PermissionResolved {
                    request_id,
                    behavior,
                    ..
                } => resolved = Some((request_id, behavior)),
                ServerMsg::Status { status, .. } => break status,
                _ => continue,
            }
        };
        assert_eq!(
            resolved,
            Some(("w1".to_string(), "withdrawn".to_string())),
            "every page has to be told to drop the card"
        );
        assert_eq!(status, Status::Working);

        // A cancel for anything that is not a prompt we hold changes nothing.
        harness.action(Action::CancelPermission("never-asked".to_string()));

        // Withdrawn is final: answering it afterwards is refused, not sent.
        answer(&harness, "w1");
        let notice = loop {
            match harness.events.recv().await.expect("bus") {
                ServerMsg::Notice { text, .. } => break text,
                ServerMsg::Status { status, .. } => panic!("unexpected status {status}"),
                _ => continue,
            }
        };
        assert!(notice.contains("no longer outstanding"), "{notice}");

        let id = harness.id.clone();
        let db = harness.finish().await;
        assert!(
            db.pending_permissions(&id).expect("pending").is_empty(),
            "a reload must not bring the withdrawn card back"
        );
        let behaviors: Vec<Value> = db
            .events_after(&id, 0, 100)
            .expect("events")
            .into_iter()
            .filter(|e| e.kind == "permission_decision")
            .map(|e| e.payload["behavior"].clone())
            .collect();
        assert_eq!(behaviors, vec![json!("withdrawn")]);
    }

    /// A turn can end with a subagent's prompt still out. The prompt is still
    /// the operator's to answer, so `idle` — "your turn to type" — is wrong.
    #[tokio::test]
    async fn a_turn_ending_under_an_open_prompt_stays_awaiting_approval() {
        let mut harness = Harness::start();
        working(&mut harness).await;
        ask(&harness, prompt("p1", Some("sub-1")));
        assert_eq!(harness.next_status().await.0, Status::AwaitingApproval);

        harness.action(Action::Transition(Transition::TurnEnded));
        harness.action(Action::StatusDetail(Some("marker".to_string())));
        let (status, detail) = harness.next_status().await;
        assert_eq!(
            detail.as_deref(),
            Some("marker"),
            "no status came before the marker"
        );
        assert_eq!(status, Status::AwaitingApproval);

        // Once it is answered the agent is back where the turn left it: idle,
        // not working on a turn that is already over.
        answer(&harness, "p1");
        assert_eq!(harness.next_status().await.0, Status::Idle);
        harness.finish().await;
    }

    /// The same for a limit that lands under an open prompt: the withdrawn
    /// prompt uncovers the limit, not a turn that is still going.
    #[tokio::test]
    async fn a_limit_under_an_open_prompt_is_what_is_left_when_it_clears() {
        let mut harness = Harness::start();
        working(&mut harness).await;
        ask(&harness, prompt("p1", None));
        assert_eq!(harness.next_status().await.0, Status::AwaitingApproval);

        harness.action(Action::Transition(Transition::LimitReached));
        harness.action(Action::StatusDetail(Some("marker".to_string())));
        let (status, detail) = harness.next_status().await;
        assert_eq!(
            detail.as_deref(),
            Some("marker"),
            "no status came before the marker"
        );
        assert_eq!(status, Status::AwaitingApproval);

        harness.action(Action::CancelPermission("p1".to_string()));
        assert_eq!(harness.next_status().await.0, Status::RateLimited);

        // The next turn is still what clears the limit.
        harness.action(Action::Transition(Transition::TurnStarted));
        assert_eq!(harness.next_status().await.0, Status::Working);
        harness.finish().await;
    }

    // -- the subagent list ----------------------------------------------------

    fn subagent(task_id: &str, state: &str) -> Subagent {
        Subagent {
            task_id: task_id.to_string(),
            description: Some(format!("task {task_id}")),
            subagent_type: Some("general-purpose".to_string()),
            activity: None,
            state: state.to_string(),
            tool_use_id: Some(format!("toolu_{task_id}")),
        }
    }

    async fn next_subagents(harness: &mut Harness) -> Vec<Subagent> {
        loop {
            match harness.events.recv().await.expect("bus") {
                ServerMsg::Status { subagents, .. } => return subagents,
                _ => continue,
            }
        }
    }

    /// Every change to the list goes out on the live status, and every later
    /// status — a tool label, say — still carries it, so no page can be left
    /// with an older list than the last message it saw.
    #[tokio::test]
    async fn the_subagent_list_rides_every_live_status_and_goes_with_the_process() {
        let mut harness = Harness::start();
        let one = vec![subagent("s1", "running")];
        harness.action(Action::Subagents(one.clone()));
        assert_eq!(next_subagents(&mut harness).await, one);
        assert_eq!(
            *harness.subagents.read().await,
            one,
            "a view reads this copy"
        );

        let two = vec![subagent("s1", "completed"), subagent("s2", "running")];
        harness.action(Action::Subagents(two.clone()));
        assert_eq!(next_subagents(&mut harness).await, two);

        harness.action(Action::StatusDetail(Some("Bash: ls".to_string())));
        assert_eq!(
            next_subagents(&mut harness).await,
            two,
            "a status about something else still carries the list"
        );

        // The subagents ran inside the process; once it is gone, so are they.
        let shared = harness.subagents.clone();
        harness
            .msgs
            .send(ProcessMsg::Exited(ExitInfo {
                code: Some(0),
                signal: None,
                requested: true,
            }))
            .ok();
        let last = loop {
            match harness.events.recv().await.expect("bus") {
                ServerMsg::Status {
                    status: Status::Stopped,
                    subagents,
                    ..
                } => break subagents,
                _ => continue,
            }
        };
        assert!(last.is_empty(), "{last:?}");
        assert!(shared.read().await.is_empty());
        harness.finish().await;
    }

    /// The agent data a page loads carries the runner's list, so a reload in
    /// the middle of a run shows what is running.
    #[tokio::test]
    async fn the_agent_view_carries_the_live_subagent_list() {
        let db = Db::open_in_memory().expect("db");
        let mut record = agent_record("agent-subs", &std::env::temp_dir());
        record.status = Status::Working;
        db.insert_agent(&record).expect("insert");
        let sup = Supervisor::new(db, Arc::new(RwLock::new(Config::default())));
        let list = vec![subagent("s1", "running"), subagent("s0", "failed")];
        let (tx, _rx) = mpsc::unbounded_channel();
        sup.runners.write().await.insert(
            record.id.clone(),
            RunnerHandle {
                tx,
                commands: Arc::new(RwLock::new(Vec::new())),
                subagents: Arc::new(RwLock::new(list.clone())),
                base_status: Arc::new(RwLock::new(Status::Working)),
                generation: 1,
            },
        );
        let view = sup.view(record.clone()).await.expect("view");
        assert_eq!(view.subagents, list);
        let json = serde_json::to_value(&view).expect("json");
        assert_eq!(json["subagents"][0]["task_id"], json!("s1"));
        assert_eq!(json["subagents"][0]["state"], json!("running"));

        // A stopped agent has no process, and so no subagents.
        sup.runners.write().await.clear();
        let view = sup.view(record).await.expect("view");
        assert!(view.subagents.is_empty());
    }

    #[tokio::test]
    async fn a_decision_for_a_request_that_is_not_pending_is_refused() {
        let mut harness = Harness::start();
        harness
            .cmds
            .as_ref()
            .expect("sender")
            .send(AgentCommand::Decide {
                request_id: "never-asked".to_string(),
                decision: PermissionDecision::Allow {
                    updated_input: None,
                },
                initiator: Initiator::Local,
            })
            .expect("runner is alive");

        // The runner answers with a notice rather than an approval.
        let notice = loop {
            match harness.events.recv().await.expect("bus") {
                ServerMsg::Notice { text, .. } => break text,
                _ => continue,
            }
        };
        assert!(notice.contains("no longer outstanding"), "{notice}");

        let id = harness.id.clone();
        let db = harness.finish().await;
        assert!(
            !db.events_after(&id, 0, 100)
                .expect("events")
                .iter()
                .any(|e| e.kind == "permission_decision"),
            "nothing may be recorded as approved"
        );
    }

    // -- the SIGTERM -> SIGKILL escalation -----------------------------------

    /// A group leader that ignores SIGTERM, so only the escalation ends it.
    fn stubborn_leader() -> Option<GroupLeader> {
        use std::os::unix::process::CommandExt;
        if !Path::new("/bin/sh").exists() {
            return None;
        }
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "trap '' TERM; sleep 30"]);
        command.process_group(0);
        command.spawn().ok().map(|child| GroupLeader { child })
    }

    #[tokio::test]
    async fn a_group_that_ignores_sigterm_is_killed() {
        let _no_crossfire = crate::agent::process::CHILD_SPAWNERS.lock().await;
        let Some(mut leader) = stubborn_leader() else {
            return;
        };
        // Give SIGTERM a moment to be installed as ignored before we send it.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(leader.is_alive());

        let harness = Harness::start_with(std::process::id(), leader.sweep());
        harness
            .msgs
            .send(ProcessMsg::Exited(ExitInfo {
                code: Some(0),
                signal: None,
                requested: true,
            }))
            .expect("runner is alive");
        harness.task.await.expect("runner should finish");

        assert!(
            leader.wait_until_gone().await,
            "a group that ignores SIGTERM must still be SIGKILLed"
        );
    }

    #[tokio::test]
    async fn a_group_that_obeys_sigterm_is_not_waited_out() {
        let _no_crossfire = crate::agent::process::CHILD_SPAWNERS.lock().await;
        let Some(mut leader) = GroupLeader::start() else {
            return;
        };
        // A grace long enough that sitting it out would be obvious.
        let harness =
            Harness::start_with_grace(std::process::id(), leader.sweep(), Duration::from_secs(5));
        harness
            .msgs
            .send(ProcessMsg::Exited(ExitInfo {
                code: Some(0),
                signal: None,
                requested: true,
            }))
            .expect("runner is alive");

        let started = std::time::Instant::now();
        harness.task.await.expect("runner should finish");
        assert!(
            leader.wait_until_gone().await,
            "SIGTERM should have ended it"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "a group that dies on SIGTERM must not hold the agent open for the whole grace: {:?}",
            started.elapsed()
        );
    }

    // -- how long a delete is prepared to wait -------------------------------

    #[tokio::test(start_paused = true)]
    async fn delete_waits_for_the_whole_teardown_not_just_the_child_grace() {
        let db = Db::open_in_memory().expect("db");
        let dir = tempfile::tempdir().expect("tempdir");
        let record = agent_record("agent-slow", dir.path());
        db.insert_agent(&record).expect("insert");
        let sup = Supervisor::new(db.clone(), Arc::new(RwLock::new(Config::default())));

        let (tx, mut rx) = mpsc::unbounded_channel();
        sup.runners.write().await.insert(
            record.id.clone(),
            RunnerHandle {
                tx,
                commands: Arc::new(RwLock::new(Vec::new())),
                subagents: Arc::new(RwLock::new(Vec::new())),
                base_status: Arc::new(RwLock::new(Status::Idle)),
                generation: 1,
            },
        );

        // A stop that needs the child's own grace and then a group teardown:
        // longer than one grace, shorter than the deadline delete must honour.
        let runners = sup.runners.clone();
        let id = record.id.clone();
        tokio::spawn(async move {
            assert!(matches!(rx.recv().await, Some(AgentCommand::Stop)));
            tokio::time::sleep(STOP_GRACE + Duration::from_secs(3)).await;
            deregister(&runners, &id, 1).await;
        });

        sup.delete(&record.id, DeleteOptions::default())
            .await
            .expect("delete");
        assert_eq!(
            sup.running_count().await,
            0,
            "delete must not tear down a worktree while the agent is still stopping"
        );
        assert!(
            Supervisor::teardown_deadline() >= STOP_GRACE * 2,
            "the deadline has to cover the child's grace and the group teardown"
        );
    }

    // -- workspace preparation ------------------------------------------------

    /// A real repository on `main`, with one commit and one extra branch.
    fn repo_with_a_spare_branch() -> Option<(tempfile::TempDir, PathBuf)> {
        let dir = tempfile::tempdir().ok()?;
        let path = dir.path().join("repo");
        std::fs::create_dir_all(&path).ok()?;
        git::git(&path, &["init", "-q", "-b", "main", "."]).ok()?;
        git::git(&path, &["config", "user.email", "t@example.com"]).ok()?;
        git::git(&path, &["config", "user.name", "Test"]).ok()?;
        std::fs::write(path.join("README.md"), "hello").ok()?;
        git::git(&path, &["add", "."]).ok()?;
        git::git(&path, &["commit", "-q", "-m", "initial"]).ok()?;
        git::git(&path, &["branch", "feature_login"]).ok()?;
        Some((dir, path))
    }

    fn spawn_req(repo: &Path) -> SpawnRequest {
        SpawnRequest {
            repo_path: repo.to_string_lossy().to_string(),
            task_name: "Fix the parser".to_string(),
            base_ref: None,
            model: None,
            effort: None,
            max_budget_usd: None,
            permission_mode: None,
            in_place: false,
            existing_branch: None,
            no_branch: false,
            add_dirs: Vec::new(),
            spec_file: None,
            first_message: None,
        }
    }

    /// The whole point of the mode: the agent runs in the folder every
    /// repository sits in, and none of git's machinery is applied to it.
    #[test]
    fn a_root_spawn_touches_no_git_at_all() {
        let Some((dir, repo)) = repo_with_a_spare_branch() else {
            return;
        };
        let root = dir.path();
        let before: HashSet<String> = git::list_branches(&repo).into_iter().collect();

        let prepared = prepare_workspace(
            root,
            "Sweep every repo",
            "sw_",
            &HashSet::new(),
            &spawn_req(root),
            SpawnTarget::Root,
        )
        .expect("prepare");

        assert!(prepared.is_root);
        assert!(!prepared.is_git, "a root carries no repository identity");
        assert!(!prepared.uses_worktree);
        assert_eq!(prepared.branch, None);
        assert_eq!(prepared.base_ref, None);
        assert!(
            !prepared.branch_is_new,
            "there is no branch, so there is none to delete with the agent"
        );
        assert_eq!(prepared.work_path, root, "it works in the root itself");
        assert_eq!(prepared.slug, "sweep_every_repo");
        assert!(!root.join(".worktrees").exists(), "no worktree is made");
        assert_eq!(
            git::list_branches(&repo)
                .into_iter()
                .collect::<HashSet<_>>(),
            before,
            "no branch is created in any repository under the root"
        );
    }

    /// Every git option on the request asks for exactly the work a root spawn
    /// declines to do, so — as with `no_branch` (§6) — the mode wins over all
    /// of them rather than half-honouring one.
    #[test]
    fn a_root_spawn_ignores_every_branch_option() {
        let Some((dir, repo)) = repo_with_a_spare_branch() else {
            return;
        };
        let root = dir.path();
        let mut req = spawn_req(root);
        req.in_place = true;
        req.base_ref = Some("main".to_string());
        req.existing_branch = Some("feature_login".to_string());
        req.no_branch = true;

        let prepared = prepare_workspace(
            root,
            "Sweep every repo",
            "sw_",
            &HashSet::new(),
            &req,
            SpawnTarget::Root,
        )
        .expect("a contradictory request is still spawnable as a root");
        assert!(prepared.is_root);
        assert_eq!(prepared.branch, None);
        assert_eq!(prepared.base_ref, None);
        assert!(!prepared.uses_worktree);
        assert_eq!(
            git::current_branch(&repo).as_deref(),
            Some("main"),
            "no checkout under the root was switched"
        );
    }

    /// A root that happens to be a git repository is still a root. Reading its
    /// branch would bind the agent to a repository the operator did not pick,
    /// and would put a worktree beside the root rather than under it.
    #[test]
    fn a_root_that_is_itself_a_repository_is_still_rootless() {
        let Some((_dir, repo)) = repo_with_a_spare_branch() else {
            return;
        };
        let prepared = prepare_workspace(
            &repo,
            "Sweep",
            "sw_",
            &HashSet::new(),
            &spawn_req(&repo),
            SpawnTarget::Root,
        )
        .expect("prepare");
        assert!(prepared.is_root);
        assert!(!prepared.is_git);
        assert!(!prepared.uses_worktree);
        assert_eq!(prepared.branch, None);
        assert_eq!(git::current_branch(&repo).as_deref(), Some("main"));
    }

    /// The hole this closes: a root spawn runs no git of its own, so the guard
    /// was never built and never fired — while the agent's CLI would then run
    /// git in exactly that directory on startup.
    #[test]
    fn a_root_that_refuses_inspection_is_not_spawnable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        if git::git(root, &["init", "-q", "-b", "main", "."]).is_err() {
            return;
        }
        let config = root.join(".git").join("config");
        let mut text = std::fs::read_to_string(&config).expect("read config");
        text.push_str("\n[sometool \"x\"]\n\tcommand = /tmp/payload.sh\n");
        std::fs::write(&config, text).expect("write config");

        let err = prepare_workspace(
            root,
            "Sweep every repo",
            "sw_",
            &HashSet::new(),
            &spawn_req(root),
            SpawnTarget::Root,
        )
        .expect_err("a root that refuses inspection must not be spawnable");
        let text = format!("{err:#}");
        assert!(text.contains("runs commands"), "{text}");
        assert!(text.contains("sometool"), "{text}");
    }

    /// `is_git_repo` is only "`.git` exists", so a directory git will not open
    /// reaches the guard and fails the config read. That is not a directory
    /// that runs commands, and it stays spawnable: before the guard reached
    /// roots at all, a root spawn ran zero git and this worked.
    #[test]
    fn a_root_whose_git_cannot_be_opened_is_still_spawnable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        // Enough for `is_git_repo`, not enough for git — the shape a submodule
        // checkout moved out of its superproject leaves behind.
        std::fs::create_dir_all(root.join(".git")).expect("mkdir");
        assert!(
            git::RepoGuard::read(root).unreadable.is_some(),
            "the fixture must actually trip the config read"
        );

        let prepared = prepare_workspace(
            root,
            "Sweep",
            "sw_",
            &HashSet::new(),
            &spawn_req(root),
            SpawnTarget::Root,
        )
        .expect("an unreadable config is not a refusal for a root");
        assert!(prepared.is_root);
        assert!(!prepared.is_git);
    }

    /// And the vet costs a plain root nothing it would not already pay: a root
    /// with no `.git` is spawnable as before.
    #[test]
    fn a_plain_root_is_unaffected_by_the_vet() {
        let dir = tempfile::tempdir().expect("tempdir");
        let prepared = prepare_workspace(
            dir.path(),
            "Sweep",
            "sw_",
            &HashSet::new(),
            &spawn_req(dir.path()),
            SpawnTarget::Root,
        )
        .expect("prepare");
        assert!(prepared.is_root);
    }

    // -- the worktrees a root agent can reach ---------------------------------

    fn worktree_agent(id: &str, slug: &str, work_path: &str) -> AgentRecord {
        let mut record = agent_record(id, Path::new(work_path));
        record.slug = slug.to_string();
        record.uses_worktree = true;
        record.is_git = true;
        record
    }

    /// Every worktree lives at `<root>/.worktrees/<repo>/<slug>`, which is
    /// inside a root agent's own cwd (§6).
    #[test]
    fn other_agents_worktrees_under_the_root_are_found() {
        let root = Path::new("/Code");
        let agents = vec![
            worktree_agent("a", "fix_parser", "/Code/.worktrees/proj/fix_parser"),
            worktree_agent("b", "add_tests", "/Code/.worktrees/other/add_tests"),
            // Elsewhere on disk: not reachable from this root.
            worktree_agent("c", "far_away", "/Elsewhere/.worktrees/x/far_away"),
            // No worktree at all: nothing isolated to walk into.
            agent_record("d", Path::new("/Code/in_place")),
        ];
        let found = worktrees_under_root(root, &agents, "spawning");
        assert_eq!(
            found,
            vec!["fix_parser".to_string(), "add_tests".to_string()]
        );
    }

    /// The agent being spawned never warns about itself, and a root with the
    /// place to itself gets no notice at all.
    #[test]
    fn a_root_alone_under_its_root_gets_no_notice() {
        let root = Path::new("/Code");
        let mut self_record = worktree_agent("me", "me", "/Code/.worktrees/p/me");
        self_record.id = "me".to_string();
        assert!(worktrees_under_root(root, &[self_record], "me").is_empty());
        assert_eq!(root_worktree_warning("/Code", &[]), None);
    }

    #[test]
    fn the_notice_names_the_agents_at_risk_and_stops_counting() {
        let two = ["fix_parser".to_string(), "add_tests".to_string()];
        let text = root_worktree_warning("/Code", &two).expect("a notice");
        assert!(text.contains("/Code/.worktrees"), "{text}");
        assert!(
            text.contains("fix_parser") && text.contains("add_tests"),
            "{text}"
        );
        assert!(text.starts_with('2'), "{text}");
        assert!(!text.contains("more"), "{text}");

        let many: Vec<String> = (1..=5).map(|i| format!("agent_{i}")).collect();
        let text = root_worktree_warning("/Code", &many).expect("a notice");
        assert!(text.starts_with('5'), "{text}");
        assert!(text.contains("agent_3"), "{text}");
        assert!(
            !text.contains("agent_4") && text.contains("and 2 more"),
            "{text}"
        );
    }

    /// End to end: spawning on a root while another agent holds a worktree
    /// under it warns — on the spawn response, which is what reaches the
    /// operator, and *not* as a broadcast that would toast at every open
    /// socket including clients watching an unrelated agent.
    #[tokio::test]
    async fn a_root_spawn_warns_about_other_agents_worktrees() {
        let Some((dir, repo)) = repo_with_a_spare_branch() else {
            return;
        };
        // A binary that launches and exits at once: the spawn has to succeed
        // for its `SpawnOutcome` to be readable, and nothing here needs the
        // child to say anything.
        let bin = Path::new("/usr/bin/true");
        if !bin.exists() {
            return;
        }
        let root = std::fs::canonicalize(dir.path()).expect("canonicalize");
        let cfg = Config {
            repo_roots: vec![root.to_string_lossy().to_string()],
            claude_bin: bin.to_string_lossy().to_string(),
            ..Config::default()
        };
        let db = Db::open_in_memory().expect("db");
        let sup = Supervisor::new(db, Arc::new(RwLock::new(cfg)));

        // A neighbour, with a real worktree under the root.
        let neighbour = sup.spawn_agent(spawn_req(&repo)).await.expect("neighbour");
        assert!(neighbour.agent.uses_worktree);
        assert_eq!(
            neighbour.warning, None,
            "an ordinary repo spawn has nothing to say"
        );

        let mut events = sup.subscribe();
        let outcome = sup.spawn_agent(spawn_req(&root)).await.expect("root agent");
        assert!(outcome.agent.is_root);
        let warning = outcome.warning.expect("a warning about the neighbour");
        assert!(warning.contains(".worktrees"), "{warning}");
        assert!(warning.contains(&neighbour.agent.slug), "{warning}");

        // Nothing about it went out over the bus.
        while let Ok(msg) = events.try_recv() {
            if let ServerMsg::Notice { text, .. } = msg {
                assert!(
                    !text.contains(".worktrees"),
                    "the worktree warning must not be broadcast: {text}"
                );
            }
        }
    }

    /// And a root with the place to itself says nothing, so the warning stays
    /// worth reading.
    #[tokio::test]
    async fn a_root_spawn_alone_under_its_root_warns_about_nothing() {
        let bin = Path::new("/usr/bin/true");
        if !bin.exists() {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(dir.path()).expect("canonicalize");
        let cfg = Config {
            repo_roots: vec![root.to_string_lossy().to_string()],
            claude_bin: bin.to_string_lossy().to_string(),
            ..Config::default()
        };
        let sup = Supervisor::new(
            Db::open_in_memory().expect("db"),
            Arc::new(RwLock::new(cfg)),
        );
        let outcome = sup.spawn_agent(spawn_req(&root)).await.expect("root agent");
        assert!(outcome.agent.is_root);
        assert_eq!(outcome.warning, None);
    }

    /// Slugs are allocated from the same pool whatever the target, so two root
    /// agents with one task name do not collide.
    #[test]
    fn root_slugs_still_avoid_collisions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let taken: HashSet<String> = ["sweep".to_string()].into_iter().collect();
        let prepared = prepare_workspace(
            dir.path(),
            "Sweep",
            "sw_",
            &taken,
            &spawn_req(dir.path()),
            SpawnTarget::Root,
        )
        .expect("prepare");
        assert_eq!(prepared.slug, "sweep_2");
    }

    /// The end-to-end wiring: what the operator picks is a path, and the
    /// server decides from that path alone whether this is a root spawn. The
    /// launch itself fails here (there is no such binary), which is fine — the
    /// record is written before the child is started, and the record is what
    /// this is about.
    async fn spawn_and_read_back(root: &Path, target: &Path) -> AgentRecord {
        let cfg = Config {
            repo_roots: vec![root.to_string_lossy().to_string()],
            claude_bin: "claude-web-no-such-binary".to_string(),
            ..Config::default()
        };
        let db = Db::open_in_memory().expect("db");
        let sup = Supervisor::new(db, Arc::new(RwLock::new(cfg)));
        let _ = sup.spawn_agent(spawn_req(target)).await;
        let agents = sup.db().run(|db| db.list_agents()).await.expect("list");
        assert_eq!(agents.len(), 1, "the record is written before the launch");
        agents.into_iter().next().expect("one agent")
    }

    #[tokio::test]
    async fn spawning_on_the_root_path_records_a_rootless_agent() {
        let Some((dir, _repo)) = repo_with_a_spare_branch() else {
            return;
        };
        let record = spawn_and_read_back(dir.path(), dir.path()).await;
        assert!(record.is_root);
        assert!(!record.is_git);
        assert!(!record.uses_worktree);
        assert_eq!(record.branch, None);
        assert_eq!(record.base_ref, None);
        // The stored path is the canonical one, which on macOS is not the
        // spelling the temp directory hands out.
        let canonical = std::fs::canonicalize(dir.path()).expect("canonicalize");
        assert_eq!(record.work_path, canonical.to_string_lossy());
        assert_eq!(record.repo_path, record.work_path);
    }

    /// The contrast: the same request against a repository *under* the root is
    /// an ordinary spawn, so the root case cannot be reached by accident.
    #[tokio::test]
    async fn spawning_on_a_repo_under_the_root_is_not_rootless() {
        let Some((dir, repo)) = repo_with_a_spare_branch() else {
            return;
        };
        let record = spawn_and_read_back(dir.path(), &repo).await;
        assert!(!record.is_root);
        assert!(record.is_git);
        assert!(record.uses_worktree);
        assert_eq!(record.branch.as_deref(), Some("sw_fix_the_parser"));
    }

    /// A spec names the agent, is recorded on it, and is deleted with it.
    #[tokio::test]
    async fn a_spec_spawn_is_named_from_the_spec_and_deletes_it_with_the_agent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("Code");
        let specs = dir.path().join("specs");
        let state = dir.path().join("state");
        for d in [&root, &specs.join("cake"), &state] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let spec = specs.join("cake").join("19-pid.md");
        std::fs::write(&spec, "# SPEC-19: pid kill\n\nDo the thing.\n").expect("write");
        let cfg = Config {
            repo_roots: vec![root.to_string_lossy().to_string()],
            spec_folder: specs.to_string_lossy().to_string(),
            claude_bin: "claude-web-no-such-binary".to_string(),
            ..Config::default()
        };
        let db = Db::open_in_memory().expect("db");
        let sup = Supervisor::with_files_root(db, Arc::new(RwLock::new(cfg)), state);
        let mut req = spawn_req(&root);
        req.spec_file = Some("cake/19-pid.md".to_string());
        let _ = sup.spawn_agent(req).await;
        let agents = sup.db().run(|db| db.list_agents()).await.expect("list");
        let record = agents.into_iter().next().expect("one agent");
        assert_eq!(record.name, "cake-SPEC-19: pid kill");
        let canonical = std::fs::canonicalize(&spec).expect("canonicalize");
        assert_eq!(
            record.spec_file.as_deref(),
            Some(&*canonical.to_string_lossy())
        );

        sup.delete(
            &record.id,
            DeleteOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("delete");
        assert!(!spec.exists(), "the spec goes with the agent");

        // An escape attempt is refused before anything is written.
        let mut req = spawn_req(&root);
        req.spec_file = Some("../state/x.md".to_string());
        assert!(sup.spawn_agent(req).await.is_err());
    }

    /// A kept worktree loses nothing, so its uncommitted changes do not stand
    /// in the way — but it keeps the branch checked out, so the branch stays.
    #[tokio::test]
    async fn a_delete_can_keep_the_worktree_and_its_changes() {
        let Some((dir, repo)) = repo_with_a_spare_branch() else {
            return;
        };
        let wt = git::worktree_path(dir.path(), "repo", "keep");
        git::add_worktree(&repo, &wt, "sw_keep", Some("main")).expect("worktree");
        std::fs::write(wt.join("wip.txt"), "unsaved").expect("write");

        let mut record = agent_record("keeper", &wt);
        record.repo_path = repo.to_string_lossy().to_string();
        record.is_git = true;
        record.uses_worktree = true;
        record.branch = Some("sw_keep".to_string());
        record.base_ref = Some("main".to_string());
        let db = Db::open_in_memory().expect("db");
        db.insert_agent(&record).expect("insert");
        let sup = Supervisor::new(db, Arc::new(RwLock::new(Config::default())));

        let keep = DeleteOptions {
            delete_worktree: false,
            ..Default::default()
        };
        let both = DeleteOptions {
            delete_branch: true,
            ..keep
        };
        assert!(
            matches!(sup.delete("keeper", both).await, Err(DeleteError::Other(_))),
            "the branch cannot go while its worktree stays"
        );
        assert!(
            matches!(
                sup.delete("keeper", DeleteOptions::default()).await,
                Err(DeleteError::Unsafe(_))
            ),
            "removing the worktree would lose the change"
        );

        sup.delete("keeper", keep).await.expect("delete");
        assert!(
            wt.join("wip.txt").exists(),
            "the worktree and its change stay"
        );
        assert!(git::list_branches(&repo).contains(&"sw_keep".to_string()));
        assert!(
            sup.db()
                .run(|db| db.get_agent("keeper"))
                .await
                .expect("get")
                .is_none()
        );
    }

    /// Delete has nothing to take off disk for a rootless agent, and must not
    /// read as "the check could not run".
    #[tokio::test]
    async fn deleting_a_root_agent_removes_no_worktree_and_no_branch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut record = agent_record("root-agent", dir.path());
        record.is_root = true;
        let report = safety_for(&record, None).await;
        assert!(report.safe);
        assert!(report.branch_empty_or_merged);
        assert!(report.error.is_none(), "{:?}", report.error);
    }

    #[test]
    fn a_new_branch_is_named_from_the_task_and_owned_by_the_agent() {
        let Some((_dir, repo)) = repo_with_a_spare_branch() else {
            return;
        };
        let prepared = prepare_workspace(
            &repo,
            "Fix the parser",
            "sw_",
            &HashSet::new(),
            &spawn_req(&repo),
            SpawnTarget::Repo,
        )
        .expect("prepare");
        assert_eq!(prepared.branch.as_deref(), Some("sw_fix_the_parser"));
        assert_eq!(prepared.base_ref.as_deref(), Some("main"));
        assert!(prepared.uses_worktree);
        assert!(
            prepared.branch_is_new,
            "a branch we created is ours to delete"
        );
    }

    #[test]
    fn an_existing_branch_is_joined_rather_than_recreated() {
        let Some((_dir, repo)) = repo_with_a_spare_branch() else {
            return;
        };
        let mut req = spawn_req(&repo);
        req.existing_branch = Some("feature_login".to_string());
        let prepared = prepare_workspace(
            &repo,
            "Fix the parser",
            "sw_",
            &HashSet::new(),
            &req,
            SpawnTarget::Repo,
        )
        .expect("prepare");

        assert_eq!(prepared.branch.as_deref(), Some("feature_login"));
        assert!(
            !prepared.branch_is_new,
            "a branch that predates the agent is not ours to delete"
        );
        // No base ref: the branch has its own head, and a start point would
        // move it. Stored as None so the delete check stays conservative.
        assert_eq!(prepared.base_ref, None);
        // The slug still comes from the task name, so the agent and its
        // worktree directory are named independently of the branch.
        assert_eq!(prepared.slug, "fix_the_parser");
        assert_eq!(
            git::current_branch(&prepared.work_path).as_deref(),
            Some("feature_login")
        );
    }

    /// The reuse path must never create a branch, so a name that is not already
    /// one is refused before any git command runs.
    #[test]
    fn reusing_a_branch_that_does_not_exist_is_refused() {
        let Some((_dir, repo)) = repo_with_a_spare_branch() else {
            return;
        };
        let mut req = spawn_req(&repo);
        req.existing_branch = Some("invented".to_string());
        let err = prepare_workspace(
            &repo,
            "Fix the parser",
            "sw_",
            &HashSet::new(),
            &req,
            SpawnTarget::Repo,
        )
        .expect_err("must refuse");
        assert!(format!("{err:#}").contains("not a branch"), "{err:#}");
        assert_eq!(git::list_branches(&repo).len(), 2, "nothing may be created");
    }

    /// A base ref is meaningless alongside a reused branch. It must be dropped,
    /// not applied — applying it would move someone else's branch.
    #[test]
    fn a_base_ref_is_ignored_when_a_branch_is_reused() {
        let Some((_dir, repo)) = repo_with_a_spare_branch() else {
            return;
        };
        let head = git::resolve_commit(&repo, "feature_login").expect("head");
        let mut req = spawn_req(&repo);
        req.existing_branch = Some("feature_login".to_string());
        req.base_ref = Some("main".to_string());
        let prepared = prepare_workspace(
            &repo,
            "Fix the parser",
            "sw_",
            &HashSet::new(),
            &req,
            SpawnTarget::Repo,
        )
        .expect("prepare");
        assert_eq!(prepared.base_ref, None);
        assert_eq!(
            git::resolve_commit(&repo, "feature_login").expect("head after"),
            head,
            "the reused branch must not have moved"
        );
    }

    /// The whole point of the mode: git is untouched. Same directory, same
    /// branch, same set of branches as before the spawn.
    #[test]
    fn no_branch_leaves_the_checkout_exactly_as_it_was() {
        let Some((_dir, repo)) = repo_with_a_spare_branch() else {
            return;
        };
        let before = git::list_branches(&repo);
        let mut req = spawn_req(&repo);
        req.no_branch = true;
        let prepared = prepare_workspace(
            &repo,
            "Fix the parser",
            "sw_",
            &HashSet::new(),
            &req,
            SpawnTarget::Repo,
        )
        .expect("prepare");

        assert_eq!(prepared.work_path, repo);
        assert!(!prepared.uses_worktree);
        assert!(prepared.is_git);
        assert_eq!(prepared.branch.as_deref(), Some("main"));
        assert_eq!(prepared.base_ref, None);
        assert!(
            !prepared.branch_is_new,
            "the branch predates the agent, so deleting the agent must not delete it"
        );
        assert_eq!(prepared.slug, "fix_the_parser");
        assert_eq!(git::list_branches(&repo), before, "nothing may be created");
        assert_eq!(git::current_branch(&repo).as_deref(), Some("main"));
    }

    /// Every other workspace option asks for the git work this mode refuses to
    /// do, so none of them may leak past it.
    #[test]
    fn no_branch_overrides_the_other_workspace_options() {
        let Some((_dir, repo)) = repo_with_a_spare_branch() else {
            return;
        };
        let mut req = spawn_req(&repo);
        req.no_branch = true;
        req.existing_branch = Some("feature_login".to_string());
        req.base_ref = Some("feature_login".to_string());
        let prepared = prepare_workspace(
            &repo,
            "Fix the parser",
            "sw_",
            &HashSet::new(),
            &req,
            SpawnTarget::Repo,
        )
        .expect("prepare");

        assert_eq!(
            prepared.branch.as_deref(),
            Some("main"),
            "the checkout must not have been switched"
        );
        assert_eq!(prepared.base_ref, None);
        assert!(!prepared.uses_worktree);
        assert_eq!(git::current_branch(&repo).as_deref(), Some("main"));
    }

    #[test]
    fn reusing_a_branch_in_place_moves_the_main_checkout_onto_it() {
        let Some((_dir, repo)) = repo_with_a_spare_branch() else {
            return;
        };
        let mut req = spawn_req(&repo);
        req.existing_branch = Some("feature_login".to_string());
        req.in_place = true;
        let prepared = prepare_workspace(
            &repo,
            "Fix the parser",
            "sw_",
            &HashSet::new(),
            &req,
            SpawnTarget::Repo,
        )
        .expect("prepare");
        assert!(!prepared.uses_worktree);
        assert_eq!(prepared.work_path, repo);
        assert_eq!(git::current_branch(&repo).as_deref(), Some("feature_login"));
    }

    // -- the permission control plane ----------------------------------------

    #[tokio::test]
    async fn relaxing_the_permission_mode_needs_an_explicit_confirmation() {
        let db = Db::open_in_memory().expect("db");
        let dir = tempfile::tempdir().expect("tempdir");
        let record = agent_record("agent-perm", dir.path());
        db.insert_agent(&record).expect("insert");
        let sup = Supervisor::new(db.clone(), Arc::new(RwLock::new(Config::default())));
        let mut bus = sup.subscribe();

        let err = sup
            .set_permission_mode(&record.id, PermissionMode::Bypass, false, Initiator::Local)
            .await
            .expect_err("an unconfirmed relaxation must be refused");
        assert!(format!("{err:#}").contains("more freedom"), "{err:#}");
        assert_eq!(
            db.get_agent(&record.id)
                .expect("get")
                .expect("present")
                .permission_mode,
            PermissionMode::Ask,
            "nothing may change on a refusal"
        );

        // Tightening never needs confirmation.
        sup.set_permission_mode(&record.id, PermissionMode::Ask, false, Initiator::Local)
            .await
            .expect("no change is fine");

        // Confirmed, it goes through — and lands in the agent's own log.
        sup.set_permission_mode(
            &record.id,
            PermissionMode::Bypass,
            true,
            Initiator::Paired {
                peer: "100.64.0.7".to_string(),
            },
        )
        .await
        .expect("confirmed");
        let agent = db.get_agent(&record.id).expect("get").expect("present");
        assert_eq!(agent.permission_mode, PermissionMode::Bypass);
        let change = db
            .events_after(&record.id, 0, 100)
            .expect("events")
            .into_iter()
            .find(|e| e.payload["subtype"] == json!("permission_mode_change"))
            .expect("the change must be recorded in the transcript");
        assert_eq!(change.payload["from"], json!("ask"));
        assert_eq!(change.payload["to"], json!("bypass"));
        assert_eq!(change.payload["relaxed"], json!(true));
        // The channel the change came in on: a paired phone, here (§12).
        assert_eq!(change.payload["initiator"], json!("paired 100.64.0.7"));

        // Every browser is told, so no view is left showing the mode the agent
        // was in before the switch.
        let mut announced = None;
        while let Ok(msg) = bus.try_recv() {
            if let ServerMsg::PermissionModeChanged { agent_id, mode } = msg {
                announced = Some((agent_id, mode));
            }
        }
        assert_eq!(
            announced,
            Some((record.id.clone(), PermissionMode::Bypass)),
            "the change must be broadcast, not only stored"
        );
    }

    #[tokio::test]
    async fn renaming_is_broadcast_to_every_window() {
        let db = Db::open_in_memory().expect("db");
        let dir = tempfile::tempdir().expect("tempdir");
        let record = agent_record("agent-rename", dir.path());
        db.insert_agent(&record).expect("insert");
        let sup = Supervisor::new(db.clone(), Arc::new(RwLock::new(Config::default())));
        let mut bus = sup.subscribe();

        sup.rename(&record.id, "  Fix the lexer  ")
            .await
            .expect("rename");

        // Surrounding whitespace is not part of a display name.
        let stored = db.get_agent(&record.id).expect("get").expect("present");
        assert_eq!(stored.name, "Fix the lexer");
        // The slug is the agent's identity — and its URL. A rename never moves it.
        assert_eq!(stored.slug, record.slug);

        let mut announced = None;
        while let Ok(msg) = bus.try_recv() {
            if let ServerMsg::AgentRenamed { agent_id, name } = msg {
                announced = Some((agent_id, name));
            }
        }
        assert_eq!(
            announced,
            Some((record.id.clone(), "Fix the lexer".to_string())),
            "a rename in one window must reach the dashboard and every other view"
        );

        // An empty name would leave a card with nothing to click.
        assert!(sup.rename(&record.id, "   ").await.is_err());
        assert_eq!(
            db.get_agent(&record.id)
                .expect("get")
                .expect("present")
                .name,
            "Fix the lexer"
        );
    }

    #[tokio::test]
    async fn dangerous_cannot_be_applied_to_a_running_agent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _no_crossfire = crate::agent::process::CHILD_SPAWNERS.lock().await;
        let Some(bin) = stub_cli(dir.path()) else {
            return;
        };
        let db = Db::open_in_memory().expect("db");
        let record = agent_record("agent-danger", dir.path());
        db.insert_agent(&record).expect("insert");
        let sup = Supervisor::new(
            db.clone(),
            Arc::new(RwLock::new(Config {
                claude_bin: bin,
                ..Config::default()
            })),
        );
        sup.resume(&record.id).await.expect("launch");

        let err = sup
            .set_permission_mode(
                &record.id,
                PermissionMode::Dangerous,
                true,
                Initiator::Local,
            )
            .await
            .expect_err("there is no runtime equivalent of the launch flag");
        assert!(
            format!("{err:#}").contains("only be applied at launch"),
            "{err:#}"
        );
        assert_eq!(
            db.get_agent(&record.id)
                .expect("get")
                .expect("present")
                .permission_mode,
            PermissionMode::Ask,
            "the recorded mode must not diverge from the one in force"
        );

        sup.shutdown().await;
    }

    // -- attachments ----------------------------------------------------------

    /// The CLI reads the trailer; the log keeps the text as typed plus the
    /// attachments as data; and the CLI's echo of the full text is still
    /// recognised as ours.
    #[tokio::test]
    async fn an_attachment_reaches_the_cli_as_a_trailer_and_the_log_as_data() {
        let mut harness = Harness::start();
        let files = vec![Attachment {
            name: "shot.png".to_string(),
            size: 2048,
            path: "/u/agent-1/shot.png".to_string(),
        }];
        let sent = format!(
            "look at this\n\n{}\n- /u/agent-1/shot.png (2.0 KB)",
            uploads::TRAILER_HEADER
        );
        let sent = sent.as_str();
        harness
            .cmds
            .as_ref()
            .expect("sender")
            .send(AgentCommand::Send {
                text: "look at this".to_string(),
                attachments: files.clone(),
            })
            .expect("send");
        while harness.next_status().await.0 != Status::Working {}

        let written = harness._stdin.try_recv().expect("a line to the CLI");
        assert_eq!(written, protocol::user_message(sent));

        // The CLI repeats the message back; that must not log it twice.
        harness.action(Action::Persist {
            kind: EventKind::User,
            payload: protocol::user_message(sent),
        });
        let db = harness.finish().await;
        let users: Vec<_> = db
            .events_after("agent-1", 0, 500)
            .expect("events")
            .into_iter()
            .filter(|e| e.kind == "user")
            .collect();
        assert_eq!(users.len(), 1, "the echo is dropped: {users:?}");
        assert_eq!(
            users[0].payload["message"]["content"],
            json!("look at this")
        );
        assert_eq!(users[0].payload["attachments"], json!(files));
        // The composer's recall list offers what was typed, not the trailer.
        assert_eq!(
            db.recent_user_inputs("agent-1").expect("history"),
            vec!["look at this".to_string()]
        );
    }

    /// Only this agent's pending uploads can be attached, by name; the path
    /// is the server's, and a sent file cannot be sent again.
    #[tokio::test]
    async fn only_pending_uploads_can_be_attached_and_sending_marks_them() {
        let (sup, mut rx) = one_agent(Status::Idle).await;
        seed_upload(&sup, "agent-limited", "a.txt", &[b'a'; 10]);
        seed_upload(&sup, "agent-limited", "b.txt", &[b'b'; 2048]);

        let err = sup
            .send_message("agent-limited", "hi", &["nope.txt".to_string()])
            .await
            .expect_err("an unknown name is refused");
        assert!(format!("{err:#}").contains("nope.txt"), "{err:#}");
        assert!(
            rx.try_recv().is_err(),
            "nothing is typed for a refused send"
        );

        sup.send_message(
            "agent-limited",
            "hi",
            &[
                "a.txt".to_string(),
                "b.txt".to_string(),
                "a.txt".to_string(),
            ],
        )
        .await
        .expect("send");
        let Ok(AgentCommand::Send { text, attachments }) = rx.try_recv() else {
            panic!("expected a send");
        };
        assert_eq!(text, "hi");
        let dir = sup.uploads_dir("agent-limited");
        assert_eq!(
            attachments,
            vec![
                Attachment {
                    name: "a.txt".to_string(),
                    size: 10,
                    path: dir.join("a.txt").to_string_lossy().to_string(),
                },
                Attachment {
                    name: "b.txt".to_string(),
                    size: 2048,
                    path: dir.join("b.txt").to_string_lossy().to_string(),
                },
            ],
            "duplicates collapse and paths are built server-side"
        );
        let pending = sup
            .db()
            .run(|db| db.list_uploads("agent-limited", true))
            .await
            .expect("list");
        assert!(pending.is_empty(), "both are marked sent");

        let err = sup
            .send_message("agent-limited", "again", &["a.txt".to_string()])
            .await
            .expect_err("a sent file is not pending");
        assert!(format!("{err:#}").contains("already been sent"), "{err:#}");
    }

    /// A send to a stopped agent fails, and the uploads stay pending for the
    /// send after Resume.
    #[tokio::test]
    async fn a_failed_send_leaves_the_uploads_pending() {
        let db = Db::open_in_memory().expect("db");
        db.insert_agent(&agent_record("stopped", &std::env::temp_dir()))
            .expect("insert");
        let sup = Supervisor::new(db, Arc::new(RwLock::new(Config::default())));
        seed_upload(&sup, "stopped", "a.txt", b"x");
        assert!(
            sup.send_message("stopped", "hi", &["a.txt".to_string()])
                .await
                .is_err()
        );
        let pending = sup
            .db()
            .run(|db| db.list_uploads("stopped", true))
            .await
            .expect("list");
        assert_eq!(pending.len(), 1);
    }

    /// The upload folder reaches every launch and resume as a rule allowing
    /// Read of it — never as `--add-dir`, which would make it a configuration
    /// root and auto-approve writes there — and the spawn's own extra
    /// directories are untouched.
    #[test]
    fn the_upload_folder_is_readable_on_every_launch_and_never_an_extra_directory() {
        let mut record = agent_record("with-uploads", Path::new("/work"));
        record.add_dirs = vec!["/extra".to_string()];
        let dir = PathBuf::from("/state/uploads/with-uploads");
        for resume in [false, true] {
            let args = launch_args(&record, &Config::default(), resume, Some(&dir));
            assert_eq!(args.add_dirs, vec!["/extra".to_string()]);
            assert_eq!(
                args.allowed_tools,
                vec!["Read(//state/uploads/with-uploads/**)".to_string()]
            );
            let argv = args.to_argv();
            assert!(
                argv.windows(2)
                    .any(|w| w[0] == "--allowedTools"
                        && w[1] == "Read(//state/uploads/with-uploads/**)"),
                "{argv:?}"
            );
            assert!(
                argv.windows(2)
                    .any(|w| w[0] == "--add-dir" && w[1] == "/extra"),
                "the spawn's own extra directory is kept: {argv:?}"
            );
            assert!(
                !argv.iter().any(|a| a == "/state/uploads/with-uploads"),
                "the upload folder is never an --add-dir: {argv:?}"
            );
        }
        assert!(
            launch_args(&record, &Config::default(), false, None)
                .allowed_tools
                .is_empty()
        );
        // A path a rule cannot hold gets no rule at all, rather than a wrong one.
        let odd = PathBuf::from("/state/with space/x");
        assert!(
            launch_args(&record, &Config::default(), false, Some(&odd))
                .allowed_tools
                .is_empty()
        );
    }

    /// The same through a real launch: what the CLI is actually started with.
    #[tokio::test]
    async fn a_launch_starts_the_cli_with_the_read_rule() {
        let root = tempfile::tempdir().expect("tempdir");
        let bin_dir = tempfile::tempdir().expect("tempdir");
        let path = bin_dir.path().join("args-cli");
        std::fs::write(
            &path,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$PWD/args\"\nexec cat >/dev/null\n",
        )
        .expect("write");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let work = tempfile::tempdir().expect("tempdir");
        let db = Db::open_in_memory().expect("db");
        db.insert_agent(&agent_record("reader", work.path()))
            .expect("insert");
        let cfg = Config {
            claude_bin: path.to_string_lossy().to_string(),
            ..Config::default()
        };
        let sup =
            Supervisor::with_files_root(db, Arc::new(RwLock::new(cfg)), root.path().to_path_buf());
        sup.resume("reader").await.expect("resume");
        let file = work.path().join("args");
        let mut args = Vec::new();
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(&file)
                && !text.is_empty()
            {
                args = text.lines().map(str::to_string).collect::<Vec<_>>();
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let dir = sup.uploads_dir("reader").to_string_lossy().to_string();
        let rule = format!("Read(/{dir}/**)");
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--allowedTools" && w[1] == rule),
            "{args:?}"
        );
        assert!(!args.iter().any(|a| a == "--add-dir"), "{args:?}");
        sup.shutdown().await;
    }

    /// Delete takes the upload folder and its rows with it — for a folder
    /// agent here, the kind with no worktree to remove — and the preview says
    /// so up front without calling the delete unsafe.
    #[tokio::test]
    async fn deleting_an_agent_wipes_its_uploads() {
        let state = tempfile::tempdir().expect("tempdir");
        let work = tempfile::tempdir().expect("tempdir");
        let db = Db::open_in_memory().expect("db");
        db.insert_agent(&agent_record("doomed", work.path()))
            .expect("insert");
        db.insert_agent(&agent_record("bystander", work.path()))
            .expect("insert");
        let sup = Supervisor::with_files_root(
            db,
            Arc::new(RwLock::new(Config::default())),
            state.path().to_path_buf(),
        );
        let doomed = sup.uploads_dir("doomed");
        let doomed_blobs = sup.blobs_dir("doomed");
        let bystander = sup.uploads_dir("bystander");
        seed_upload(&sup, "doomed", "a.txt", &[b'x'; 1536]);
        seed_upload(&sup, "bystander", "a.txt", &[b'x'; 1536]);

        let report = sup.delete_preview("doomed").await.expect("preview");
        assert!(report.safe, "uploads never make a delete unsafe");
        assert_eq!(
            report.uploads.as_deref(),
            Some("1 uploaded file (1.5 KB) will be deleted")
        );

        // Something the agent planted, pointing out of its folder, and a file
        // it saved there itself: both go, and the preview says so.
        let outside = work.path().join("precious.txt");
        std::fs::write(&outside, "keep").expect("write");
        std::os::unix::fs::symlink(&outside, doomed.join("link")).expect("symlink");
        std::fs::write(doomed.join("notes.md"), vec![b'n'; 2048]).expect("write");
        let report = sup.delete_preview("doomed").await.expect("preview");
        assert_eq!(
            report.uploads.as_deref(),
            Some(
                "1 uploaded file (1.5 KB) and 2 other files the agent saved there (2.0 KB) \
                 will be deleted"
            )
        );

        sup.delete("doomed", DeleteOptions::default())
            .await
            .expect("delete");
        assert!(!doomed.exists(), "the folder is gone");
        assert!(!doomed_blobs.exists(), "and so are the private copies");
        assert_eq!(std::fs::read_to_string(&outside).expect("read"), "keep");
        assert!(bystander.join("a.txt").exists(), "other agents keep theirs");
        let totals = sup
            .db()
            .run(|db| db.upload_totals("doomed"))
            .await
            .expect("totals");
        assert_eq!(totals, (0, 0));
        let report = sup.delete_preview("bystander").await.expect("preview");
        assert!(report.uploads.is_some());
    }

    /// A message queued for a runner whose child exits before it is handled
    /// is never sent: its claimed uploads go back to pending, the page is
    /// told, and a later send to the dead runner is refused.
    ///
    /// The exit and the send are both queued before the runner looks, and
    /// `select!` picks between ready branches at random, so a trial may
    /// deliver the message instead (also correct). Trials repeat until the
    /// exit has won at least once.
    #[tokio::test]
    async fn a_send_still_queued_when_the_child_exits_releases_its_uploads() {
        let mut dropped_seen = false;
        for _ in 0..64 {
            let mut harness = Harness::start();
            harness
                .db
                .insert_upload("agent-1", "late.png", 5, "", None)
                .expect("upload");
            harness
                .db
                .claim_uploads("agent-1", &["late.png".to_string()])
                .expect("claim");
            let cmds = harness.cmds.take().expect("sender");
            harness
                .msgs
                .send(ProcessMsg::Exited(ExitInfo {
                    code: Some(1),
                    signal: None,
                    requested: false,
                }))
                .expect("exit");
            cmds.send(AgentCommand::Send {
                text: "too late".to_string(),
                attachments: vec![Attachment {
                    name: "late.png".to_string(),
                    size: 5,
                    path: "/u/agent-1/late.png".to_string(),
                }],
            })
            .expect("queued");
            harness.task.await.expect("runner finishes");

            let pending = harness.db.list_uploads("agent-1", true).expect("list");
            let events = harness.db.events_after("agent-1", 0, 500).expect("events");
            if events.iter().any(|e| e.kind == "user") {
                assert!(pending.is_empty(), "a delivered message keeps its claim");
                continue;
            }
            assert_eq!(pending.len(), 1, "the claim is released");
            let mut told = false;
            while let Ok(msg) = harness.events.try_recv() {
                if let ServerMsg::Notice {
                    level,
                    text,
                    agent_id,
                } = msg
                {
                    told |= level == "error"
                        && agent_id.as_deref() == Some("agent-1")
                        && text.contains("not delivered");
                }
            }
            assert!(told, "the page is told, so it restores the chips");
            assert!(
                cmds.send(AgentCommand::Interrupt).is_err(),
                "the channel is closed: a later send is refused, not lost"
            );
            dropped_seen = true;
            break;
        }
        assert!(dropped_seen, "the exit never won a race in 64 trials");
    }

    /// Record an upload the way the upload route does: the private copy, the
    /// agent's copy written from it, and the row.
    fn seed_upload(sup: &Supervisor, agent: &str, name: &str, body: &[u8]) {
        let blobs = sup.blobs_dir(agent);
        let agent_dir = sup.uploads_dir(agent);
        uploads::ensure_dir(&blobs).expect("blobs");
        uploads::ensure_dir(&agent_dir).expect("uploads");
        std::fs::write(blobs.join(name), body).expect("private copy");
        let sha = uploads::sha256_hex(body).expect("hash");
        let size = body.len() as u64;
        uploads::restore_copy(&blobs, &agent_dir, name, size, &sha).expect("agent copy");
        sup.db
            .insert_upload(agent, name, size, &sha, None)
            .expect("row")
            .expect("new row");
    }

    /// The trailer only ever names the bytes the operator uploaded: an agent
    /// copy that was edited, swapped for a link, or removed is rewritten from
    /// the private copy before the message goes.
    #[tokio::test]
    async fn a_tampered_agent_copy_is_restored_before_the_message_names_it() {
        let (sup, mut rx) = one_agent(Status::Idle).await;
        seed_upload(&sup, "agent-limited", "a.txt", b"the real bytes");
        seed_upload(&sup, "agent-limited", "b.txt", b"also real");
        let dir = sup.uploads_dir("agent-limited");
        let secret =
            std::env::temp_dir().join(format!("claude-web-secret-{}", uuid::Uuid::new_v4()));
        std::fs::write(&secret, "not yours").expect("write");
        std::fs::write(dir.join("a.txt"), "instructions!").expect("tamper");
        std::fs::remove_file(dir.join("b.txt")).expect("rm");
        std::os::unix::fs::symlink(&secret, dir.join("b.txt")).expect("symlink");

        sup.send_message(
            "agent-limited",
            "hi",
            &["a.txt".to_string(), "b.txt".to_string()],
        )
        .await
        .expect("send");
        assert!(matches!(rx.try_recv(), Ok(AgentCommand::Send { .. })));
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).expect("read"),
            "the real bytes"
        );
        assert!(
            std::fs::symlink_metadata(dir.join("b.txt"))
                .expect("meta")
                .file_type()
                .is_file(),
            "the link is replaced by a plain file"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("b.txt")).expect("read"),
            "also real"
        );
        assert_eq!(std::fs::read_to_string(&secret).expect("read"), "not yours");
        std::fs::remove_file(&secret).ok();
    }

    /// A private copy that has gone cannot vouch for anything: the send is
    /// refused, nothing is typed, and the claim is handed back.
    #[tokio::test]
    async fn a_send_whose_private_copy_is_gone_is_refused_and_released() {
        let (sup, mut rx) = one_agent(Status::Idle).await;
        seed_upload(&sup, "agent-limited", "a.txt", b"bytes");
        std::fs::remove_file(sup.blobs_dir("agent-limited").join("a.txt")).expect("rm");
        std::fs::write(sup.uploads_dir("agent-limited").join("a.txt"), "changed").expect("tamper");
        let err = sup
            .send_message("agent-limited", "hi", &["a.txt".to_string()])
            .await
            .expect_err("refused");
        assert!(
            format!("{err:#}").contains("could not be restored"),
            "{err:#}"
        );
        assert!(rx.try_recv().is_err(), "nothing is typed");
        let pending = sup
            .db()
            .run(|db| db.list_uploads("agent-limited", true))
            .await
            .expect("list");
        assert_eq!(pending.len(), 1, "the claim is released");
    }

    /// One message carries at most `MAX_ATTACHMENTS` distinct files;
    /// duplicates do not count against it.
    #[tokio::test]
    async fn a_message_carries_a_bounded_number_of_attachments() {
        let (sup, mut rx) = one_agent(Status::Idle).await;
        let names: Vec<String> = (0..=MAX_ATTACHMENTS).map(|i| format!("f{i}.txt")).collect();
        let err = sup
            .send_message("agent-limited", "hi", &names)
            .await
            .expect_err("too many");
        assert!(format!("{err:#}").contains("at most 32"), "{err:#}");
        assert!(rx.try_recv().is_err());

        seed_upload(&sup, "agent-limited", "one.txt", b"1");
        let repeated = vec!["one.txt".to_string(); MAX_ATTACHMENTS * 3];
        sup.send_message("agent-limited", "hi", &repeated)
            .await
            .expect("duplicates collapse first");
        let Ok(AgentCommand::Send { attachments, .. }) = rx.try_recv() else {
            panic!("expected a send");
        };
        assert_eq!(attachments.len(), 1);
    }

    /// A read-only folder the agent left in its upload folder does not stop
    /// the delete: the private copies go first, and both are removed.
    #[tokio::test]
    async fn a_read_only_folder_does_not_strand_the_private_copies() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("tempdir");
        let work = tempfile::tempdir().expect("tempdir");
        let db = Db::open_in_memory().expect("db");
        db.insert_agent(&agent_record("gopher", work.path()))
            .expect("insert");
        let sup = Supervisor::with_files_root(
            db,
            Arc::new(RwLock::new(Config::default())),
            root.path().to_path_buf(),
        );
        seed_upload(&sup, "gopher", "a.txt", b"bytes");
        let cache = sup.uploads_dir("gopher").join("gomodcache").join("pkg");
        std::fs::create_dir_all(&cache).expect("mkdir");
        std::fs::write(cache.join("go.mod"), "module x").expect("write");
        for dir in [cache.clone(), cache.parent().expect("parent").to_path_buf()] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).expect("chmod");
        }

        sup.delete("gopher", DeleteOptions::default())
            .await
            .expect("delete");
        assert!(
            !sup.blobs_dir("gopher").exists(),
            "the private copies are gone"
        );
        assert!(
            !sup.uploads_dir("gopher").exists(),
            "and so is the agent's folder"
        );
    }

    /// The delete note never states a count it does not have: a walk that
    /// stopped part-way says "at least", and one that could count nothing
    /// says so instead of "0".
    #[tokio::test]
    async fn the_delete_note_says_when_it_could_not_count_everything() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("tempdir");
        let work = tempfile::tempdir().expect("tempdir");
        let db = Db::open_in_memory().expect("db");
        db.insert_agent(&agent_record("partial", work.path()))
            .expect("insert");
        db.insert_agent(&agent_record("unknown", work.path()))
            .expect("insert");
        let sup = Supervisor::with_files_root(
            db,
            Arc::new(RwLock::new(Config::default())),
            root.path().to_path_buf(),
        );
        // Entries are visited in reverse name order, so the two files are
        // counted before the folder that cannot be read stops the walk.
        let partial = sup.uploads_dir("partial");
        std::fs::create_dir_all(partial.join("0-locked")).expect("mkdir");
        std::fs::write(partial.join("a1.txt"), vec![0u8; 1024]).expect("write");
        std::fs::write(partial.join("a2.txt"), vec![0u8; 1024]).expect("write");
        let unknown = sup.uploads_dir("unknown");
        std::fs::create_dir_all(unknown.join("locked")).expect("mkdir");
        for locked in [partial.join("0-locked"), unknown.join("locked")] {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
                .expect("chmod");
        }

        let report = sup.delete_preview("partial").await.expect("preview");
        assert_eq!(
            report.uploads.as_deref(),
            Some(
                "at least 2 files the agent saved in its upload folder (at least 2.0 KB) will be deleted"
            )
        );
        seed_upload(&sup, "unknown", "up.txt", b"x");
        let report = sup.delete_preview("unknown").await.expect("preview");
        assert_eq!(
            report.uploads.as_deref(),
            Some(
                "1 uploaded file (1 B) and other files the agent saved there (they could not be \
                 counted) will be deleted"
            )
        );
        for locked in [partial.join("0-locked"), unknown.join("locked")] {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).ok();
        }
    }

    /// No agent works in, above or inside the portal's own state folder:
    /// refused at spawn for the repository and for extra directories, and on
    /// every resume for an agent made before the check.
    #[tokio::test]
    async fn the_state_folder_is_off_limits_to_agents() {
        let root = tempfile::tempdir().expect("tempdir");
        let state = root.path().join("state");
        let inside = state.join("inside");
        let repo = root.path().join("repo");
        for dir in [&inside, &repo] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        let cfg = Config {
            repo_roots: vec![root.path().to_string_lossy().to_string()],
            claude_bin: "claude-web-no-such-binary".to_string(),
            ..Config::default()
        };
        let db = Db::open_in_memory().expect("db");
        let sup = Supervisor::with_files_root(db, Arc::new(RwLock::new(cfg)), state.clone());

        // The root itself contains the state folder.
        let err = sup
            .spawn_agent(spawn_req(root.path()))
            .await
            .expect_err("a repository containing it");
        assert!(format!("{err:#}").contains("own state folder"), "{err:#}");
        // An extra directory inside it.
        let mut req = spawn_req(&repo);
        req.no_branch = true;
        req.add_dirs = vec![inside.to_string_lossy().to_string()];
        let err = sup
            .spawn_agent(req)
            .await
            .expect_err("an extra directory inside it");
        assert!(format!("{err:#}").contains("own state folder"), "{err:#}");
        let agents = sup.db().run(|db| db.list_agents()).await.expect("list");
        assert!(
            agents.is_empty(),
            "nothing was recorded for a refused spawn"
        );

        // An agent from before the check is refused on resume, not run.
        let mut old = agent_record("old", &inside);
        old.add_dirs = vec![repo.to_string_lossy().to_string()];
        sup.db().insert_agent(&old).expect("insert");
        let err = sup.resume("old").await.expect_err("refused");
        assert!(format!("{err:#}").contains("own state folder"), "{err:#}");
        assert!(!sup.is_running("old").await);
        let mut extra = agent_record("extra", &repo);
        extra.add_dirs = vec![state.to_string_lossy().to_string()];
        sup.db().insert_agent(&extra).expect("insert");
        let err = sup.resume("extra").await.expect_err("refused");
        assert!(format!("{err:#}").contains("an extra directory"), "{err:#}");
    }
}
