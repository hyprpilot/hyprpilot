//! `hyprpilot mcp …` — in-tree MCP server subcommands.
//!
//! One subcommand per server: `serve` (general tools), `skills` (the
//! skill catalog), `harness` (agent sessions), `passthrough` (declared
//! tools forwarded to HTTP endpoints). Splitting them makes
//! the harness gate structural — the skills server cannot serve
//! `spawn` because it does not implement it — instead of a name check
//! that had to be applied in both `list_tools` and `call_tool`.
//!
//! **The gate bounds DISCOVERY, not capability.** Each subcommand runs
//! whenever invoked; `[mcp.harness].enabled` decides only whether the
//! launcher auto-injects the entry. An agent that can run arbitrary
//! commands can start `hyprpilot mcp harness` itself — or skip it and
//! run `hyprpilot <profile>` directly.
//!
//! Spawned by the agent vendor as a stdio child via the MCP catalog
//! entry the launcher auto-injects. Lifetime is owned by the vendor —
//! the sidecar dies when the vendor session ends.

use clap::{Args, Subcommand};

pub mod harness;
pub mod harness_server;
pub mod passthrough;
pub mod rpc;
pub mod serve_args;
pub mod sessions;
pub mod skills_server;
pub mod tools;
pub mod transcript;

#[cfg(feature = "http")]
pub mod http;

/// `--transport http` compiled out.
///
/// The flag still PARSES with the feature off, so the failure is a
/// sentence naming the rebuild rather than an unknown-argument error
/// from clap — and the dispatch `match` stays exhaustive, which gating
/// the enum variant would not.
#[cfg(not(feature = "http"))]
pub mod http {
    pub(super) async fn serve_http<H>(
        _handler: H,
        _args: &super::serve_args::ServeArgs,
        _server_name: &str,
    ) -> anyhow::Result<()> {
        anyhow::bail!(
            "mcp: this hyprpilot was built without the `http` feature, so `--transport http` \
             cannot serve. Rebuild with `--features http` (it is on by default)."
        )
    }
}

/// Top-level args for `hyprpilot mcp <subcommand>`.
#[derive(Debug, Args)]
pub struct McpArgs {
    #[command(subcommand)]
    pub command: McpSubcommand,
}

/// Closed set of `hyprpilot mcp …` subcommands — one per MCP **server**
/// hyprpilot can run over stdio.
///
/// One subcommand per server rather than one server behind a flag, so
/// the two surfaces stay independent: each gets its own process (a panic
/// under the release profile's `panic = "abort"` takes down only its
/// own), its own MCP catalog entry, and therefore its own tool-approval
/// policy — auto-accepting a skill read is a very different decision
/// from auto-accepting `spawn`.
#[derive(Debug, Subcommand)]
pub enum McpSubcommand {
    /// Serve the general tools — `open`. Stateless; takes no catalog.
    Serve(tools::ToolsArgs),

    /// Serve the skills catalog. Spawned by the agent vendor when the
    /// launcher auto-injects the skills entry; resolved skill roots and
    /// prompt sources are passed as `--skill-dir` / `--prompt-dir` /
    /// `--prompt-file` args at spawn time.
    Skills(skills_server::SkillsArgs),

    /// Serve the agent harness — `list_profiles` / `spawn` /
    /// `session_send` / `session_list` / `session_status` / `session_read` /
    /// `session_kill`.
    ///
    /// Needs no skill roots: the harness tools do not read the catalog.
    Harness(harness_server::HarnessArgs),

    /// Serve the tools `[[mcp.passthrough.tools]]` declares, each
    /// forwarding its arguments as a JSON POST to its url. Tools arrive
    /// as `--tool` args at spawn time.
    Passthrough(passthrough::PassthroughArgs),
}

/// Where the harness tools should load their config from.
///
/// `--config` / `--config-profile` are `global = true`, so
/// `hyprpilot mcp serve --config /x` parses — but the dispatch used to
/// drop them, silently resolving the default XDG config instead. The
/// config is NOT loaded here: the `mcp` branch deliberately skips
/// `cfg.validate()` so an invalid `[[profiles]]` list cannot kill the
/// skills sidecar the vendor respawns over stdio. Harness tools load it
/// lazily and surface a failure as a tool error instead.
#[derive(Debug, Clone, Default)]
pub struct ConfigSource {
    pub path: Option<std::path::PathBuf>,
    pub profiles: Vec<String>,
}

impl ConfigSource {
    /// Load + validate on demand. Called per harness tool call, so a
    /// config the captain fixes mid-session is picked up without
    /// restarting the sidecar. `anchor` is the directory the delegate
    /// will run in; `None` walks from the sidecar's own.
    pub fn load(&self, anchor: Option<&std::path::Path>) -> anyhow::Result<crate::config::Config> {
        let mut cfg = crate::config::load(self.path.as_deref(), &self.profiles, anchor)?.config;
        // Cache only: the launcher already listed, and a tool call must not
        // wait on a vendor.
        crate::templates::expand(&mut cfg, crate::templates::SyncPolicy::Never)?.validate(&cfg)?;

        Ok(cfg)
    }

    /// The selection as `hyprpilot` argv, for a sidecar the vendor
    /// spawns. A vendor may filter the environment it hands an MCP
    /// server (codex does), and an inherited `HYPRPILOT_CONFIG_PROFILE`
    /// can name a different overlay than this launch's flags.
    pub fn args(&self) -> Vec<String> {
        self.path
            .iter()
            .map(|path| format!("--config={}", path.display()))
            .chain(self.profiles.iter().map(|name| format!("--config-profile={name}")))
            .collect()
    }
}

impl McpArgs {
    /// Dispatch the requested subcommand. Runs the stdio MCP server in
    /// the foreground; exits when the vendor closes the pipe.
    pub async fn run(self, config: ConfigSource) -> anyhow::Result<()> {
        match self.command {
            McpSubcommand::Serve(args) => tools::run_tools(args, config).await,
            McpSubcommand::Skills(args) => skills_server::run_skills(args, config).await,
            McpSubcommand::Harness(args) => harness_server::run_harness(args, config).await,
            McpSubcommand::Passthrough(args) => passthrough::run_passthrough(args, config).await,
        }
    }
}
