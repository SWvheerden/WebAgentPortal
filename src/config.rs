//! `config.toml` load/save plus the tiny bits of path handling it needs.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::agent::state::PermissionMode;

pub const DEFAULT_PORT: u16 = 7717;
pub const DEFAULT_BIND: &str = "127.0.0.1";
/// The base text size of the UI, in CSS pixels: what it was before it was a
/// setting.
pub const DEFAULT_TEXT_SIZE: u8 = 13;
/// The range Settings offers. Below 10 the smaller labels, which scale with the
/// base, stop being readable; above 24 the panels no longer fit a laptop.
pub const MIN_TEXT_SIZE: u8 = 10;
pub const MAX_TEXT_SIZE: u8 = 24;
/// The default cap on one attached file, in MiB.
pub const DEFAULT_UPLOAD_MAX_MB: u64 = 50;
/// Where spec files live unless configured otherwise.
pub const DEFAULT_SPEC_FOLDER: &str = "~/code/tari-issues";

/// User-editable server configuration, persisted as `config.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub port: u16,
    /// The address to listen on. Loopback by default; anything else is the
    /// opt-in remote case of §12 and needs a paired device key.
    ///
    /// Not editable through the Settings panel: a control-plane client that can
    /// widen its own listening address is a privilege escalation with extra
    /// steps, and it is precisely the move a client that had got hold of a
    /// credential would make.
    pub bind: String,
    /// Extra names the `Host` header may carry — a tailnet name, usually.
    /// Also not editable through Settings, and for the same reason.
    pub hostnames: Vec<String>,
    pub open_browser: bool,
    pub repo_roots: Vec<String>,
    pub branch_prefix: String,
    pub max_agents: usize,
    pub default_model: String,
    /// Short model names the CLI does not resolve itself, mapped to the full
    /// ID passed as `--model`. Matched case-insensitively, at every launch, so
    /// moving `mythos` to a new version is a config edit and takes effect on
    /// the next start or resume. The CLI already knows `opus`, `sonnet`,
    /// `haiku` and `fable`; `mythos` passed through bare comes back 404.
    pub model_aliases: BTreeMap<String, String>,
    pub default_permission_mode: PermissionMode,
    pub claude_bin: String,
    pub pinned_cli_version: String,
    /// Type `resume where you left off` at every agent the account's token
    /// limit stopped, once the window has reset (§4).
    ///
    /// On by default: a turn cut short by a 429 is halfway through work the
    /// operator already asked for, and the alternative is visiting each stalled
    /// agent by hand hours later — which is the whole cost of the limit, paid
    /// twice. Off leaves the agent sitting at `Out of tokens` until somebody
    /// types at it.
    pub auto_resume: bool,
    /// Launch every agent with `--remote-control <slug>`, offering it to
    /// claude.ai and the Claude mobile app (§9).
    ///
    /// Off by default, and **inert on the CLI this pins**: the flag is accepted
    /// next to `-p` without complaint but only ever reaches the interactive
    /// REPL's bridge, which a headless child never builds. See F12.
    pub remote_control: bool,
    /// Base text size of the UI, in CSS pixels, within
    /// [`MIN_TEXT_SIZE`]..=[`MAX_TEXT_SIZE`]. Every other size on the page is a
    /// fixed fraction of it, so the whole page scales together.
    pub text_size: u8,
    /// The largest file the agent page may attach, in MiB. Enforced while the
    /// upload streams, so a bigger one is cut off rather than buffered.
    pub upload_max_mb: u64,
    /// Folder the "Spawn from spec" picker browses. A spec chosen there names
    /// the agent and becomes its first message, and the file is deleted when
    /// the agent is. Empty turns the feature off.
    pub spec_folder: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            bind: DEFAULT_BIND.to_string(),
            hostnames: Vec::new(),
            open_browser: true,
            repo_roots: vec!["~/Code".to_string()],
            branch_prefix: "sw_".to_string(),
            max_agents: 8,
            default_model: "opus".to_string(),
            model_aliases: default_model_aliases(),
            default_permission_mode: PermissionMode::Ask,
            claude_bin: "claude".to_string(),
            pinned_cli_version: "2.1.241".to_string(),
            auto_resume: true,
            remote_control: false,
            text_size: DEFAULT_TEXT_SIZE,
            upload_max_mb: DEFAULT_UPLOAD_MAX_MB,
            spec_folder: DEFAULT_SPEC_FOLDER.to_string(),
        }
    }
}

/// The aliases a fresh config, or one written before the setting existed,
/// starts with.
pub fn default_model_aliases() -> BTreeMap<String, String> {
    BTreeMap::from([("mythos".to_string(), "claude-mythos-5-2".to_string())])
}

impl Config {
    /// The model ID to hand the CLI: a configured alias (case-insensitive)
    /// becomes its full ID, anything else passes through unchanged.
    pub fn resolve_model(&self, model: &str) -> String {
        self.model_aliases
            .iter()
            .find(|(alias, _)| alias.eq_ignore_ascii_case(model))
            .map_or_else(|| model.to_string(), |(_, id)| id.clone())
    }

    pub fn from_toml_str(s: &str) -> Result<Self> {
        toml::from_str(s).context("parsing config.toml")
    }

    pub fn to_toml_string(&self) -> Result<String> {
        toml::to_string_pretty(self).context("serialising config.toml")
    }

    /// Load the config at `path`, writing out a default file if none exists.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        if path.exists() {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            let cfg = Self::from_toml_str(&text)?;
            cfg.validate()
                .with_context(|| format!("in {}", path.display()))?;
            Ok(cfg)
        } else {
            let cfg = Self::default();
            cfg.save(path)?;
            Ok(cfg)
        }
    }

    /// Load without the deployment checks of §12.
    ///
    /// `claude-web pair` is the command that *makes* a non-loopback bind valid,
    /// so it cannot be gated on that bind already being valid — otherwise a
    /// hand-edited `bind` with no key file locks the operator out of the one
    /// command that fixes it.
    pub fn load_lenient(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::from_toml_str(&text)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(path, self.to_toml_string()?)
            .with_context(|| format!("writing {}", path.display()))
    }

    /// Reject a configuration that would be unsafe or unusable.
    ///
    /// The branch prefix ends up as a positional argument to git, so it is held
    /// to the same rules as a ref name.
    pub fn validate(&self) -> Result<()> {
        self.validate_with_key_at(&crate::remote::key_path())
    }

    /// [`Config::validate`], against a nominated key file — so the deployment
    /// rules of §12 can be tested without a real `~/.claude-web`.
    pub fn validate_with_key_at(&self, key_file: &Path) -> Result<()> {
        crate::repo::git::validate_branch_prefix(&self.branch_prefix)?;
        if self.repo_roots.is_empty() {
            anyhow::bail!("at least one repo root is required");
        }
        if self.max_agents == 0 {
            anyhow::bail!("max_agents must be at least 1");
        }
        if self.claude_bin.trim().is_empty() {
            anyhow::bail!("claude_bin cannot be empty");
        }
        if !(MIN_TEXT_SIZE..=MAX_TEXT_SIZE).contains(&self.text_size) {
            anyhow::bail!(
                "text_size must be between {MIN_TEXT_SIZE} and {MAX_TEXT_SIZE}, got {}",
                self.text_size
            );
        }
        if self.upload_max_mb == 0 {
            anyhow::bail!("upload_max_mb must be at least 1");
        }
        // The target reaches the CLI as `--model`'s value, so it is held to
        // the same rules as a model typed into the spawn form.
        for (alias, id) in &self.model_aliases {
            crate::agent::protocol::validate_cli_value("model alias", alias)?;
            crate::agent::protocol::validate_cli_value("model alias target", id)
                .with_context(|| format!("model_aliases.{alias}"))?;
        }
        self.validate_roots_against(&state_dir())?;
        // Files under the spec folder are read into prompts and deleted with
        // their agent, so it may not reach the portal's own state.
        if let Some(dir) = self.spec_dir() {
            refuse_overlap("spec folder", &dir, &state_dir())?;
        }
        self.validate_bind(key_file)
    }

    /// No repo root may overlap the portal's own state folder (§6, "The
    /// state folder is off limits").
    pub fn validate_roots_against(&self, state: &Path) -> Result<()> {
        for root in self.roots() {
            refuse_overlap("repo root", &root, state)?;
        }
        Ok(())
    }

    /// The deployment shape of §12, enforced rather than documented.
    ///
    /// This binary terminates no TLS and ships no certificate machinery:
    /// encryption and device authentication come from WireGuard, in practice
    /// Tailscale, and the device key sits behind that. A self-signed
    /// certificate cannot authenticate the server, so its only durable effect
    /// is teaching you to click through a browser warning — which is exactly
    /// the reflex an interception attack needs. A public bind is therefore not
    /// a warning: it does not start.
    fn validate_bind(&self, key_file: &Path) -> Result<()> {
        let ip = self.bind_ip()?;
        if !bind_allowed(ip) {
            anyhow::bail!(
                "bind = \"{}\" would put the control plane on a public address, and this server \
                 terminates no TLS. Bind loopback, a private address (10/8, 172.16/12, \
                 192.168/16), a tailnet address (100.64/10) or every interface (0.0.0.0), \
                 and reach it over the VPN.",
                self.bind
            );
        }
        if !ip.is_loopback() && !key_file.exists() {
            anyhow::bail!(
                "bind = \"{}\" is not loopback, so a paired device key is required and there is \
                 none at {}. Run `claude-web pair` to make one, or set bind = \"127.0.0.1\".",
                self.bind,
                key_file.display()
            );
        }
        Ok(())
    }

    /// The address to listen on.
    pub fn bind_ip(&self) -> Result<IpAddr> {
        self.bind.trim().parse::<IpAddr>().map_err(|_| {
            anyhow::anyhow!(
                "bind = \"{}\" is not an IP address; it must be one this machine already has",
                self.bind
            )
        })
    }

    /// The spec folder with `~` expanded, or `None` when it is not configured.
    pub fn spec_dir(&self) -> Option<PathBuf> {
        let raw = self.spec_folder.trim();
        (!raw.is_empty()).then(|| expand_tilde(raw))
    }

    /// Repo roots with `~` expanded.
    pub fn roots(&self) -> Vec<PathBuf> {
        self.repo_roots.iter().map(|r| expand_tilde(r)).collect()
    }
}

/// May the server listen here?
///
/// Loopback, the RFC1918 private ranges, the carrier-grade NAT range
/// `100.64.0.0/10` (where tailnet addresses live), and the wildcard `0.0.0.0` /
/// `::`. A specific public address is refused.
///
/// The wildcard covers whatever public address the machine happens to have, so
/// choosing it is choosing to rely on a firewall in front of the machine rather
/// than on the bind. It still needs a paired key, like any non-loopback bind.
pub fn bind_allowed(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_unspecified() || v4.is_private() || is_cgnat(v4)
        }
        // No IPv6 tailnet or private range is offered: a v6 bind is loopback,
        // which is still local-only, or the wildcard.
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unspecified(),
    }
}

/// `100.64.0.0/10` — where a tailnet hands out addresses.
fn is_cgnat(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..128).contains(&b)
}

/// Resolve a caller-supplied path and require it to sit inside one of the
/// configured repo roots.
///
/// Every path that reaches git, a spawn, or a clone comes from the repo picker,
/// which only ever offers what is under a root. Nothing else is accepted:
/// without this, `path=~/Downloads/evil` reaches `git`, and a clone `root` can
/// write anywhere on disk. Both sides are canonicalised, so a symlink inside a
/// root cannot be used to step outside it.
pub fn confine_to_roots(path: &Path, roots: &[PathBuf]) -> Result<PathBuf> {
    let resolved =
        std::fs::canonicalize(path).with_context(|| format!("resolving {}", path.display()))?;
    for root in roots {
        let Ok(root) = std::fs::canonicalize(root) else {
            continue;
        };
        if resolved == root || resolved.starts_with(&root) {
            return Ok(resolved);
        }
    }
    anyhow::bail!(
        "{} is outside the configured repo roots",
        resolved.display()
    )
}

/// Refuse a path that equals, contains, or sits inside the portal's state
/// folder (`~/.claude-web`: the database, the device key, every upload).
///
/// Every path an agent works in or is given — a repo root, its working
/// directory, an extra `--add-dir` — is held to this. An agent pointed at the
/// state folder, or at a folder containing it, could read the device key or
/// rewrite the database and uploads behind the portal's back. Both sides are
/// resolved, so a symlinked spelling is caught — a path that does not exist
/// yet through its nearest ancestor that does.
pub fn refuse_overlap(what: &str, path: &Path, state: &Path) -> Result<()> {
    let path = resolve_lenient(path);
    let state = resolve_lenient(state);
    if path == state || path.starts_with(&state) || state.starts_with(&path) {
        anyhow::bail!(
            "{what} {} overlaps claude-web's own state folder {}; agents may not work in, \
             above or inside it. Choose a folder outside it.",
            path.display(),
            state.display()
        );
    }
    Ok(())
}

/// `path` with its nearest existing ancestor canonicalised and the rest
/// appended as written: `/var/x/not-yet` on macOS becomes
/// `/private/var/x/not-yet`, so it compares equal to what a canonicalised
/// neighbour looks like.
fn resolve_lenient(path: &Path) -> PathBuf {
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        if let Ok(mut resolved) = std::fs::canonicalize(existing) {
            for name in rest.iter().rev() {
                resolved.push(name);
            }
            return resolved;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Is `path` one of the configured roots *itself*, rather than a repository
/// inside one?
///
/// A root is the container the picker scans, not a workspace with a repository
/// identity, so an agent spawned on one is deliberately rootless: no branch, no
/// worktree, no git assumptions (§6). That has to be decided from the resolved
/// path rather than from a request flag, or a client could claim either shape
/// for any directory.
///
/// Both sides are canonicalised, exactly as [`confine_to_roots`] does it, so a
/// symlinked or `..`-laden spelling of a root is still recognised as one.
///
/// Blocking: call from `spawn_blocking`.
pub fn is_configured_root(path: &Path, roots: &[PathBuf]) -> bool {
    let Ok(resolved) = std::fs::canonicalize(path) else {
        return false;
    };
    roots
        .iter()
        .any(|root| std::fs::canonicalize(root).is_ok_and(|root| root == resolved))
}

/// Expand a leading `~` using `$HOME`. Everything else is passed through.
pub fn expand_tilde(raw: &str) -> PathBuf {
    expand_tilde_with(raw, home_dir())
}

/// Pure core of [`expand_tilde`], so it can be tested without touching the
/// process environment.
fn expand_tilde_with(raw: &str, home: Option<PathBuf>) -> PathBuf {
    match home {
        Some(home) if raw == "~" => home,
        Some(home) if raw.starts_with("~/") => home.join(&raw[2..]),
        _ => PathBuf::from(raw),
    }
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// `~/.claude-web` — where the config file and the database live.
pub fn state_dir() -> PathBuf {
    home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".claude-web")
}

pub fn default_config_path() -> PathBuf {
    state_dir().join("config.toml")
}

pub fn default_db_path() -> PathBuf {
    state_dir().join("agents.db")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_round_trips_through_toml() {
        let cfg = Config::default();
        let text = cfg.to_toml_string().expect("serialise");
        let back = Config::from_toml_str(&text).expect("parse");
        assert_eq!(cfg, back);
    }

    #[test]
    fn spec_example_parses() {
        let text = r#"
port            = 7717
open_browser    = true
repo_roots      = ["~/Code"]
branch_prefix   = "sw_"
max_agents      = 8
default_model   = "opus"
default_permission_mode = "ask"
claude_bin      = "claude"
pinned_cli_version = "2.1.241"
"#;
        let cfg = Config::from_toml_str(text).expect("parse");
        assert_eq!(cfg, Config::default());
    }

    /// Off unless it is asked for: turning it on offers every agent to
    /// claude.ai, which is not something a config file should acquire by
    /// being old (§9).
    #[test]
    fn remote_control_is_off_unless_asked_for() {
        assert!(!Config::default().remote_control);
        assert!(
            !Config::from_toml_str("port = 9000\n")
                .expect("parse")
                .remote_control
        );
        let on = Config::from_toml_str("remote_control = true\n").expect("parse");
        assert!(on.remote_control);
        assert!(on.validate().is_ok(), "it is a launch flag, not a bind");
    }

    /// On unless it is turned off, and — the part that matters — on for a
    /// config file written before the option existed. An agent stopped by the
    /// token limit is mid-task, and leaving it stopped is the failure mode this
    /// defaults against.
    #[test]
    fn auto_resume_is_on_unless_it_is_turned_off() {
        assert!(Config::default().auto_resume);
        assert!(
            Config::from_toml_str("port = 9000\n")
                .expect("parse")
                .auto_resume,
            "an older config.toml must not lose the behaviour by being old"
        );
        let off = Config::from_toml_str("auto_resume = false\n").expect("parse");
        assert!(!off.auto_resume);
        assert!(off.validate().is_ok(), "either way is a valid config");
    }

    /// The size the UI had before it was a setting, including for a config
    /// file written before the option existed.
    #[test]
    fn text_size_defaults_to_the_old_fixed_size() {
        assert_eq!(Config::default().text_size, 13);
        assert_eq!(
            Config::from_toml_str("port = 9000\n")
                .expect("parse")
                .text_size,
            DEFAULT_TEXT_SIZE
        );
        let big = Config::from_toml_str("text_size = 18\n").expect("parse");
        assert_eq!(big.text_size, 18);
        assert!(big.validate().is_ok());
    }

    #[test]
    fn text_size_is_held_to_its_bounds() {
        for size in [MIN_TEXT_SIZE, DEFAULT_TEXT_SIZE, MAX_TEXT_SIZE] {
            let cfg = Config {
                text_size: size,
                ..Config::default()
            };
            assert!(cfg.validate().is_ok(), "{size} must be allowed");
        }
        for size in [0, MIN_TEXT_SIZE - 1, MAX_TEXT_SIZE + 1, u8::MAX] {
            let cfg = Config {
                text_size: size,
                ..Config::default()
            };
            let err = cfg.validate().expect_err("must be refused");
            assert!(format!("{err:#}").contains("text_size"), "{err:#}");
        }
        // Not a number of pixels at all is a parse error, not a clamp.
        assert!(Config::from_toml_str("text_size = \"large\"\n").is_err());
        assert!(Config::from_toml_str("text_size = -1\n").is_err());
    }

    /// 50 MiB unless set, including for a config file written before the
    /// option existed; zero would refuse every upload and is not a config.
    #[test]
    fn the_upload_cap_defaults_to_fifty_megabytes() {
        assert_eq!(Config::default().upload_max_mb, DEFAULT_UPLOAD_MAX_MB);
        assert_eq!(DEFAULT_UPLOAD_MAX_MB, 50);
        assert_eq!(
            Config::from_toml_str("port = 9000\n")
                .expect("parse")
                .upload_max_mb,
            50
        );
        let big = Config::from_toml_str("upload_max_mb = 200\n").expect("parse");
        assert_eq!(big.upload_max_mb, 200);
        assert!(big.validate().is_ok());
        let zero = Config::from_toml_str("upload_max_mb = 0\n").expect("parse");
        assert!(zero.validate().is_err());
    }

    #[test]
    fn a_path_overlapping_the_state_folder_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = dir.path().join("home").join(".claude-web");
        let code = dir.path().join("home").join("Code");
        std::fs::create_dir_all(&state).expect("mkdir");
        std::fs::create_dir_all(&code).expect("mkdir");
        for (path, why) in [
            (state.clone(), "the folder itself"),
            (
                state.join("uploads").join("x"),
                "inside it, even before it exists",
            ),
            (dir.path().join("home"), "a folder containing it"),
        ] {
            let err = refuse_overlap("repo root", &path, &state).expect_err(why);
            assert!(
                format!("{err:#}").contains("overlaps claude-web's own state folder"),
                "{why}"
            );
        }
        assert!(refuse_overlap("repo root", &code, &state).is_ok());
        assert!(
            refuse_overlap(
                "repo root",
                &dir.path().join("home").join(".claude-web-old"),
                &state
            )
            .is_ok(),
            "a sibling whose name starts the same is not inside it"
        );
        // A symlinked spelling is caught too.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&state, &link).expect("symlink");
        assert!(refuse_overlap("repo root", &link, &state).is_err());

        // Config validation holds every root to it.
        let cfg = Config {
            repo_roots: vec![
                code.to_string_lossy().to_string(),
                dir.path().join("home").to_string_lossy().to_string(),
            ],
            ..Config::default()
        };
        assert!(cfg.validate_roots_against(&state).is_err());
        let cfg = Config {
            repo_roots: vec![code.to_string_lossy().to_string()],
            ..Config::default()
        };
        assert!(cfg.validate_roots_against(&state).is_ok());
        // And `validate` uses the real state folder: `~` as a root is refused.
        let home_root = Config {
            repo_roots: vec!["~".to_string()],
            ..Config::default()
        };
        assert!(home_root.validate().is_err());
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let cfg = Config::from_toml_str("port = 9000\n").expect("parse");
        assert_eq!(cfg.port, 9000);
        assert_eq!(cfg.branch_prefix, "sw_");
        assert_eq!(cfg.default_permission_mode, PermissionMode::Ask);
    }

    #[test]
    fn permission_mode_serialises_as_documented() {
        let text = Config {
            default_permission_mode: PermissionMode::AcceptEdits,
            ..Config::default()
        }
        .to_toml_string()
        .expect("serialise");
        assert!(
            text.contains("default_permission_mode = \"acceptEdits\""),
            "{text}"
        );
    }

    #[test]
    fn load_or_create_writes_then_reads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("config.toml");
        let created = Config::load_or_create(&path).expect("create");
        assert!(path.exists());
        let loaded = Config::load_or_create(&path).expect("load");
        assert_eq!(created, loaded);
    }

    #[test]
    fn tilde_expands_against_home() {
        let home = Some(PathBuf::from("/home/tester"));
        assert_eq!(
            expand_tilde_with("~/Code", home.clone()),
            PathBuf::from("/home/tester/Code")
        );
        assert_eq!(
            expand_tilde_with("~", home.clone()),
            PathBuf::from("/home/tester")
        );
        assert_eq!(
            expand_tilde_with("/abs/path", home.clone()),
            PathBuf::from("/abs/path")
        );
        assert_eq!(
            expand_tilde_with("~notuser", home),
            PathBuf::from("~notuser")
        );
        assert_eq!(expand_tilde_with("~/Code", None), PathBuf::from("~/Code"));
    }

    #[test]
    fn an_option_shaped_branch_prefix_is_refused() {
        let cfg = Config {
            branch_prefix: "--force".to_string(),
            ..Config::default()
        };
        let err = cfg.validate().expect_err("must be refused");
        assert!(
            format!("{err:#}").contains("would read as an option"),
            "{err:#}"
        );
        assert!(Config::default().validate().is_ok());
    }

    #[test]
    fn an_unusable_config_is_refused() {
        assert!(
            Config {
                repo_roots: vec![],
                ..Config::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            Config {
                max_agents: 0,
                ..Config::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            Config {
                claude_bin: "  ".to_string(),
                ..Config::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn a_public_bind_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let key = dir.path().join("remote-key");
        std::fs::write(&key, "0".repeat(64)).expect("write");
        for bind in [
            "8.8.8.8",
            "203.0.113.4",
            "100.128.0.1",
            "169.254.1.1",
            "2001:db8::1",
            "not-an-ip",
            "example.com",
        ] {
            let cfg = Config {
                bind: bind.to_string(),
                ..Config::default()
            };
            assert!(
                cfg.validate_with_key_at(&key).is_err(),
                "{bind} must not be bindable"
            );
        }
        for bind in [
            "127.0.0.1",
            "::1",
            "10.0.0.4",
            "172.16.9.9",
            "172.31.0.1",
            "192.168.1.5",
            "100.64.0.7",
            "100.127.255.254",
            "0.0.0.0",
            "::",
        ] {
            let cfg = Config {
                bind: bind.to_string(),
                ..Config::default()
            };
            assert!(
                cfg.validate_with_key_at(&key).is_ok(),
                "{bind} must be allowed"
            );
        }
    }

    #[test]
    fn a_non_loopback_bind_will_not_start_without_a_paired_key() {
        let dir = tempfile::tempdir().expect("tempdir");
        let key = dir.path().join("remote-key");
        let cfg = Config {
            bind: "100.64.0.7".to_string(),
            ..Config::default()
        };
        let err = cfg.validate_with_key_at(&key).expect_err("must be refused");
        let text = format!("{err:#}");
        assert!(text.contains("claude-web pair"), "{text}");

        std::fs::write(&key, "0".repeat(64)).expect("write");
        assert!(cfg.validate_with_key_at(&key).is_ok());

        // Loopback never needs one: the default config runs with no key at all.
        assert!(
            Config::default()
                .validate_with_key_at(&dir.path().join("nothing-here"))
                .is_ok()
        );
    }

    #[test]
    fn a_hand_edited_unsafe_config_fails_to_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "branch_prefix = \"--upload-pack=x\"\n").expect("write");
        assert!(Config::load_or_create(&path).is_err());
    }

    #[test]
    fn a_root_is_recognised_as_a_root_and_a_repo_under_it_is_not() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("Code");
        let repo = root.join("thing");
        std::fs::create_dir_all(&repo).expect("mkdir");
        let roots = vec![root.clone()];

        assert!(is_configured_root(&root, &roots));
        assert!(!is_configured_root(&repo, &roots), "a repo is not the root");
        assert!(!is_configured_root(&root, &[]), "no roots, no root");

        // Spelling does not decide it: a `..`-laden path and a symlink to the
        // root both resolve to the same directory, so both are the root.
        assert!(is_configured_root(&repo.join(".."), &roots));
        #[cfg(unix)]
        {
            let link = dir.path().join("code-link");
            std::os::unix::fs::symlink(&root, &link).expect("symlink");
            assert!(is_configured_root(&link, &roots));
        }
    }

    /// A path that does not resolve is not a root. It is also not confinable,
    /// so nothing downstream ever sees it — this only fixes the answer.
    #[test]
    fn a_path_that_does_not_exist_is_not_a_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let roots = vec![dir.path().to_path_buf()];
        assert!(!is_configured_root(&dir.path().join("gone"), &roots));
        assert!(
            !is_configured_root(dir.path(), &[dir.path().join("gone")]),
            "an unresolvable root matches nothing rather than everything"
        );
    }

    /// One of several roots is enough, and a root configured inside another is
    /// still a root in its own right.
    #[test]
    fn any_configured_root_counts_including_a_nested_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outer = dir.path().join("outer");
        let inner = outer.join("inner");
        let other = dir.path().join("other");
        for path in [&inner, &other] {
            std::fs::create_dir_all(path).expect("mkdir");
        }
        let roots = vec![outer.clone(), other.clone()];
        assert!(is_configured_root(&other, &roots));
        assert!(!is_configured_root(&inner, &roots));
        assert!(is_configured_root(&inner, &[outer, inner.clone()]));
    }

    #[test]
    fn paths_outside_the_configured_roots_are_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("Code");
        let repo = root.join("thing");
        let outside = dir.path().join("Downloads").join("evil");
        std::fs::create_dir_all(&repo).expect("mkdir");
        std::fs::create_dir_all(&outside).expect("mkdir");
        let roots = vec![root.clone()];

        assert!(confine_to_roots(&repo, &roots).is_ok());
        assert!(
            confine_to_roots(&root, &roots).is_ok(),
            "a root itself is fine"
        );
        assert!(
            confine_to_roots(&repo.join("nested"), &roots).is_err(),
            "must exist"
        );
        let err = confine_to_roots(&outside, &roots).expect_err("must be refused");
        assert!(format!("{err:#}").contains("outside the configured repo roots"));

        // A sibling whose name merely starts with the root's is not inside it.
        let sibling = dir.path().join("Code-evil");
        std::fs::create_dir_all(&sibling).expect("mkdir");
        assert!(confine_to_roots(&sibling, &roots).is_err());

        // Neither is a symlink that points out of the root.
        #[cfg(unix)]
        {
            let link = root.join("escape");
            std::os::unix::fs::symlink(&outside, &link).expect("symlink");
            assert!(
                confine_to_roots(&link, &roots).is_err(),
                "a symlink out of the root must not smuggle a path back in"
            );
        }

        assert!(
            confine_to_roots(&repo, &[]).is_err(),
            "no roots means nothing is allowed"
        );
    }

    #[test]
    fn mythos_alias_resolves_case_insensitively() {
        let cfg = Config::default();
        for alias in ["mythos", "Mythos", "MYTHOS"] {
            assert_eq!(cfg.resolve_model(alias), "claude-mythos-5-2");
        }
        for passthrough in ["opus", "fable", "claude-mythos-5-2", "mythosx"] {
            assert_eq!(cfg.resolve_model(passthrough), passthrough);
        }
    }

    /// The version lives in config, not code: a new Mythos is a config edit.
    #[test]
    fn model_aliases_come_from_config() {
        let cfg = Config::from_toml_str(
            "[model_aliases]\nmythos = \"claude-mythos-6\"\nquick = \"claude-haiku-5-5\"\n",
        )
        .expect("parse");
        assert_eq!(cfg.resolve_model("Mythos"), "claude-mythos-6");
        assert_eq!(cfg.resolve_model("quick"), "claude-haiku-5-5");
    }

    /// A config file written before the setting existed still gets `mythos`.
    #[test]
    fn model_aliases_default_when_absent() {
        let cfg = Config::from_toml_str("port = 9000\n").expect("parse");
        assert_eq!(cfg.model_aliases, default_model_aliases());
    }

    #[test]
    fn spec_folder_defaults_and_can_be_turned_off() {
        let cfg = Config::from_toml_str("port = 9000\n").expect("parse");
        assert_eq!(cfg.spec_folder, DEFAULT_SPEC_FOLDER);
        assert!(cfg.spec_dir().is_some());
        let off = Config::from_toml_str("spec_folder = \"  \"\n").expect("parse");
        assert!(off.spec_dir().is_none());
        assert!(off.validate().is_ok());
    }

    #[test]
    fn a_spec_folder_over_the_state_folder_is_refused() {
        let cfg = Config {
            spec_folder: "~".to_string(),
            ..Config::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn option_shaped_alias_target_is_rejected() {
        let mut cfg = Config::default();
        cfg.model_aliases
            .insert("evil".into(), "--dangerously-skip-permissions".into());
        assert!(cfg.validate().is_err());
    }
}
