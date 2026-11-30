//! The agent harness — `list_profiles` / `spawn` / `session_send` /
//! `session_list` / `session_status` / `session_read` / `session_kill`.
//!
//! Turns the captain's profile registry into something a connected
//! agent can drive: pick a profile, run it, talk to it across turns,
//! read its transcript, kill it. Its own subcommand and its own
//! `ServerHandler`, so the skills server cannot serve `spawn` — the
//! gate is structural rather than a name check. Off by default because
//! a profile's `command` is an arbitrary binary.
//!
//! Every launch flows through `spawn::prepare`, the same path
//! `hyprpilot <profile>` uses, so prompt-source priority, the
//! `-- <args>` escape hatch, and cwd precedence cannot drift between
//! the CLI and this surface.

use std::sync::Arc;

use serde_json::{json, Value};

use super::sessions::{Session, SessionStatus, SessionTable, TurnOutcome};
use super::ConfigSource;
use crate::spawn::providers::HarnessProjection;
use crate::spawn::{LaunchOrigin, SpawnRequest};

/// Env stamp bounding recursive spawning. A spawned agent gets
/// `depth + 1`; at the launch's `[mcp.harness] maxDepth` a spawn is
/// refused.
///
/// The default of one means a spawned agent cannot spawn its own: the
/// lead delegates, the delegate works. A tree costs whatever its widest
/// level costs, and only the root can see it — `maxLiveSessions`, where
/// a captain sets one at all, bounds each sidecar separately, so N
/// delegates each spawning N is N² processes no single ceiling catches.
/// That is why raising `maxDepth` is a resource decision the captain
/// makes deliberately.
///
/// `spawn::prepare` writes it, so the depth that gated a session's
/// harness injection and the depth that session reports are the same
/// number.
pub(crate) const DEPTH_ENV: &str = "HYPRPILOT_SPAWN_DEPTH";

/// Scheme for a session addressed as an MCP resource.
///
/// Sessions are resources so a client can `subscriptions/listen` on one
/// handle and be WOKEN when its turn ends, instead of polling
/// `session_status` or watching `done.json` from a shell. The handle is
/// already the session's only identifier, so the URI is a rendering of
/// it rather than a second address.
pub(crate) const SESSION_URI_PREFIX: &str = "hyprpilot://sessions/";

/// The launchable-profile catalogue, as a resource.
///
/// Same payload and same DELEGATE SCOPE as `list_profiles` — the scope
/// is what a captain uses to keep a work session away from personal
/// profiles, so a resource that bypassed it would be a hole rather than
/// a convenience.
pub(crate) const PROFILES_URI: &str = "hyprpilot://profiles";

/// The session catalogue — what `session_list` returns.
///
/// The bare form cannot collide with a handle: every session URI carries
/// a `sessions/` prefix, so this is the index and those are its members.
pub(crate) const SESSIONS_URI: &str = "hyprpilot://sessions";

/// Render one view of a session as its resource URI. `SessionView::Status`
/// is the bare handle, so the URI that existed before the other views
/// were added still means what it meant.
pub(crate) fn session_view_uri(handle: &str, view: SessionView) -> String {
    format!("{SESSION_URI_PREFIX}{handle}{}", view.suffix())
}

/// Render one TURN's view of a session.
///
/// `Status`'s suffix is empty on the bare form — the handle alone IS the
/// status — so a turn-scoped URI names it explicitly; `…/turns/3` with
/// nothing after it would address a turn rather than a view of one.
pub(crate) fn session_turn_uri(handle: &str, turn: u32, view: SessionView) -> String {
    let view = match view {
        SessionView::Status => "/status",
        other => other.suffix(),
    };
    format!("{SESSION_URI_PREFIX}{handle}/turns/{turn}{view}")
}

/// Which projection of a session a URI addresses.
///
/// One session, three reads, so a caller fetches the part it wants
/// rather than the whole transcript and a `jq` pipeline. `Status` is the
/// bare handle; the others are `/<view>` suffixes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionView {
    /// What `session_status` returns — state, exit code, `hasResult`.
    Status,
    /// The latest turn's answer, extracted per vendor, or the upstream
    /// error when the run failed. The thing a caller almost always
    /// wanted, without the transcript it had to page to get it.
    Result,
    /// The raw event stream, capped. `session_read` remains the way to
    /// page a long one — a resource read has no cursor.
    Transcript,
    /// The vendor's stderr. Where a LAUNCH failure lands, with the
    /// transcript left empty — and the only place a run that answered
    /// but also warned says so, which `/result` cannot show because it
    /// consults stderr only when there is no answer.
    Stderr,
}

impl SessionView {
    fn parse(view: &str) -> Option<Self> {
        match view {
            "result" => Some(Self::Result),
            "status" => Some(Self::Status),
            "transcript" => Some(Self::Transcript),
            "stderr" => Some(Self::Stderr),
            _ => None,
        }
    }

    pub(crate) fn suffix(self) -> &'static str {
        match self {
            Self::Status => "",
            Self::Result => "/result",
            Self::Transcript => "/transcript",
            Self::Stderr => "/stderr",
        }
    }

    /// Every view, so `resources/list` and the tests enumerate one list.
    pub(crate) const ALL: [Self; 4] = [Self::Status, Self::Result, Self::Transcript, Self::Stderr];
}

/// Recover the handle and view from a session URI. `None` for any other
/// scheme or an unknown view, so `read_resource` rejects rather than
/// guesses — and so the subscription filter cannot acknowledge a URI
/// that could never be served.
pub(crate) fn parse_session_uri(uri: &str) -> Option<(&str, SessionView, Option<u32>)> {
    let rest = uri.strip_prefix(SESSION_URI_PREFIX).filter(|r| !r.is_empty())?;
    let Some((handle, tail)) = rest.split_once('/') else {
        return Some((rest, SessionView::Status, None));
    };
    if handle.is_empty() {
        return None;
    }
    // `turns/<n>/<view>` addresses ONE turn, which is how an earlier
    // turn's output stays reachable once later turns have run.
    if let Some(spec) = tail.strip_prefix("turns/") {
        let (turn, view) = spec.split_once('/')?;
        let turn: u32 = turn.parse().ok().filter(|t| *t > 0)?;
        return SessionView::parse(view).map(|v| (handle, v, Some(turn)));
    }
    SessionView::parse(tail).map(|v| (handle, v, None))
}

/// Recover just the handle. `None` for any other scheme.
pub(crate) fn session_handle_from_uri(uri: &str) -> Option<&str> {
    parse_session_uri(uri).map(|(handle, _, _)| handle)
}

// Every ceiling a real launch uses is seeded in `defaults.toml` and
// resolved by the launcher, which hands them to `Harness::new`. The
// fallbacks in `config::mcp` cover only a hand-started sidecar (via the
// clap defaults) and the fixtures below — nothing here reads them
// outside tests.
#[cfg(test)]
use crate::config::mcp::{DEFAULT_MAX_LIVE_SESSIONS, DEFAULT_MAX_SESSIONS, DEFAULT_MAX_SPAWN_DEPTH};

/// Cap on bytes returned by a single `session_read` / inline `spawn`
/// result. Well under Hermes' 150000-byte tool-output limit, so a
/// transcript never blows the caller's own budget.
const READ_CAP_BYTES: usize = 60_000;

/// Lines of transcript tail scanned for a turn's terminal marker.
/// Generous — a turn's closing events are the last handful — but
/// bounded, because `session_status` is advertised as the cheap poll.
const TERMINAL_SCAN_LINES: usize = 200;
/// How long `wait: true` holds a call by default. Under every client's
/// own cut-off: opencode abandons a tool call at 60 s, Codex and Hermes
/// at 300 s — a wait that outlives its caller only loses the result.
const DEFAULT_TIMEOUT_SECS: u64 = 45;

/// How often a follow re-checks the transcript for new bytes. The file
/// is append-only and a quarter-second lag is invisible next to model
/// latency, so a platform-specific file watcher would buy nothing.
const WATCH_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// Live-follow options for `session_read`.
///
/// **How streaming actually works here.** An MCP tool call returns one
/// result — there is no way to stream the *result* incrementally. What
/// the spec does give us is `notifications/progress`: when the caller
/// includes a `progressToken` in the request's `_meta`, the server may
/// push notifications *during* the call. So a follow streams each new
/// chunk as a progress notification and still returns the accumulated
/// text at the end. Clients that render progress show output live;
/// clients that do not still get everything in the final result.
///
/// **There is deliberately no server-side time limit.** The caller ends
/// a follow by cancelling the request (`notifications/cancelled`),
/// which trips [`WatchOptions::cancel`], or by passing its own
/// `timeout_seconds`. The agent decides how long to watch; the server
/// does not second-guess it.
pub(crate) struct WatchOptions {
    /// Optional self-imposed limit. `None` follows until the session
    /// exits or the caller cancels.
    pub seconds: Option<u64>,
    /// Where to push live chunks, when the caller supplied a progress
    /// token. `None` degrades to a plain long poll.
    pub sink: Option<ProgressSink>,
    /// Tripped when the client cancels the request.
    pub cancel: tokio_util::sync::CancellationToken,
}

/// What a follow saw.
///
/// Only whether the session ended. A follow used to also accumulate the
/// text it streamed, so the result could hand that buffer back — but
/// the buffer was capped by keeping its NEWEST bytes while the cursor
/// advanced past the discarded ones, which made the dropped prefix
/// unreachable. Results now re-read the transcript from disk instead,
/// so there is nothing to accumulate and nothing to drop: the
/// notifications stream every chunk, and the result pages losslessly.
pub(crate) struct FollowResult {
    pub finished: bool,
}

/// Streams transcript chunks to the caller as progress notifications.
pub(crate) struct ProgressSink {
    pub peer: rmcp::service::Peer<rmcp::service::RoleServer>,
    pub token: rmcp::model::ProgressToken,
}

impl ProgressSink {
    async fn push(&self, chunk: &str, bytes_so_far: u64) {
        // `#[non_exhaustive]` forbids the struct literal, so build via
        // `new` and set the owned instance's fields — the same pattern
        // `structured_with_text` uses for `CallToolResult`.
        //
        // Bytes read is the only monotonic measure available: the total
        // is genuinely unknown until the agent decides to stop.
        let mut param = rmcp::model::ProgressNotificationParam::new(self.token.clone(), bytes_so_far as f64);
        param.message = Some(chunk.to_string());
        let _ = self.peer.notify_progress(param).await;
    }
}

/// Which profiles THIS sidecar may drive, compiled once.
///
/// The launcher resolves the picked profile's `[mcp.harness]` scope and
/// passes it down as `--include-profile` / `--exclude-profile`; this is
/// that scope in matchable form. Independent of — and ANDed with — the
/// target's own `[profiles.harness]` opt-in, which is global and says
/// nothing about who is delegating.
#[derive(Debug, Default)]
pub(crate) struct DelegatePolicy {
    /// `None` applies no allow-filter. An empty set matches nothing,
    /// which is how `--no-delegates` is carried.
    include: Option<globset::GlobSet>,
    exclude: globset::GlobSet,
}

impl DelegatePolicy {
    /// Compile the argv globs. Errors rather than skipping a malformed
    /// pattern: dropping one from `exclude` silently WIDENS what an
    /// agent may launch, and the launcher only ever emits patterns
    /// `Config::validate` already accepted — so a bad one here was
    /// hand-written and deserves to fail loudly at startup.
    pub(crate) fn new(include: Option<&[String]>, exclude: &[String]) -> Result<Self, String> {
        Ok(Self {
            include: include.map(compile_globs).transpose()?,
            exclude: compile_globs(exclude)?,
        })
    }

    /// Whether this sidecar may drive `profile_id`. Exclude beats
    /// include, mirroring the tool-policy convention.
    pub(crate) fn allows(&self, profile_id: &str) -> bool {
        if self.exclude.is_match(profile_id) {
            return false;
        }

        match self.include.as_ref() {
            Some(set) => set.is_match(profile_id),
            None => true,
        }
    }

    /// Whether any filter is in force — drives the wording of the
    /// "nothing available" message, so a captain looking for the wrong
    /// knob is not sent to `[profiles.harness]` when the launch scope is
    /// what excluded everything.
    fn is_scoped(&self) -> bool {
        self.include.is_some() || !self.exclude.is_empty()
    }
}

fn compile_globs(patterns: &[String]) -> Result<globset::GlobSet, String> {
    let mut builder = globset::GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(globset::Glob::new(pattern).map_err(|err| format!("`{pattern}` is not a valid glob: {err}"))?);
    }
    builder.build().map_err(|err| format!("glob set: {err}"))
}

pub(crate) struct Harness {
    config: ConfigSource,
    pub(crate) sessions: Arc<SessionTable>,
    depth: usize,
    max_depth: usize,
    max_sessions: usize,
    /// Ceiling on concurrently *running* sessions, `0` for none. Depth
    /// bounds recursion; this bounds breadth. A profile's `command` is
    /// an arbitrary binary, so this is the number that decides whether
    /// one sidecar can exhaust the host — off by default because only
    /// the captain knows what their machine can carry.
    max_live_sessions: usize,
    delegates: DelegatePolicy,
    /// `[mcp.harness.mcp]` from the profile that launched this sidecar,
    /// folded over every delegate's own resolved `[mcp]`.
    delegate_mcp: Option<crate::config::McpConfig>,
}

impl Harness {
    pub(crate) fn new(
        config: ConfigSource,
        max_sessions: usize,
        max_live_sessions: usize,
        max_depth: usize,
        delegates: DelegatePolicy,
        delegate_mcp: Option<crate::config::McpConfig>,
    ) -> Self {
        let depth = std::env::var(DEPTH_ENV)
            .ok()
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(0);

        Self {
            config,
            sessions: SessionTable::new(),
            depth,
            max_depth,
            max_sessions,
            max_live_sessions,
            delegates,
            delegate_mcp,
        }
    }

    /// Both gates a launch must clear, in the order whose error is most
    /// actionable: the launch-local scope first (the captain edits the
    /// profile they are running), then the target's global opt-in.
    ///
    /// An id matching no configured profile clears both, so the resolver
    /// keeps owning "unknown profile" — reporting a scope refusal for a
    /// typo would send the caller hunting a gate that is not the problem.
    fn check_delegable(&self, cfg: &crate::config::Config, profile_id: &str) -> Result<(), String> {
        if !cfg.profiles.iter().any(|profile| profile.id == profile_id) {
            return Ok(());
        }
        if !self.delegates.allows(profile_id) {
            return Err(format!(
                "profile `{profile_id}` is outside this session's delegate scope. The profile that \
                 launched this session sets `[mcp.harness] includeProfiles` / `excludeProfiles`; \
                 widen it there to reach `{profile_id}`. Call `list_profiles` for what is in scope."
            ));
        }
        if !harness_allows(cfg, profile_id) {
            return Err(format!(
                "profile `{profile_id}` is not available to the harness. Declare `[profiles.harness]` on it to \
                 opt in — the harness runs only the profiles the captain nominated. \
                 Call `list_profiles` for the ones that are available."
            ));
        }

        Ok(())
    }

    fn check_capacity(&self) -> Result<(), String> {
        if self.depth >= self.max_depth {
            return Err(format!(
                "spawn refused: this session is at the delegation limit \
                 (depth {}, `[mcp.harness] maxDepth` = {}). Raise it on the profile that \
                 launched this session if the extra level is worth the fan-out.",
                self.depth, self.max_depth
            ));
        }
        if self.max_live_sessions > 0 {
            let live = self.sessions.live();
            if live >= self.max_live_sessions {
                return Err(format!(
                    "spawn refused: {live} sessions already running (`[mcp.harness] maxLiveSessions` = {}). \
                     Call `session_kill` on a finished or runaway session first, or raise the ceiling on \
                     the profile that launched this session.",
                    self.max_live_sessions
                ));
            }
        }

        Ok(())
    }

    /// Shared body of `spawn` and `session_send`: resolve, launch, optionally
    /// wait, and report. `resume_id` distinguishes the two — `None`
    /// starts a fresh conversation.
    async fn launch(&self, args: LaunchToolArgs, resume: Option<ResumeTarget>) -> Result<Value, String> {
        self.check_capacity()?;
        reject_executable_overrides(&args.with_config)?;

        let cfg = self.config.load(args.cwd.as_deref()).map_err(|err| {
            format!(
                "could not load hyprpilot config: {err:#}. The skills surface is unaffected; fix the config and retry."
            )
        })?;
        // Both `spawn` and `session_send` land here — `session_send`
        // fills `args.profile` from its session first — so one check
        // covers the whole surface. Gating only `list_profiles` would
        // leave a hidden profile reachable by anyone holding its id.
        self.check_delegable(&cfg, &args.profile)?;

        let projection = HarnessProjection {
            structured_output: true,
        };
        let request = SpawnRequest {
            profile_id: Some(args.profile.clone()),
            prompt: Some(args.prompt.clone()),
            cwd: args.cwd.clone(),
            mode: args.mode.clone(),
            config_patches: args.with_config.clone(),
            provider_args: args.args.clone(),
            // The harness never has stdin to offer — `prepare` also
            // refuses to read the real fd0, which is the MCP transport.
            stdin_consumed: true,
            // `prepare` stamps this onto the vendor's environment and
            // gates the delegate's own harness injection on it.
            spawn_depth: self.depth + 1,
            mcp_overlay: self.delegate_mcp.clone(),
            // A delegate's own harness reads the layers this one does.
            config: self.config.clone(),
            resume: resume
                .as_ref()
                .map(|target| crate::spawn::providers::Resume::Session(target.resume_token.clone())),
        };

        let prepared = crate::spawn::prepare(&cfg, request, LaunchOrigin::Harness, Some(&projection))
            .map_err(|err| format!("could not resolve profile `{}`: {err:#}", args.profile))?;

        let provenance = super::sessions::Provenance {
            program: prepared.command.program.clone(),
            argv: crate::spawn::providers::redacted_argv(&prepared.command.args),
            env_keys: prepared.command.env.keys().cloned().collect(),
            model: prepared.model.clone(),
            effort: prepared.effort.clone(),
            mode: prepared.mode.clone(),
            prompt_bytes: args.prompt.len(),
        };

        // A resume KEEPS the caller's handle. The conversation is the
        // same one, so its id should be too — a caller that spawned once
        // never has to notice that a later turn is a different process,
        // and an N-turn conversation costs one table entry and one
        // transcript rather than N.
        let (handle, resume_from, turn_now) = match resume.as_ref() {
            Some(target) => {
                let handle = target.handle.clone();
                let turn = self
                    .sessions
                    .respawn(&handle, prepared.command, provenance)
                    .map_err(|err| match err {
                        super::sessions::RespawnError::Unknown => {
                            format!("unknown session `{handle}`. Call `session_list` for live handles.")
                        }
                        super::sessions::RespawnError::Busy => format!(
                            "session `{handle}` already has a turn in flight — no vendor supports two \
                             concurrent turns on one conversation. Send again with `steer: true` to \
                             interrupt that turn and take the conversation this way instead, or poll \
                             `session_status` and send once it reports `exited`."
                        ),
                        super::sessions::RespawnError::Spawn(err) => {
                            format!("could not start the next turn: {err:#}")
                        }
                    })?;
                // Zero: a new turn writes a new file, so its start IS
                // byte 0. Stat'ing the file here instead would skip
                // whatever the child had already written between spawn
                // and the stat — permanently, since offsets only move
                // forward.
                (handle, 0, turn)
            }
            None => {
                let handle = self
                    .sessions
                    .spawn(
                        prepared.command,
                        prepared.profile_id.clone(),
                        prepared.provider,
                        provenance,
                        super::sessions::LaunchShape {
                            // `cwd` is overwritten with the RESOLVED one
                            // inside `spawn`; the rest are the caller's
                            // inputs, replayed verbatim on later turns.
                            cwd: None,
                            mode: args.mode.clone(),
                            with_config: args.with_config.clone(),
                            args: args.args.clone(),
                        },
                    )
                    .map_err(|err| format!("could not spawn session: {err:#}"))?;
                // Bound the table now that it just grew.
                self.sessions.evict_exited_over(self.max_sessions);

                (handle, 0, 1)
            }
        };

        tracing::info!(
            %handle,
            profile = %prepared.profile_id,
            provider = prepared.provider.wire_id(),
            resumed = resume.is_some(),
            "mcp harness: turn started"
        );

        if !args.wait {
            return Ok(self.describe(&handle, None, Some(resume_from), turn_now));
        }

        // Waiting IS following: stream the transcript to the caller
        // while the agent works, rather than sitting silent for minutes
        // and dumping everything at the end. Same loop `session_read`
        // uses, so a `spawn` and a follow-up follow behave identically.
        let watch = WatchOptions {
            seconds: Some(args.timeout_seconds),
            sink: args.sink,
            cancel: args.cancel.unwrap_or_default(),
        };
        let followed = self.follow(&handle, turn_now, resume_from, &watch).await;
        let finished = followed.finished;

        // Whether it finished or timed out, the transcript is on disk —
        // harvest the vendor session id either way so a follow-up
        // `session_send` works even for a turn that outran its timeout.
        self.harvest(&handle);

        if !finished {
            tracing::info!(%handle, secs = args.timeout_seconds, "mcp harness: turn outlived its timeout");
        }

        Ok(self.describe(&handle, Some(finished), Some(resume_from), turn_now))
    }

    /// Follow a session's transcript from `from`, pushing each new chunk
    /// to the caller's progress sink.
    ///
    /// Ends when the agent exits, when the caller cancels the request,
    /// or when `watch.seconds` elapses — whichever comes first. Returns
    /// what it saw, where it stopped, and whether the agent finished.
    async fn follow(&self, handle: &str, turn: u32, from: u64, watch: &WatchOptions) -> FollowResult {
        // The turn the CALLER is reading, not whatever is current. A
        // cursor names its turn, so streaming `turns_path()` would pair
        // one turn's byte offset with another turn's file.
        let Some((turns, mut completion)) = self
            .sessions
            .with(handle, |session| (session.turn_transcript(turn), session.completion()))
        else {
            return FollowResult { finished: true };
        };

        let deadline = watch
            .seconds
            .map(|secs| tokio::time::Instant::now() + std::time::Duration::from_secs(secs));
        let mut cursor = from;

        loop {
            let (chunk, _truncated, next) = read_from(&turns, cursor);
            if !chunk.is_empty() {
                if let Some(sink) = watch.sink.as_ref() {
                    sink.push(&chunk, next).await;
                }
                cursor = next;
                // Keep draining while output flows; only park once the
                // file has nothing new.
                continue;
            }
            if completion.borrow().is_some() {
                return FollowResult { finished: true };
            }
            if watch.cancel.is_cancelled() {
                tracing::debug!(%handle, "mcp harness: follow ended by client cancellation");
                return FollowResult { finished: false };
            }
            if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                return FollowResult { finished: false };
            }

            tokio::select! {
                _ = watch.cancel.cancelled() => {
                    tracing::debug!(%handle, "mcp harness: follow ended by client cancellation");
                    return FollowResult { finished: false };
                }
                // Either the child exited or the poll interval elapsed —
                // loop round to drain whatever it wrote on the way out.
                _ = tokio::time::timeout(WATCH_POLL, completion.changed()) => {}
            }
        }
    }

    /// Read back the vendor's own session id from the transcript.
    ///
    /// All three vendors mint their own and report it under a DIFFERENT
    /// key — `session_id` (claude), `thread_id` (codex), `sessionID`
    /// (opencode) — each verified against the installed CLI. Scanned
    /// rather than assumed positional because the emitting event is not
    /// always the first line.
    fn harvest(&self, handle: &str) {
        let Some(path) = self.sessions.with(handle, |session| session.turns_path()) else {
            return;
        };
        let Ok(body) = std::fs::read_to_string(&path) else {
            return;
        };
        let Some(id) = vendor_session_id(&body) else {
            return;
        };
        // `last_turn_at` stays put: it is when a turn STARTED, and a
        // harvest is a read. Moving it reordered `session_list` and spared
        // a polled session from eviction.
        self.sessions.with_mut(handle, |session| {
            if session.resume_token.is_none() {
                session.resume_token = Some(id.clone());
            }
        });
    }

    /// The result shape shared by `spawn` and `session_send`.
    ///
    /// `turn_start` is the START of this turn, not the end. The result
    /// re-reads the transcript forward from there rather than handing
    /// back the follow's in-memory buffer: that buffer is trimmed to
    /// [`READ_CAP_BYTES`] by keeping its NEWEST bytes, while the cursor
    /// advances past the discarded ones — so anything dropped became
    /// unreachable, offsets only moving forward. Reading from the file
    /// makes `nextOffset` the first byte NOT returned, so a caller that
    /// keeps paging reconstructs the whole transcript.
    /// `turn` names WHICH turn's transcript to read. A completed task is
    /// immutable per SEP-2663, so reading `turns_path()` — the current
    /// turn — made a finished task's result change into a later turn's
    /// output the moment `session_send` ran.
    fn describe(&self, handle: &str, finished: Option<bool>, turn_start: Option<u64>, turn: u32) -> Value {
        let Some(snapshot) = self.sessions.with(handle, |session| {
            // THIS turn's outcome, never the session's live one: once
            // turn N+1 starts, the session reads `running` — and a
            // finished turn N reporting that (with no exit code and a
            // fresh cursor) is a terminal task changing under its caller.
            let (status, exit_code) = match session.turn_record(turn).map(|record| record.outcome) {
                Some(TurnOutcome::Exited(code)) => (SessionStatus::Exited, Some(code)),
                Some(TurnOutcome::Killed | TurnOutcome::Steered) => (
                    SessionStatus::Exited,
                    (session.turn == turn).then(|| session.exit_code()).flatten(),
                ),
                Some(TurnOutcome::Running) | None => (session.status(), session.exit_code()),
            };
            (
                session.profile_id.clone(),
                session.provider,
                status,
                exit_code,
                session.turn_transcript(turn),
            )
        }) else {
            return json!({ "session": handle, "status": "exited" });
        };
        let (profile, provider_kind, status, exit_code, turns) = snapshot;
        let provider = provider_kind.wire_id();

        let mut out = json!({
            "session": handle,
            "profile": profile,
            "provider": provider,
            "status": status.as_str(),
        });
        if let Some(code) = exit_code {
            out["exitCode"] = json!(code);
        }
        if finished == Some(false) {
            out["timedOut"] = json!(true);
        }
        out["sessionInfo"] = self.provenance(handle, turn);
        // Read forward from where this turn began, so the documented
        // "poll `session_read { session, cursor }`" loop reconstructs the
        // transcript with no gap — however far the turn overran the cap.
        if let Some(start) = turn_start {
            let (text, truncated, next) = read_from(&turns, start);
            out["text"] = json!(text);
            // Absent `nextCursor` means "finished AND fully read". A
            // running session always gets one: without a resume point a
            // poller would fall back to `tail` and lose its place.
            if truncated || status != SessionStatus::Exited {
                out["nextCursor"] = json!(encode_cursor(turn, next));
            }
        }
        // The answer itself, for a finished turn — what `/result` serves.
        // `text` is the transcript from the turn's FIRST byte, capped, so
        // a long turn's answer (which comes last) can fall outside it.
        if status == SessionStatus::Exited {
            let body = std::fs::read_to_string(&turns).unwrap_or_default();
            match super::transcript::extract(&body, provider_kind) {
                super::transcript::Answer::Pending => {}
                answer => out["answer"] = json!(answer.render()),
            }
        }

        out
    }

    pub(crate) fn list_profiles(&self) -> Result<(String, Value), String> {
        let cfg = self
            .config
            .load(None)
            .map_err(|err| format!("could not load hyprpilot config: {err:#}"))?;
        // A profile the captain took off the harness is absent here AND
        // refused by `launch` — the listing is the discoverability half,
        // not the gate. `hyprpilot profiles` still shows it: this is a
        // harness policy, not a "hide it from the captain" one.
        // A profile whose patches fail to resolve falls back to its
        // UNPATCHED base, so `harness_enabled` reads false even when the
        // patch that opts it in is the thing that broke. Keep those rows:
        // they carry the error, and a silently-missing profile is the
        // worst way to report a broken config.
        // The delegate scope filters FIRST and unconditionally: it
        // matches on the id alone, which needs no resolution, so unlike
        // `harness_enabled` it cannot be wrong about a profile whose
        // patches failed — and a profile outside this session's scope is
        // not its business even to report an error about.
        let profiles: Vec<_> = crate::spawn::list_profiles(&cfg, None, &[])
            .into_iter()
            .filter(|profile| self.delegates.allows(&profile.id))
            .filter(|profile| profile.harness_enabled || profile.error.is_some())
            // `spawn` refuses a provider that may not be driven whatever its
            // `harness` block says, so listing it would offer a launch that
            // always fails.
            .filter(|profile| {
                cfg.agents
                    .agents
                    .iter()
                    .find(|agent| agent.id == profile.agent)
                    .is_none_or(|agent| agent.provider.capabilities().driven)
            })
            .collect();
        let summary = profiles_table(&profiles, self.delegates.is_scoped());

        Ok((summary, json!({ "profiles": profiles })))
    }

    /// One session's state, without its transcript.
    ///
    /// `session_list` returns these same fields for every session and
    /// `session_read` returns the transcript itself, which runs to tens
    /// of kilobytes. This is the cheap poll: a handle lookup plus one
    /// `stat`.
    /// What to say when a finished turn produced no answer.
    ///
    /// Three shapes, each landing somewhere different, and checking only one
    /// is how a billing failure reports as "the agent returned nothing".
    /// The launch-failure label is claimed ONLY when the transcript is empty
    /// on the first turn — otherwise the session plainly did start, and
    /// stderr is just whatever it warned about.
    fn no_answer(stderr: &std::path::Path, exit_code: Option<i32>, turn: u32, body: &str) -> String {
        let dump = std::fs::read_to_string(stderr).unwrap_or_default();
        let dump = dump.trim();
        let code = exit_code.map_or_else(|| "?".to_string(), |c| c.to_string());
        if dump.is_empty() {
            return format!("error: the session exited with code {code} and produced no answer");
        }
        // Per-turn stderr makes this exact rather than a guess: an
        // empty transcript beside a non-empty stderr means THIS turn
        // never got going, whichever turn it is. With one shared stderr
        // it could have been an earlier turn's wreckage.
        if body.trim().is_empty() {
            return format!("error: turn {turn} failed to launch\n\n{dump}");
        }
        format!("error: turn {turn} produced no answer (exit {code}). Its stderr:\n\n{dump}")
    }

    /// One view of a session, for `resources/read`. Reads whole files,
    /// unlike the status poll below.
    ///
    /// Returns the text plus whether the session has FINISHED, which
    /// decides the cache ttl at the call site: a running session's
    /// result and transcript change under the caller, so promising a day
    /// of freshness for them would be a lie the notification cannot
    /// correct in time.
    pub(crate) fn session_view(
        &self,
        handle: &str,
        view: SessionView,
        turn: Option<u32>,
    ) -> Result<(String, bool), String> {
        if view == SessionView::Status {
            let (_, payload) = self.session_status(handle, turn)?;
            // The addressed TURN's state, not the session's: an earlier
            // turn is immutable however the session is doing now, and the
            // ttl at the call site is a claim about this view alone.
            let finished = payload.get("turnFinished").and_then(Value::as_bool).unwrap_or(false);
            let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
            return Ok((text, finished));
        }

        let found = self.sessions.with(handle, |session| {
            let wanted = turn.unwrap_or(session.turn);
            (
                session.turn_transcript(wanted),
                session.turn_stderr(wanted),
                session.turn_dir(wanted),
                session.exit_code(),
                session.turn,
                wanted,
                session.provider,
                session.status() == SessionStatus::Exited,
            )
        });
        let Some((path, stderr, turn_dir, exit_code, current, wanted, provider, exited_now)) = found else {
            return Err(format!(
                "unknown session `{handle}`. Call `session_list` for live handles."
            ));
        };
        // A turn the session never reached has no directory to read.
        if wanted > current || !turn_dir.exists() {
            return Err(format!(
                "session `{handle}` has no turn {wanted} — it is on turn {current}."
            ));
        }
        // Only the CURRENT turn can still be running; an earlier one is
        // finished by definition, so its views are cacheable even while
        // the session works on something else.
        let finished = exited_now || wanted < current;
        let turn = wanted;

        let text = match view {
            SessionView::Status => unreachable!("handled above"),
            SessionView::Result => {
                // The turn's OWN file. No offsets and no boundary
                // hunting: a turn writes into `turns/<n>/`, so its
                // output is a whole file rather than a byte range of a
                // shared one, and reading it cannot reach into the next
                // turn's.
                let body = std::fs::read_to_string(&path).unwrap_or_default();
                if !finished {
                    // The turn has not produced its answer yet, and the
                    // previous turn's answer is a different question.
                    String::new()
                } else {
                    match super::transcript::extract(&body, provider) {
                        // Finished with nothing of its own: killed
                        // mid-run, or it died. Say which.
                        super::transcript::Answer::Pending => Self::no_answer(&stderr, exit_code, turn, &body),
                        answer => answer.render(),
                    }
                }
            }
            SessionView::Stderr => {
                // This turn's own stderr. Nothing from an earlier turn
                // can appear here, which is what makes "stderr is
                // non-empty" mean THIS turn wrote it.
                let (tail, truncated) = tail_of(&stderr, usize::MAX);
                if truncated {
                    format!("[earlier output omitted]\n{tail}")
                } else {
                    tail
                }
            }
            SessionView::Transcript => {
                // Capped like `session_read`, and truncated from the
                // FRONT: the answer is at the end, so dropping the head
                // keeps what a caller reading a transcript came for.
                let (tail, truncated) = tail_of(&path, usize::MAX);
                if truncated {
                    format!("[earlier events omitted — page the full stream with `session_read`]\n{tail}")
                } else {
                    tail
                }
            }
        };

        Ok((text, finished))
    }

    /// One session's state without its transcript — the cheap poll: a
    /// handle lookup plus one `stat`.
    ///
    /// `turn` addresses ONE turn of the conversation and defaults to the
    /// current one. Everything turn-scoped in the payload — the byte
    /// count, `hasResult`, the exit code and the file paths — follows it,
    /// so a read of `…/turns/2/status` describes turn 2 rather than
    /// whatever the session is doing now.
    pub(crate) fn session_status(&self, handle: &str, turn: Option<u32>) -> Result<(String, Value), String> {
        let row = self
            .sessions
            .with(handle, |session| {
                let wanted = turn.unwrap_or(session.turn);
                if wanted == 0 || wanted > session.turn {
                    return Err(format!(
                        "session `{handle}` has no turn {wanted} — it is on turn {}.",
                        session.turn
                    ));
                }
                let turns = session.turn_transcript(wanted);
                let transcript_bytes = std::fs::metadata(&turns).map(|m| m.len()).unwrap_or(0);
                let outcome = session
                    .turn_record(wanted)
                    .map_or(super::sessions::TurnOutcome::Running, |record| record.outcome);
                // An earlier turn has ended whatever the session is doing
                // now; only the one in flight can still change under the
                // caller.
                let finished = wanted < session.turn || outcome != super::sessions::TurnOutcome::Running;
                let mut out = json!({
                    "session": session.handle,
                    "profile": session.profile_id,
                    "provider": session.provider.wire_id(),
                    // The SESSION's state. The addressed turn's own is
                    // `turnFinished` and the `turns` list below — for the
                    // current turn they say the same thing, and for an
                    // earlier one they answer different questions.
                    "status": session.status().as_str(),
                    "createdAt": unix_secs(session.created_at),
                    "lastTurnAt": unix_secs(session.last_turn_at),
                    // Which turn of the conversation this describes. A
                    // caller polling across several turns cannot
                    // otherwise tell whether the `exited` it sees is the
                    // turn it sent or the previous one still being
                    // reported.
                    "turn": wanted,
                    // Not derivable from `hasResult`: a turn that ended
                    // without an answer and a turn still working both
                    // report `hasResult: false`.
                    "turnFinished": finished,
                    // Where this turn's output lives. The cheap poll is
                    // where a caller learns the turn is worth reading, so
                    // it is also where the paths belong.
                    "files": session_files(session, wanted),
                    "transcriptBytes": transcript_bytes,
                    // Only meaningful once the turn has ENDED, and read
                    // from the tail. Both halves are load-bearing:
                    //
                    // - A running session is never "done". opencode emits
                    //   a `text` part for every completed sentence, so
                    //   asking mid-run reports the first one as the
                    //   answer.
                    //   Scoped to the ADDRESSED turn's own file, so a
                    //   neighbouring turn's marker cannot make this one
                    //   read as finished.
                    "hasResult": finished && tail_has_terminal_result(&turns),
                });
                // This turn's own code, off its record. A kill produces
                // `-1`, which says nothing — the `turns` row's `killed`
                // is the fact worth reporting, so no code is emitted for
                // one.
                if let super::sessions::TurnOutcome::Exited(code) = outcome {
                    out["exitCode"] = json!(code);
                }
                // Every turn and how it ended, so one read answers
                // "which turns exist and which is worth fetching"
                // instead of walking `…/turns/<n>/status` until one
                // 404s. Bounded by the turn count, and each row is three
                // fields — the transcripts stay behind their own URIs.
                out["turns"] = json!((1..=session.turn)
                    .filter_map(|n| session.turn_record(n))
                    .map(|record| {
                        let (state, code) = match record.outcome {
                            super::sessions::TurnOutcome::Running => ("running", None),
                            super::sessions::TurnOutcome::Exited(code) => ("exited", Some(code)),
                            // The exit code a kill produces is `-1`,
                            // which says nothing — the stamp is the
                            // fact worth reporting.
                            super::sessions::TurnOutcome::Killed => ("killed", None),
                            // Superseded, not cancelled — a later turn
                            // of this same conversation carries on from
                            // whatever it had written.
                            super::sessions::TurnOutcome::Steered => ("steered", None),
                        };
                        let mut row = json!({
                            "turn": record.turn,
                            "status": state,
                            "uri": session_turn_uri(&session.handle, record.turn, SessionView::Result),
                        });
                        if let Some(code) = code {
                            row["exitCode"] = json!(code);
                        }
                        row
                    })
                    .collect::<Vec<_>>());

                Ok(out)
            })
            .ok_or_else(|| format!("unknown session `{handle}`. Call `session_list` for live handles."))??;

        Ok((status_summary(&row), row))
    }

    pub(crate) async fn spawn(&self, args: LaunchToolArgs) -> Result<Value, String> {
        self.launch(args, None).await
    }

    /// Send another message to a session, resuming it first if its
    /// process has already exited.
    ///
    /// The caller does not have to know which state the session is in.
    /// The result says which path was taken, because "resumed a finished
    /// conversation" and "the agent was still going" are materially
    /// different things to a caller deciding what to do next.
    ///
    /// `steer` decides what happens when a turn IS in flight: without
    /// it the send is refused, with it the turn in flight is interrupted
    /// and this prompt becomes the next turn of the same conversation.
    /// It is opt-in because interrupting discards whatever the agent had
    /// not yet finished — a caller that merely raced a running turn
    /// wants the refusal, not a cancellation it did not ask for.
    pub(crate) async fn session_send(&self, handle: &str, args: LaunchToolArgs, steer: bool) -> Result<Value, String> {
        // Harvest lazily. A detached launch — now the default — returns
        // before the waiting path ever runs, so its session has no resume
        // token yet; without this it could never be resumed, and the
        // branch below would blame a failed first turn for a session that
        // is perfectly healthy.
        self.harvest(handle);

        let (target, shape) = self
            .sessions
            .with(handle, |session| {
                (
                    ResumeTarget {
                        handle: session.handle.clone(),
                        profile_id: session.profile_id.clone(),
                        resume_token: session.resume_token.clone().unwrap_or_default(),
                        has_resume_token: session.resume_token.is_some(),
                    },
                    session.launch.clone(),
                )
            })
            .ok_or_else(|| format!("unknown session `{handle}`. Call `session_list` for live handles."))?;

        // Checked BEFORE any interrupt. A steer against a turn whose
        // vendor id has not landed yet would terminate the agent and
        // then have nothing to resume against — so the refusal has to
        // come while the turn is still alive.
        if !target.has_resume_token {
            return Err(format!(
                "session `{handle}` cannot be resumed — the vendor has not reported a session id for it. \
                 Either its first turn failed before the agent started, or that turn is still too young to \
                 have emitted one — check `session_read`."
            ));
        }

        // Interrupt before resolving anything else: the replacement turn
        // is an ordinary resume, and everything below it is the same
        // code an idle session takes.
        let interrupted = if steer {
            let (turn, guard) = self.sessions.interrupt(handle).await.map_err(|err| match err {
                super::sessions::InterruptError::Unknown => {
                    format!("unknown session `{handle}`. Call `session_list` for live handles.")
                }
                super::sessions::InterruptError::Steering => format!(
                    "session `{handle}` is already being steered — another `session_send` is interrupting its \
                     turn right now. Wait for that one to land, then send again."
                ),
            })?;
            if let Some(turn) = turn {
                tracing::info!(%handle, turn, "mcp harness: turn interrupted to steer");
            }
            // The guard rides the rest of this call: it is released when
            // the replacement turn has started, or when an error below
            // abandons it.
            Some((turn, guard))
        } else {
            None
        };

        // The "still running" refusal lives in `SessionTable::respawn`,
        // under the table lock. Checking it here as well would only be a
        // second chance to lose the race — the lock is what actually
        // guarantees one turn at a time.
        // A conversation's working directory is part of its IDENTITY,
        // not per-turn options. Every one of them is replayed from the
        // session unless this turn overrides it explicitly. Dropping any
        // of them relaunched turn 2 differently from turn 1 in silence —
        // most visibly `cwd`, which claude keys its conversation store
        // by, so a resume from elsewhere failed with a bare "No
        // conversation found with session ID" for a perfectly healthy
        // session.
        let args = LaunchToolArgs {
            profile: target.profile_id.clone(),
            cwd: args.cwd.clone().or(shape.cwd),
            mode: args.mode.clone().or(shape.mode),
            with_config: if args.with_config.is_empty() {
                shape.with_config
            } else {
                args.with_config.clone()
            },
            args: if args.args.is_empty() {
                shape.args
            } else {
                args.args.clone()
            },
            ..args
        };
        let mut out = self.launch(args, Some(target)).await?;
        match interrupted.as_ref().and_then(|(turn, _)| *turn) {
            Some(turn) => {
                out["delivery"] = json!("steered");
                out["interruptedTurn"] = json!(turn);
            }
            None => out["delivery"] = json!("resumed"),
        }

        Ok(out)
    }

    /// What this session was launched with — the audit view. argv is
    /// redacted at capture (flag names survive, value payloads become
    /// size placeholders) because it carries the system prompt and, for
    /// some vendors, MCP bearer tokens.
    /// `turn` names WHICH turn's launch to describe. A turn's argv, pid
    /// and file paths are recorded on its own `TurnRecord`, because the
    /// session's are overwritten by every later turn — so a terminal
    /// SEP-2663 task keeps reporting the bytes it reported.
    fn provenance(&self, handle: &str, turn: u32) -> Value {
        self.sessions
            .with(handle, |session| {
                // The turn's own record, falling back to the session's
                // live provenance for a turn that has none (only
                // possible for a turn number that never ran, which the
                // callers already reject).
                let record = session.turn_record(turn);
                let prov = record
                    .as_ref()
                    .map_or_else(|| session.provenance.clone(), |record| record.provenance.clone());
                json!({
                    "profile": session.profile_id,
                    "provider": session.provider.wire_id(),
                    "model": prov.model,
                    "effort": prov.effort,
                    "mode": prov.mode,
                    "cwd": session.launch.cwd.as_ref().map(|c| c.display().to_string()),
                    "startedAt": unix_secs(session.created_at),
                    // THIS turn's start and pid, not the session's
                    // running ones — both are overwritten by every later
                    // turn, which is what made a terminal task's payload
                    // change under a caller who re-polled it.
                    "turnStartedAt": record.as_ref().map_or_else(
                        || unix_secs(session.last_turn_at),
                        |record| unix_secs(record.started_at_wall),
                    ),
                    "pid": record.as_ref().map_or_else(|| session.pid(), |record| record.pid),
                    "files": session_files(session, turn),
                    "command": prov.program,
                    "argv": prov.argv,
                    "envKeys": prov.env_keys,
                    "promptBytes": prov.prompt_bytes,
                })
            })
            .unwrap_or(Value::Null)
    }

    /// Which session and turn a resource read answered for, and the
    /// files behind it.
    ///
    /// A resource read is text alone, so without this a caller holding
    /// the answer cannot say which file it came from — the one thing
    /// `sessionInfo.files` gives every tool result.
    pub(crate) fn session_meta(&self, handle: &str, turn: Option<u32>) -> Option<Value> {
        self.sessions.with(handle, |session| {
            let turn = turn.unwrap_or(session.turn);
            json!({
                "session": session.handle,
                "turn": turn,
                "files": session_files(session, turn),
            })
        })
    }

    pub(crate) fn session_list(&self) -> (String, Value) {
        let rows = self.sessions.map_all(|session| {
            let mut row = json!({
                "session": session.handle,
                "profile": session.profile_id,
                "provider": session.provider.wire_id(),
                "status": session.status().as_str(),
                "createdAt": unix_secs(session.created_at),
                "lastTurnAt": unix_secs(session.last_turn_at),
            });
            if let Some(code) = session.exit_code() {
                row["exitCode"] = json!(code);
            }
            if let Some(cwd) = session.launch.cwd.as_ref() {
                row["cwd"] = json!(cwd.display().to_string());
            }
            // The directory alone, not the whole `files` block: one row
            // per retained session, and everything else hangs off it at a
            // documented name.
            row["dir"] = json!(session.dir_path().display().to_string());
            row
        });

        let summary = if rows.is_empty() {
            "No sessions. Call `spawn` to start one.".to_string()
        } else {
            let running = rows
                .iter()
                .filter(|row| row["status"] == SessionStatus::Running.as_str())
                .count();
            let mut out = format!(
                "{running} running, {} finished (running first):\n",
                rows.len() - running
            );
            for row in &rows {
                out.push_str(&format!(
                    "- {} [{}] {} ({})\n",
                    row["session"].as_str().unwrap_or("?"),
                    row["status"].as_str().unwrap_or("?"),
                    row["profile"].as_str().unwrap_or("?"),
                    row["provider"].as_str().unwrap_or("?"),
                ));
            }
            out.push_str("Sessions live only as long as this MCP server; they do not survive a restart.");
            out
        };

        (summary, json!({ "sessions": rows }))
    }

    /// Read a transcript, optionally following it live.
    ///
    /// Without `watch` this is a plain read: the tail, or everything
    /// past `offset`.
    ///
    /// With `watch` it **follows** — see [`WatchOptions`] for why that
    /// streams via `notifications/progress` rather than the tool result
    /// itself, and why the caller (not the server) decides when to stop.
    pub(crate) async fn session_read(
        &self,
        handle: &str,
        tail: usize,
        cursor: Option<String>,
        watch: Option<WatchOptions>,
    ) -> Result<Value, String> {
        let cursor = cursor.as_deref().map(decode_cursor).transpose()?;
        // A cursor names its turn, so a resume reads the file it was
        // taken from — not whatever turn is current now. Without a
        // cursor the read is of the current turn.
        let paths = self
            .sessions
            .with(handle, |session| {
                let turn = cursor.map_or(session.turn, |(turn, _)| turn);
                (
                    turn,
                    session.turn_transcript(turn),
                    session.turn_stderr(turn),
                    session.status(),
                )
            })
            .ok_or_else(|| format!("unknown session `{handle}`. Call `session_list` for live handles."))?;
        let (turn, turns, stderr_path, mut status) = paths;
        let offset = cursor.map(|(_, offset)| offset);

        // Following streams from `offset` forward; a tail-follow would
        // have no stable resume point. The follow's own text/cursor are
        // deliberately NOT reused for the result — see the match below.
        let followed = watch.is_some();
        if let Some(watch) = watch {
            self.follow(handle, turn, offset.unwrap_or(0), &watch).await;
            status = self.sessions.with(handle, |s| s.status()).unwrap_or(status);
        }

        let (text, truncated, next_offset) = match (followed, offset) {
            // A follow streamed live via progress notifications; the
            // RESULT re-reads from where the follow started rather than
            // handing back its buffer. That buffer keeps its NEWEST
            // bytes while the cursor advances past the discarded ones,
            // so anything trimmed became unreachable — offsets only move
            // forward. Reading from the file keeps the cursor at the
            // first byte NOT returned, so paging never skips.
            (true, _) => read_from(&turns, offset.unwrap_or(0)),
            (false, Some(offset)) => read_from(&turns, offset),
            (false, None) => {
                // A tail read is at EOF by definition. `tail_of`'s own
                // "truncated" means lines were dropped BEHIND the window,
                // which is not what a forward cursor signals — so it is
                // deliberately not fed into one.
                let (text, _dropped_before_the_tail) = tail_of(&turns, tail);
                let end = std::fs::metadata(&turns).map(|m| m.len()).unwrap_or(0);
                (text, false, end)
            }
        };

        let mut out = json!({
            "session": handle,
            "status": status.as_str(),
            "lines": text,
            "sessionInfo": self.provenance(handle, turn),
        });
        // MCP pagination: `nextCursor` present means there is more to
        // read, absent means the session is finished AND fully read. A
        // running session always gets one — without a resume point a
        // poller would fall back to `tail` and lose its place.
        if truncated || status != SessionStatus::Exited {
            out["nextCursor"] = json!(encode_cursor(turn, next_offset));
        }
        // Only surface stderr when it has something — an empty diagnostic
        // channel is noise in every successful result.
        if let Ok(errors) = std::fs::read_to_string(&stderr_path) {
            let errors = errors.trim();
            if !errors.is_empty() {
                let clipped: String = errors
                    .chars()
                    .rev()
                    .take(2000)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                out["stderr"] = json!(clipped);
            }
        }

        Ok(out)
    }

    /// Stop a session, or forget one that has already stopped.
    ///
    /// State-aware, like `session_send`: killing a RUNNING session
    /// terminates it and keeps the transcript, so the caller can still
    /// read why it was killed. Killing an already-FINISHED session
    /// reaps it — table entry and transcript both go. So "kill twice"
    /// is the natural way to stop and then clean up, and the second
    /// call does something useful instead of nothing.
    pub(crate) async fn session_kill(&self, handle: &str) -> Result<Value, String> {
        let was_running = self
            .sessions
            .kill(handle)
            .await
            .ok_or_else(|| format!("unknown session `{handle}`. Call `session_list` for live handles."))?;

        if was_running {
            let mut out = json!({
                "session": handle,
                "action": "terminated",
                "wasRunning": true,
                "reaped": false,
            });
            // The transcript outlives a terminate, so the paths do too.
            // A reap below is the opposite case — the directory is gone,
            // and naming a path into it would be a lie.
            if let Some(files) = self
                .sessions
                .with(handle, |session| session_files(session, session.turn))
            {
                out["files"] = files;
            }

            return Ok(out);
        }

        // Already finished — this call is the cleanup.
        let reaped = self.sessions.forget(handle);

        Ok(json!({
            "session": handle,
            "action": if reaped { "reaped" } else { "gone" },
            "wasRunning": false,
            "reaped": reaped,
        }))
    }
}

struct ResumeTarget {
    handle: String,
    profile_id: String,
    resume_token: String,
    has_resume_token: bool,
}

/// Decoded arguments shared by `spawn` and `session_send`.
pub(crate) struct LaunchToolArgs {
    pub profile: String,
    pub prompt: String,
    pub cwd: Option<std::path::PathBuf>,
    pub mode: Option<String>,
    pub with_config: Vec<Value>,
    pub args: Vec<String>,
    pub wait: bool,
    pub timeout_seconds: u64,
    /// Live output stream, when the caller supplied a progress token.
    /// A waiting `spawn` follows the transcript exactly as
    /// `session_read { watch: true }` does, so the caller sees the agent
    /// working instead of a silent block.
    pub sink: Option<ProgressSink>,
    /// Tripped when the caller cancels the request — ends the wait
    /// early without killing the agent.
    pub cancel: Option<tokio_util::sync::CancellationToken>,
}

impl LaunchToolArgs {
    pub(crate) fn default_timeout() -> u64 {
        DEFAULT_TIMEOUT_SECS
    }
}

/// The ONLY keys a caller-supplied `with_config` overlay may set.
///
/// **Allow-list, not deny-list — deliberately.** A deny-list of
/// `command`/`args`/`env` looked sufficient and was not: `mcps` accepts
/// inline `mcp_servers` entries carrying their own `command`/`args`,
/// which the launcher writes into the vendor's MCP config and the vendor
/// then spawns — arbitrary execution through a field the deny-list never
/// mentioned. `$deleteFromPrimitiveList/args` reaches `args` without
/// ever using the literal key, too. Enumerating the ways *in* is a losing
/// game against a config tree that grows; enumerating what is *allowed*
/// is not.
///
/// These three are the "one-off swap" the parameter exists for. Anything
/// else — including every `$`-directive, since a directive's whole job is
/// to address some other field — is refused.
const ALLOWED_OVERLAY_KEYS: &[&str] = &["model", "effort", "mode"];

/// Whether a profile is exposed to the harness at all.
///
/// **Opt-in**: a profile with no `[profiles.harness]` block is NOT
/// available. `spawn` runs a profile's `command` as this user, so what
/// an agent may drive is a list the captain wrote, not the whole
/// registry.
///
/// An id matching nothing stays allowed, so the resolver keeps owning
/// "unknown profile" errors instead of this reporting a misleading
/// "not available to the harness" for a typo.
fn harness_allows(cfg: &crate::config::Config, profile_id: &str) -> bool {
    if !cfg.profiles.iter().any(|profile| profile.id == profile_id) {
        return true;
    }
    // Resolve first: reading the raw entry made a `$match`ed patch — the
    // natural way to opt a family in — a silent no-op. `with_config` is
    // withheld so the gate reads nothing the caller controls.
    match crate::resolve::resolve_effective_profile(cfg, Some(profile_id), &[]) {
        Ok(profile) => profile
            .harness
            .as_ref()
            .is_some_and(crate::config::ProfileHarnessConfig::is_enabled),
        // Let the launch proceed and fail with the resolver's real error.
        // Reporting "not available to the harness" for a broken patch
        // would send the captain hunting for a gate that is not the
        // problem.
        Err(_) => true,
    }
}

/// Restrict a caller-supplied overlay to settings that cannot change
/// what gets executed.
///
/// Enabling the harness is a grant of *the captain's profiles*, not
/// of a shell; without this a single prompt-injected tool call is RCE on
/// a chat-reachable gateway.
fn reject_executable_overrides(overlays: &[Value]) -> Result<(), String> {
    for overlay in overlays {
        let Some(map) = overlay.as_object() else {
            return Err("`with_config` entries must be objects.".into());
        };
        for key in map.keys() {
            if !ALLOWED_OVERLAY_KEYS.contains(&key.as_str()) {
                return Err(format!(
                    "`with_config` may only set {}. `{key}` is refused: overlays that reach the command, \
                     its arguments, its environment, or the MCP servers the agent launches would turn \
                     `spawn` into arbitrary command execution. To run something else, add a profile for \
                     it in the hyprpilot config.",
                    ALLOWED_OVERLAY_KEYS
                        .iter()
                        .map(|key| format!("`{key}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
    }

    Ok(())
}

/// Whether byte index `at` starts a UTF-8 codepoint. A continuation
/// byte is `10xxxxxx`; everything else begins one.
fn is_utf8_boundary(buf: &[u8], at: usize) -> bool {
    at == 0 || at >= buf.len() || (buf[at] & 0b1100_0000) != 0b1000_0000
}

/// Scan a JSONL transcript for the vendor's own session id.
fn vendor_session_id(body: &str) -> Option<String> {
    const KEYS: [&str; 3] = ["session_id", "thread_id", "sessionID"];
    for line in body.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        for key in KEYS {
            if let Some(found) = value.get(key).and_then(Value::as_str) {
                if !found.is_empty() {
                    return Some(found.to_string());
                }
            }
        }
    }

    None
}

/// Push a completion event into the lead agent's context.
///
/// Claude Code calls this a *channel*: a notification whose `content`
/// becomes a `<channel source="…">` block in the agent's next turn,
/// with each `meta` entry as an attribute. A client that never
/// registered the channel drops it silently and returns no error, so
/// the server cannot detect non-delivery and must not try.
///
/// **The content is a fixed template and must stay that way.** Never
/// interpolate transcript bytes or agent output into it: that would let
/// a spawned agent write into its parent's context through a path the
/// parent never called. Everything variable rides `meta`, whose keys
/// must be `[A-Za-z0-9_]` — a hyphen is silently dropped.
pub(crate) async fn notify_session_finished(
    peer: &rmcp::service::Peer<rmcp::service::RoleServer>,
    server_name: &str,
    handle: &str,
    turn: u32,
    outcome: &str,
    exit_code: i32,
) {
    let mut meta = serde_json::Map::new();
    meta.insert("session".into(), json!(handle));
    meta.insert("turn".into(), json!(turn.to_string()));
    meta.insert("exit_code".into(), json!(exit_code.to_string()));

    // `outcome` is `turn_label`'s fixed vocabulary — never agent text.
    let mut params = serde_json::Map::new();
    params.insert(
        "content".into(),
        json!(format!(
            "hyprpilot harness session {handle}: {outcome}. \
             Read its output with session_read."
        )),
    );
    params.insert("meta".into(), serde_json::Value::Object(meta));

    let notification = rmcp::model::CustomNotification {
        method: "notifications/claude/channel".into(),
        params: Some(serde_json::Value::Object(params)),
        extensions: rmcp::model::Extensions::default(),
    };
    if let Err(err) = peer
        .send_notification(rmcp::model::ServerNotification::CustomNotification(notification))
        .await
    {
        tracing::debug!(%handle, %server_name, %err, "mcp harness: completion channel push failed");
    }
}

/// How a finished turn is named on every surface that announces it: the
/// task `statusMessage` and the channel push. A fixed vocabulary, so no
/// agent output can ride along.
pub(crate) fn turn_label(turn: u32, outcome: &TurnOutcome) -> String {
    match outcome {
        TurnOutcome::Running => format!("turn {turn} running"),
        TurnOutcome::Exited(code) => format!("turn {turn} exited {code}"),
        TurnOutcome::Killed => format!("turn {turn} killed"),
        TurnOutcome::Steered => format!("turn {turn} steered"),
    }
}

/// Whether the transcript carries the agent's final answer yet.
///
/// Each vendor marks completion differently — the same three-way split
/// `vendor_session_id` already handles for session ids. All three were
/// captured from the installed CLIs, per the repo rule that vendor keys
/// are verified rather than guessed:
///
/// - **claude** — a terminal `{"type":"result", "result": "…"}`.
/// - **codex** — `{"type":"turn.completed"}` closes the turn, but the
///   text rides the preceding `item.completed` whose `item.type` is
///   `agent_message`.
/// - **opencode** — emits NO terminal marker. `run --format json` may
///   end without a closing `step_finish`, so the answer is the last
///   `{"type":"text"}` part. Scanning for a terminal event here would
///   find nothing and report `false` forever.
fn tail_has_terminal_result(path: &std::path::Path) -> bool {
    // The tail, not the whole file: terminal events are at the end by
    // definition, and this is advertised as the cheap poll. Also keeps
    // the answer scoped to this turn — it reads this turn's own file, so
    // no earlier turn's marker is in range.
    let (tail, _truncated) = tail_of(path, TERMINAL_SCAN_LINES);

    has_terminal_result(&tail)
}

fn has_terminal_result(body: &str) -> bool {
    for line in body.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match value.get("type").and_then(Value::as_str) {
            // claude: carries the answer inline.
            Some("result") => return true,
            // codex: the turn is closed; `item.completed` above it holds
            // the message.
            Some("turn.completed") => return true,
            Some("item.completed") => {
                if value.get("item").and_then(|i| i.get("type")).and_then(Value::as_str) == Some("agent_message") {
                    return true;
                }
            }
            // opencode: no terminal event exists, so a text part IS the
            // completion signal.
            Some("text") => return true,
            _ => {}
        }
    }

    false
}

/// Last `lines` whole lines of a file, capped at [`READ_CAP_BYTES`].
/// Never cuts mid-line: a partial JSON object is worse than a shorter
/// transcript, since the caller is expected to parse these.
fn tail_of(path: &std::path::Path, lines: usize) -> (String, bool) {
    let Ok(body) = std::fs::read_to_string(path) else {
        return (String::new(), false);
    };
    let all: Vec<&str> = body.lines().collect();
    let start = all.len().saturating_sub(lines);
    let mut truncated = start > 0;

    // Build from the END backwards. Taking lines front-to-back and
    // stopping at the cap meant ONE oversized line — a `stream-json`
    // event carrying a big tool result easily clears 60 kB — discarded
    // every line after it, so `session_read` returned an empty tail for a
    // session with plenty of readable output.
    let mut kept: Vec<&str> = Vec::new();
    let mut used = 0usize;
    for line in all[start..].iter().rev() {
        if used + line.len() + 1 > READ_CAP_BYTES {
            truncated = true;
            // One huge line must not swallow the newer, smaller ones
            // after it — skip it and keep going.
            continue;
        }
        used += line.len() + 1;
        kept.push(line);
    }

    let mut out = String::new();
    for line in kept.iter().rev() {
        out.push_str(line);
        out.push('\n');
    }

    (out, truncated)
}

/// Read forward from a byte offset, returning whole lines and the offset
/// to resume from. Trailing partial lines are held back — a session
/// still being written to will complete them on the next call.
/// Encode a transcript position as an MCP pagination cursor.
///
/// MCP cursors are opaque by contract — a client must pass one back
/// verbatim, never parse or synthesise it. Hex keeps that honest: there
/// is no arithmetic to do on `"1a2b"`, whereas a raw byte offset invites
/// a caller to compute a position and skip bytes it never read.
/// A cursor names the TURN as well as the offset.
///
/// Each turn writes its own file, so a bare offset is meaningless
/// against a different one: paging turn 1, sending turn 2, then reusing
/// the old cursor would read turn 2's bytes from turn 1's position.
/// Still opaque — hex, `turn.offset` — so a caller cannot synthesise a
/// position it never read.
fn encode_cursor(turn: u32, offset: u64) -> String {
    format!("{turn:x}.{offset:x}")
}

fn decode_cursor(raw: &str) -> Result<(u32, u64), String> {
    let invalid = || {
        format!(
            "invalid cursor `{raw}`. Pass a `nextCursor` from a previous result verbatim, or omit it to read the tail."
        )
    };
    let (turn, offset) = raw.split_once('.').ok_or_else(invalid)?;
    Ok((
        u32::from_str_radix(turn, 16).map_err(|_| invalid())?,
        u64::from_str_radix(offset, 16).map_err(|_| invalid())?,
    ))
}

fn read_from(path: &std::path::Path, offset: u64) -> (String, bool, u64) {
    use std::io::{Read, Seek, SeekFrom};

    let Ok(mut file) = std::fs::File::open(path) else {
        return (String::new(), false, offset);
    };
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return (String::new(), false, offset);
    }
    // Read BYTES, not a `String`. A cap that lands mid-codepoint makes
    // `read_to_string` fail with `InvalidData` — and since the cut point
    // is a pure function of `offset`, returning "nothing new" there would
    // stall the transcript at that byte forever, every retry failing
    // identically. The caller would see an agent that mysteriously went
    // quiet. Splitting on the newline first sidesteps it: a line
    // boundary is always a codepoint boundary.
    let mut buf = Vec::new();
    if file.take(READ_CAP_BYTES as u64).read_to_end(&mut buf).is_err() {
        return (String::new(), false, offset);
    }
    let filled = buf.len();
    let consumed = match buf.iter().rposition(|byte| *byte == b'\n') {
        Some(idx) => idx + 1,
        // No newline in the window. Two very different cases:
        None if filled < READ_CAP_BYTES => {
            // Short read: the session is mid-write and the newline is
            // still coming. Holding is correct and self-heals.
            return (String::new(), false, offset);
        }
        None => {
            // The window is FULL with no newline, so this line is longer
            // than the cap and the newline will never appear inside it.
            // Holding here pinned the cursor forever — every retry read
            // the identical bytes — and the caller saw an agent that
            // silently stopped talking. Hand back the partial line and
            // advance, on a char boundary so the split never lands
            // mid-codepoint.
            let mut cut = filled;
            while cut > 0 && !is_utf8_boundary(&buf, cut) {
                cut -= 1;
            }
            if cut == 0 {
                // Pathological: no boundary in a whole window. Advance
                // anyway rather than stall — lossy decoding below keeps
                // it readable.
                cut = filled;
            }
            let text = String::from_utf8_lossy(&buf[..cut]).into_owned();

            return (text, true, offset + cut as u64);
        }
    };
    let truncated = consumed == READ_CAP_BYTES;
    // Lossy is right here, not paranoid: whole lines are valid UTF-8 in
    // practice, and a corrupt transcript byte must not take the read
    // path down with it.
    let text = String::from_utf8_lossy(&buf[..consumed]).into_owned();

    (text, truncated, offset + consumed as u64)
}

fn unix_secs(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Aligned one-line-per-profile table for the `content` block. opencode
/// renders only `content`, so this is the discovery view for a whole
/// class of clients — not a debug convenience.
/// Every path a caller needs to reach a session's output — the
/// session's own, plus `turn`'s. A caller with shell access can `jq` the
/// transcript directly rather than paging it through `session_read`, so
/// the paths are first-class rather than derived from a sibling.
///
/// One builder behind every surface that reports them: a status poll, a
/// resource read and a `spawn` result describe the same session, so they
/// must not disagree about where its files are. Takes the `Session`
/// because every caller already holds the table lock.
///
/// Earlier turns are deliberately NOT enumerated: they live at
/// `<turnsDir>/<n>/` for every `n` from 1 to `turn`, which is inferable,
/// and listing them would grow this payload with every turn while saying
/// nothing new.
fn session_files(session: &Session, turn: u32) -> Value {
    json!({
        "dir": session.dir_path().display().to_string(),
        "turnsDir": session.dir_path().join("turns").display().to_string(),
        "turn": turn,
        "turnDir": session.turn_dir(turn).display().to_string(),
        "transcript": session.turn_transcript(turn).display().to_string(),
        "stderr": session.turn_stderr(turn).display().to_string(),
        "done": session.turn_done(turn).display().to_string(),
        "breadcrumb": session.breadcrumb_path().display().to_string(),
    })
}

fn status_summary(row: &Value) -> String {
    let get = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("?").to_string();
    let mut out = format!("{} — {} ({})", get("session"), get("status"), get("profile"));
    if let Some(code) = row.get("exitCode").and_then(Value::as_i64) {
        out.push_str(&format!(", exit {code}"));
    }
    if let Some(bytes) = row.get("transcriptBytes").and_then(Value::as_u64) {
        out.push_str(&format!(", {bytes} B transcript"));
    }
    if row.get("hasResult").and_then(Value::as_bool) == Some(true) {
        out.push_str(", result ready");
    }
    // A client that renders only the text block (opencode) never sees
    // `files`, so the one path a caller reaches for goes here too.
    if let Some(transcript) = row.pointer("/files/transcript").and_then(Value::as_str) {
        out.push_str(&format!("\ntranscript: {transcript}"));
    }

    out
}

fn profiles_table(profiles: &[crate::resolve::ProfileSummary], scoped: bool) -> String {
    if profiles.is_empty() {
        // Two different knobs can empty this list, and naming only the
        // opt-in would send a captain who scoped the launch to edit the
        // wrong file.
        let mut out = String::from(
            "No profiles are available to the harness. It is opt-in per profile: add \
             `[profiles.harness] enabled = true` to the ones an agent may drive (a `$match`ed \
             `[[patches]]` entry opts a whole family in at once). `hyprpilot profiles` lists \
             every configured profile, including the ones not nominated.",
        );
        if scoped {
            out.push_str(
                " This session also carries a delegate scope: the profile that launched it sets \
                 `[mcp.harness] includeProfiles` / `excludeProfiles`, and nothing nominated \
                 matches it.",
            );
        }

        return out;
    }
    let id_width = profiles.iter().map(|p| p.id.len()).max().unwrap_or(2).max(2);
    let provider_width = profiles.iter().map(|p| p.provider.len()).max().unwrap_or(8).max(8);

    let mut out = format!("{} profile(s) available (* = default):\n", profiles.len());
    for profile in profiles {
        let marker = if profile.error.is_some() {
            '!'
        } else if profile.is_default {
            '*'
        } else {
            ' '
        };
        out.push_str(&format!(
            "{marker} {:id_width$}  {:provider_width$}  {}",
            profile.id,
            profile.provider,
            profile.model.as_deref().unwrap_or("<vendor default>"),
        ));
        if profile.headless {
            out.push_str("  [headless]");
        }
        if let Some(err) = profile.error.as_deref() {
            out.push_str(&format!("  !! {err}"));
        }
        out.push('\n');
    }
    out.push_str("Pass an `id` as `spawn`'s `profile`. The profile already carries agent/model/effort/mode/MCP/skills — every other `spawn` argument is an override.");

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The gate must cover BOTH halves. `list_profiles` hiding a
    /// profile is discoverability; `launch` refusing it is the gate.
    /// Gating only the listing leaves it reachable by anyone holding
    /// the id — the exact bug the skills/harness server split removed.
    #[test]
    fn harness_allows_is_default_open_and_honours_the_off_switch() {
        let mut cfg = crate::config::Config::default();
        let mut open: crate::config::ProfileConfig =
            serde_json::from_value(json!({ "id": "open", "agent": "a" })).unwrap();
        open.harness = None;
        let mut closed: crate::config::ProfileConfig =
            serde_json::from_value(json!({ "id": "closed", "agent": "a" })).unwrap();
        closed.harness = Some(crate::config::ProfileHarnessConfig { enabled: Some(false) });
        cfg.profiles = vec![open, closed];

        assert!(
            !harness_allows(&cfg, "open"),
            "no block means NOT available — the surface is opt-in"
        );
        assert!(!harness_allows(&cfg, "closed"), "an explicit false must be refused");
        let mut on: crate::config::ProfileConfig = serde_json::from_value(json!({ "id": "on", "agent": "a" })).unwrap();
        on.harness = Some(crate::config::ProfileHarnessConfig { enabled: Some(true) });
        cfg.profiles.push(on);
        assert!(harness_allows(&cfg, "on"), "an explicit opt-in must be available");
        assert!(
            harness_allows(&cfg, "nonexistent"),
            "an unknown id stays the resolver's error to report, not ours"
        );
    }

    fn policy(include: Option<&[&str]>, exclude: &[&str]) -> DelegatePolicy {
        let to_vec = |globs: &[&str]| globs.iter().map(|g| (*g).to_string()).collect::<Vec<_>>();
        DelegatePolicy::new(include.map(to_vec).as_deref(), &to_vec(exclude)).expect("test globs compile")
    }

    /// `personal/*` has to reach `personal/kilic/glm-5.2`. globset's `*`
    /// crosses `/` by default — the same semantics `$match.profile`
    /// already gives captains — so a scope written the obvious way works.
    #[test]
    fn an_include_glob_crosses_path_separators_like_match_profile_does() {
        let scope = policy(Some(&["personal/*"]), &[]);

        assert!(scope.allows("personal/kilic/glm-5.2:cloud"));
        assert!(scope.allows("personal/claude/opus"));
        assert!(!scope.allows("work/claude/opus"));
    }

    #[test]
    fn exclude_beats_include_and_an_unset_policy_allows_everything() {
        let scoped = policy(Some(&["personal/*"]), &["personal/codex/*"]);
        assert!(scoped.allows("personal/claude/opus"));
        assert!(!scoped.allows("personal/codex/gpt-5.5"), "exclude must win on overlap");

        let open = DelegatePolicy::default();
        assert!(open.allows("anything/at/all"));
        assert!(!open.is_scoped());

        // Exclude alone is a filter too — the "nothing available"
        // message keys off this.
        assert!(policy(None, &["work/*"]).is_scoped());
    }

    /// `--no-delegates` is `includeProfiles = []`. Zero
    /// `--include-profile` occurrences is what UNSET looks like on the
    /// wire, so the empty list needs its own flag or it decays into its
    /// opposite: unrestricted.
    #[test]
    fn no_delegates_matches_nothing_rather_than_everything() {
        let none = policy(Some(&[]), &[]);

        assert!(!none.allows("personal/claude/opus"));
        assert!(none.is_scoped());
    }

    /// A malformed pattern must not be skipped: dropping one from the
    /// exclude list WIDENS what an agent may launch.
    #[test]
    fn a_malformed_glob_fails_the_sidecar_instead_of_being_skipped() {
        let err = DelegatePolicy::new(None, &["work/[unterminated".to_string()]).expect_err("must reject");

        assert!(err.contains("not a valid glob"), "got: {err}");
    }

    /// The scope narrows; it never promotes. A profile the captain never
    /// nominated stays refused however wide the launch scope is.
    #[test]
    fn the_launch_scope_cannot_promote_a_profile_that_never_opted_in() {
        let mut cfg = crate::config::Config::default();
        let mut nominated: crate::config::ProfileConfig =
            serde_json::from_value(json!({ "id": "personal/on", "agent": "a" })).unwrap();
        nominated.harness = Some(crate::config::ProfileHarnessConfig { enabled: Some(true) });
        let never: crate::config::ProfileConfig =
            serde_json::from_value(json!({ "id": "personal/off", "agent": "a" })).unwrap();
        let elsewhere: crate::config::ProfileConfig =
            serde_json::from_value(json!({ "id": "work/on", "agent": "a" })).unwrap();
        cfg.profiles = vec![nominated, never, elsewhere];

        let harness = Harness::new(
            super::super::ConfigSource::default(),
            DEFAULT_MAX_SESSIONS,
            DEFAULT_MAX_LIVE_SESSIONS,
            DEFAULT_MAX_SPAWN_DEPTH,
            policy(Some(&["personal/*"]), &[]),
            None,
        );

        harness
            .check_delegable(&cfg, "personal/on")
            .expect("in scope and nominated");

        let err = harness
            .check_delegable(&cfg, "personal/off")
            .expect_err("in scope but never nominated");
        assert!(err.contains("not available to the harness"), "got: {err}");

        let err = harness
            .check_delegable(&cfg, "work/on")
            .expect_err("out of the launch scope");
        assert!(err.contains("outside this session's delegate scope"), "got: {err}");
        assert!(
            err.contains("includeProfiles"),
            "the refusal must name the knob that fixes it: {err}"
        );

        // Same escape the nomination gate makes: a typo is the
        // resolver's error to report, not a misleading scope refusal.
        harness
            .check_delegable(&cfg, "personal/typo")
            .expect("an unknown id clears both gates");
    }

    /// A delegate does not delegate. The stamp is what carries this
    /// across the process boundary — the sidecar a spawned agent talks
    /// to is a fresh process that only learns its depth from the env.
    #[test]
    fn a_spawned_session_cannot_spawn_its_own() {
        let mut harness = Harness::new(
            super::super::ConfigSource::default(),
            DEFAULT_MAX_SESSIONS,
            DEFAULT_MAX_LIVE_SESSIONS,
            DEFAULT_MAX_SPAWN_DEPTH,
            DelegatePolicy::default(),
            None,
        );
        // Not whatever `new` read: these tests can themselves run inside
        // a spawned session, where the stamp is already set.
        harness.depth = 0;
        assert!(harness.check_capacity().is_ok(), "the lead spawns freely");

        harness.depth = 1;
        let refusal = harness.check_capacity().expect_err("a delegate must be refused");
        assert!(
            refusal.contains("maxDepth") && refusal.contains("Raise it"),
            "the refusal must name the knob that changes it, not just cite a number: {refusal}"
        );
    }

    /// The cap is a config value now, so the refusal has to move with
    /// it — a hardcoded comparison would keep refusing at depth 1 while
    /// the captain's `maxDepth = 2` said otherwise.
    #[test]
    fn a_raised_max_depth_lets_a_delegate_spawn_one_more_level() {
        let mut harness = Harness::new(
            super::super::ConfigSource::default(),
            DEFAULT_MAX_SESSIONS,
            DEFAULT_MAX_LIVE_SESSIONS,
            2,
            DelegatePolicy::default(),
            None,
        );

        harness.depth = 1;
        assert!(
            harness.check_capacity().is_ok(),
            "depth 1 is below a maxDepth of 2 and must be allowed"
        );

        harness.depth = 2;
        assert!(
            harness.check_capacity().is_err(),
            "the raised cap still has to bind somewhere"
        );
    }

    /// `maxDepth = 0` is the total off-switch: not even the session the
    /// captain started may delegate.
    #[test]
    fn a_zero_max_depth_refuses_even_the_lead() {
        let mut harness = Harness::new(
            super::super::ConfigSource::default(),
            DEFAULT_MAX_SESSIONS,
            DEFAULT_MAX_LIVE_SESSIONS,
            0,
            DelegatePolicy::default(),
            None,
        );
        harness.depth = 0;

        assert!(harness.check_capacity().is_err(), "maxDepth = 0 denies everyone");
    }

    /// The live ceiling binds on RUNNING sessions when the captain sets
    /// one, and is absent entirely at its default of zero — an agent
    /// fanning out wide is the ordinary case, and only the captain knows
    /// what their host can carry.
    #[tokio::test]
    async fn the_live_ceiling_binds_only_when_set() {
        let sleeper = || crate::spawn::providers::SpawnCommand {
            program: "sleep".into(),
            args: vec!["30".into()],
            env: Default::default(),
            cwd: None,
            stdin_prompt: None,
            temp_config: None,
        };
        let start = |harness: &Harness| {
            harness
                .sessions
                .spawn(
                    sleeper(),
                    "p".into(),
                    crate::config::AgentProvider::ClaudeCode,
                    super::super::sessions::Provenance {
                        program: "sleep".into(),
                        argv: Vec::new(),
                        env_keys: Vec::new(),
                        model: None,
                        effort: None,
                        mode: None,
                        prompt_bytes: 0,
                    },
                    super::super::sessions::LaunchShape::default(),
                )
                .expect("the fixture child starts")
        };

        let capped = Harness::new(
            super::super::ConfigSource::default(),
            DEFAULT_MAX_SESSIONS,
            1,
            DEFAULT_MAX_SPAWN_DEPTH,
            DelegatePolicy::default(),
            None,
        );
        assert!(capped.check_capacity().is_ok(), "an empty table is under any ceiling");
        start(&capped);
        assert!(
            capped.check_capacity().is_err(),
            "one running session must fill a ceiling of one"
        );

        let uncapped = Harness::new(
            super::super::ConfigSource::default(),
            DEFAULT_MAX_SESSIONS,
            DEFAULT_MAX_LIVE_SESSIONS,
            DEFAULT_MAX_SPAWN_DEPTH,
            DelegatePolicy::default(),
            None,
        );
        for _ in 0..3 {
            start(&uncapped);
        }
        assert!(
            uncapped.check_capacity().is_ok(),
            "the default ceiling of zero refuses nothing"
        );

        capped.sessions.shutdown().await;
        uncapped.sessions.shutdown().await;
    }

    /// The handle is a session's only identifier, so its URI must be a
    /// rendering of it — round-trippable, never a second address that
    /// could drift.
    #[test]
    fn a_session_uri_round_trips_to_its_handle() {
        let handle = "d4cbf498-7eb4-4c47-9a96-d0662c2be165";

        assert_eq!(
            session_handle_from_uri(&session_view_uri(handle, SessionView::Status)),
            Some(handle)
        );
    }

    /// Every view round-trips, and the bare handle is the status view
    /// — so the URI that existed before the other views were added
    /// still means what it meant.
    #[test]
    fn every_view_round_trips_and_the_bare_handle_is_status() {
        let handle = "d4cbf498-7eb4-4c47-9a96-d0662c2be165";

        assert_eq!(
            parse_session_uri(&session_view_uri(handle, SessionView::Status)),
            Some((handle, SessionView::Status, None))
        );
        for view in SessionView::ALL {
            assert_eq!(
                parse_session_uri(&session_view_uri(handle, view)),
                Some((handle, view, None)),
                "{view:?} must survive the round trip"
            );
        }
    }

    /// A cursor names the turn it was taken from. Each turn writes its
    /// own file, so a bare offset would address the wrong bytes the
    /// moment the next turn started — paging turn 1, sending turn 2,
    /// then resuming would read turn 2's file from turn 1's position.
    #[test]
    fn a_cursor_round_trips_its_turn_and_offset() {
        for (turn, offset) in [(1u32, 0u64), (2, 4096), (17, u64::MAX)] {
            assert_eq!(decode_cursor(&encode_cursor(turn, offset)), Ok((turn, offset)));
        }
    }

    /// Opaque, so a caller cannot synthesise a position it never read.
    #[test]
    fn a_malformed_cursor_is_refused() {
        for raw in ["", "1", "beef", "1.", ".0", "z.0", "1.z", "1.2.3"] {
            assert!(decode_cursor(raw).is_err(), "{raw:?} must not decode");
        }
    }

    /// A turn-scoped URI addresses ONE turn of a conversation, which is
    /// the only way an earlier turn's answer stays reachable once the
    /// transcript has been appended to.
    #[test]
    fn a_turn_scoped_uri_round_trips() {
        let handle = "abc";

        for view in SessionView::ALL {
            assert_eq!(
                parse_session_uri(&session_turn_uri(handle, 3, view)),
                Some((handle, view, Some(3))),
                "{view:?} must survive the round trip"
            );
        }
        assert_eq!(parse_session_uri("hyprpilot://sessions/abc/turns/0/result"), None);
        assert_eq!(parse_session_uri("hyprpilot://sessions/abc/turns/x/result"), None);
        assert_eq!(parse_session_uri("hyprpilot://sessions/abc/turns/1/bogus"), None);
    }

    /// An unknown view must be REFUSED, not silently read as the status.
    /// The subscription filter is built on this parser, so accepting one
    /// would acknowledge a URI that can never be served or fired for.
    #[test]
    fn an_unknown_view_is_refused() {
        assert_eq!(parse_session_uri("hyprpilot://sessions/abc/bogus"), None);
        assert_eq!(parse_session_uri("hyprpilot://sessions/abc/"), None);
        assert_eq!(parse_session_uri("hyprpilot://sessions//result"), None);
    }

    /// `read_resource` must reject rather than guess: a URI from another
    /// scheme is not a session, and an empty handle addresses nothing.
    #[test]
    fn a_foreign_uri_is_not_mistaken_for_a_session() {
        assert_eq!(session_handle_from_uri("skill://git-commit/SKILL.md"), None);
        assert_eq!(session_handle_from_uri(SESSION_URI_PREFIX), None);
        assert_eq!(session_handle_from_uri("file:///etc/passwd"), None);
    }

    /// opencode emits a `text` part for EVERY completed sentence, not
    /// only the final answer — verified against the installed binary. So
    /// "a text part exists" cannot mean "the agent is done"; only the
    /// session having exited can. Pins the mid-run false positive.
    #[test]
    fn a_mid_run_opencode_text_part_is_not_a_finished_answer() {
        let mid_run = concat!(
            r#"{"type":"text","part":{"text":"I'll check the file first."}}"#,
            "\n",
            r#"{"type":"tool_use","part":{"tool":"bash"}}"#,
            "\n",
        );
        // The scanner itself still sees a text part — that is what it is
        // for. The guard is `status == Exited` in `session_status`, which
        // is why `hasResult` must never be computed from content alone.
        assert!(has_terminal_result(mid_run));
    }

    /// `session_send` APPENDS to one transcript, so turn 1's terminal
    /// marker never disappears. Scanning from byte 0 reported every
    /// later turn as finished the instant it started; scanning the TAIL
    /// keeps the answer scoped to the latest turn.
    #[test]
    fn the_terminal_scan_reads_the_tail_not_the_whole_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turns.jsonl");
        // Turn 1 finished, then turn 2 pushed it far out of the tail.
        let mut body = String::from(r#"{"type":"result","result":"turn one"}"#);
        body.push('\n');
        for i in 0..(TERMINAL_SCAN_LINES * 2) {
            body.push_str(&format!("{{\"type\":\"tool_use\",\"seq\":{i}}}\n"));
        }
        std::fs::write(&path, &body).unwrap();

        assert!(
            !tail_has_terminal_result(&path),
            "turn 1's marker must not leak into turn 2's answer"
        );
    }

    /// Each vendor's terminal marker, captured from the installed CLI
    /// this was written against. opencode is the odd one: it emits no
    /// terminal event at all, so its last `text` part IS the signal.
    #[test]
    fn has_terminal_result_reads_all_three_vendors() {
        // claude
        assert!(has_terminal_result(
            r#"{"type":"result","subtype":"success","result":"ALPHA"}"#
        ));
        // codex — the turn closes, and the message rode the item before it
        assert!(has_terminal_result(
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"CHARLIE"}}"#
        ));
        assert!(has_terminal_result(r#"{"type":"turn.completed","usage":{}}"#));
        // opencode — no terminal event exists; a text part is the answer
        assert!(has_terminal_result(r#"{"type":"text","part":{"text":"BRAVO"}}"#));
    }

    #[test]
    fn has_terminal_result_is_false_before_the_answer_lands() {
        let mid_run = concat!(
            r#"{"type":"step_start","part":{}}"#,
            "\n",
            r#"{"type":"tool_use","part":{"tool":"bash"}}"#,
            "\n",
            r#"{"type":"item.completed","item":{"type":"reasoning"}}"#,
            "\n",
        );
        assert!(
            !has_terminal_result(mid_run),
            "tool traffic and non-message items must not read as a result"
        );
        assert!(!has_terminal_result(""), "an empty transcript has no result");
        assert!(
            !has_terminal_result("not json at all\n"),
            "garbage must not panic or match"
        );
    }

    /// A follow must keep collecting until the session actually exits,
    /// not stop at the first chunk. Pins the whole loop against a child
    /// that writes in bursts with gaps — the shape a real agent has.
    #[tokio::test]
    async fn follow_collects_every_chunk_until_the_session_exits() {
        let harness = Harness::new(
            super::super::ConfigSource::default(),
            DEFAULT_MAX_SESSIONS,
            DEFAULT_MAX_LIVE_SESSIONS,
            DEFAULT_MAX_SPAWN_DEPTH,
            DelegatePolicy::default(),
            None,
        );
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("burst.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf 'one\\n'\nsleep 0.4\nprintf 'two\\n'\nsleep 0.4\nprintf 'three\\n'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        let command = crate::spawn::providers::SpawnCommand {
            program: script.display().to_string(),
            args: Vec::new(),
            env: Default::default(),
            cwd: None,
            stdin_prompt: None,
            temp_config: None,
        };
        let handle = harness
            .sessions
            .spawn(
                command,
                "p".into(),
                crate::config::AgentProvider::ClaudeCode,
                super::super::sessions::Provenance {
                    program: "burst".into(),
                    argv: Vec::new(),
                    env_keys: Vec::new(),
                    model: None,
                    effort: None,
                    mode: None,
                    prompt_bytes: 0,
                },
                super::super::sessions::LaunchShape::default(),
            )
            .unwrap();

        let watch = WatchOptions {
            seconds: Some(20),
            sink: None,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        let result = harness.follow(&handle, 1, 0, &watch).await;

        assert!(result.finished, "follow must report the session finished");
        // The follow no longer carries the text — it drains the file and
        // streams chunks. Assert on the transcript it drained to, which
        // is what a caller reads afterwards.
        let turns = harness.sessions.with(&handle, |s| s.turns_path()).expect("session");
        let (text, _truncated, next) = read_from(&turns, 0);
        assert!(next > 0, "the follow must have advanced the transcript");
        for expected in ["one", "two", "three"] {
            assert!(
                text.contains(expected),
                "follow stopped early — missing {expected:?} in {text:?}"
            );
        }
    }

    fn provenance_fixture(program: &str) -> super::super::sessions::Provenance {
        super::super::sessions::Provenance {
            program: program.into(),
            argv: Vec::new(),
            env_keys: Vec::new(),
            model: None,
            effort: None,
            mode: None,
            prompt_bytes: 0,
        }
    }

    fn exits_immediately() -> crate::spawn::providers::SpawnCommand {
        crate::spawn::providers::SpawnCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "exit 0".into()],
            env: Default::default(),
            cwd: None,
            stdin_prompt: None,
            temp_config: None,
        }
    }

    async fn await_exit(harness: &Harness, handle: &str) {
        let mut done = harness.sessions.with(handle, |s| s.completion()).unwrap();
        while done.borrow().is_none() {
            done.changed().await.unwrap();
        }
    }

    fn test_harness() -> Harness {
        Harness::new(
            super::super::ConfigSource::default(),
            DEFAULT_MAX_SESSIONS,
            DEFAULT_MAX_LIVE_SESSIONS,
            DEFAULT_MAX_SPAWN_DEPTH,
            DelegatePolicy::default(),
            None,
        )
    }

    /// Every surface that names a session names the SAME files.
    ///
    /// They were built in one place and reported from another: a status
    /// poll said the answer had landed and never said where, a resource
    /// read handed back text with no file behind it, and a listing named
    /// no directory at all — so a caller holding a handle had to run a
    /// tool that did carry them just to learn a path.
    #[tokio::test]
    async fn every_surface_names_the_same_files() {
        let harness = test_harness();
        let handle = harness
            .sessions
            .spawn(
                exits_immediately(),
                "p".into(),
                crate::config::AgentProvider::ClaudeCode,
                provenance_fixture("sh"),
                super::super::sessions::LaunchShape::default(),
            )
            .unwrap();
        await_exit(&harness, &handle).await;

        let expected = harness.provenance(&handle, 1)["files"].clone();
        for key in [
            "dir",
            "turnsDir",
            "turn",
            "turnDir",
            "transcript",
            "stderr",
            "done",
            "breadcrumb",
        ] {
            assert!(expected.get(key).is_some(), "`files` must name {key}: {expected}");
        }

        let (_, status) = harness.session_status(&handle, None).expect("status");
        assert_eq!(status["files"], expected, "the cheap poll must name the files too");

        let meta = harness.session_meta(&handle, None).expect("meta");
        assert_eq!(meta["files"], expected, "a resource read must say which file it read");
        assert_eq!(meta["session"], json!(handle));

        let read = harness.session_read(&handle, 200, None, None).await.expect("read");
        assert_eq!(read["sessionInfo"]["files"], expected);

        let killed = harness.describe(&handle, Some(true), Some(0), 1);
        assert_eq!(killed["sessionInfo"]["files"], expected);

        let (_, list) = harness.session_list();
        assert_eq!(
            list["sessions"][0]["dir"], expected["dir"],
            "a listing row must carry the route into the session's files"
        );
    }

    /// A turn-scoped status describes THAT turn.
    ///
    /// `…/turns/1/status` parsed the turn out of the URI and then threw
    /// it away, so it reported the current turn's bytes, exit code and
    /// paths under an address that promised an earlier one's.
    #[tokio::test]
    async fn a_turn_scoped_status_describes_that_turn() {
        let harness = test_harness();
        let handle = harness
            .sessions
            .spawn(
                exits_immediately(),
                "p".into(),
                crate::config::AgentProvider::ClaudeCode,
                provenance_fixture("sh"),
                super::super::sessions::LaunchShape::default(),
            )
            .unwrap();
        await_exit(&harness, &handle).await;
        harness
            .sessions
            .respawn(&handle, exits_immediately(), provenance_fixture("sh"))
            .expect("second turn");
        await_exit(&harness, &handle).await;

        let (_, current) = harness.session_status(&handle, None).expect("status");
        assert_eq!(current["turn"], json!(2), "no turn means the current one");

        let (_, first) = harness.session_status(&handle, Some(1)).expect("turn 1");
        assert_eq!(first["turn"], json!(1));
        assert_eq!(first["turnFinished"], json!(true), "an earlier turn has ended");
        assert_eq!(first["files"], harness.provenance(&handle, 1)["files"]);
        assert_ne!(
            first["files"]["turnDir"], current["files"]["turnDir"],
            "each turn owns its own directory"
        );

        // The status VIEW is what the URI reaches, and its freshness is a
        // claim about the turn it addressed — an earlier turn is
        // immutable however the session is doing now.
        let (_, finished) = harness
            .session_view(&handle, SessionView::Status, Some(1))
            .expect("turn 1 view");
        assert!(finished, "a finished turn's view is cacheable");

        for bogus in [0, 3] {
            assert!(
                harness.session_status(&handle, Some(bogus)).is_err(),
                "turn {bogus} does not exist and must not answer as the current one"
            );
        }
    }

    /// A terminate KEEPS the transcript, so the payload has to say where
    /// it is. A reap is the opposite case: the directory is gone, and
    /// naming a path into it would be a lie.
    #[tokio::test]
    async fn terminating_a_session_names_the_transcript_it_kept() {
        let harness = test_harness();
        let handle = harness
            .sessions
            .spawn(
                crate::spawn::providers::SpawnCommand {
                    program: "sleep".into(),
                    args: vec!["30".into()],
                    env: Default::default(),
                    cwd: None,
                    stdin_prompt: None,
                    temp_config: None,
                },
                "p".into(),
                crate::config::AgentProvider::ClaudeCode,
                provenance_fixture("sleep"),
                super::super::sessions::LaunchShape::default(),
            )
            .unwrap();

        let terminated = harness.session_kill(&handle).await.expect("terminate");
        assert_eq!(terminated["action"], json!("terminated"));
        assert_eq!(
            terminated["files"]["transcript"],
            harness.provenance(&handle, 1)["files"]["transcript"],
            "the transcript survives a terminate, so the path must come with it"
        );

        let reaped = harness.session_kill(&handle).await.expect("reap");
        assert_eq!(reaped["action"], json!("reaped"));
        assert!(
            reaped.get("files").is_none(),
            "a reap removes the directory — naming a path into it would be a lie"
        );
    }

    /// The vendor's session id is a resume token, not an identity. It is
    /// absent for the whole first turn and appears later, so a caller
    /// that saw it could not rely on it; and it addresses nothing —
    /// every tool here takes the handle. Pin that no payload carries it,
    /// while `session_send` can still resume.
    #[tokio::test]
    async fn the_vendor_id_stays_internal_to_resume() {
        let harness = Harness::new(
            super::super::ConfigSource::default(),
            DEFAULT_MAX_SESSIONS,
            DEFAULT_MAX_LIVE_SESSIONS,
            DEFAULT_MAX_SPAWN_DEPTH,
            DelegatePolicy::default(),
            None,
        );
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("emit.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '{\"type\":\"system\",\"session_id\":\"VENDOR-ID-9\"}\\n'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        let command = crate::spawn::providers::SpawnCommand {
            program: script.display().to_string(),
            args: Vec::new(),
            env: Default::default(),
            cwd: None,
            stdin_prompt: None,
            temp_config: None,
        };
        let handle = harness
            .sessions
            .spawn(
                command,
                "p".into(),
                crate::config::AgentProvider::ClaudeCode,
                super::super::sessions::Provenance {
                    program: "emit".into(),
                    argv: Vec::new(),
                    env_keys: Vec::new(),
                    model: None,
                    effort: None,
                    mode: None,
                    prompt_bytes: 0,
                },
                super::super::sessions::LaunchShape::default(),
            )
            .unwrap();

        let watch = WatchOptions {
            seconds: Some(20),
            sink: None,
            cancel: tokio_util::sync::CancellationToken::new(),
        };
        harness.follow(&handle, 1, 0, &watch).await;
        harness.harvest(&handle);

        assert_eq!(
            harness.sessions.with(&handle, |s| s.resume_token.clone()).flatten(),
            Some("VENDOR-ID-9".into()),
            "the token must still be captured — `session_send` cannot resume without it"
        );

        let (_, status) = harness.session_status(&handle, None).expect("status");
        let (_, list) = harness.session_list();
        let described = harness.describe(&handle, Some(true), Some(0), 1);

        for payload in [&described, &harness.provenance(&handle, 1), &status, &list] {
            let rendered = serde_json::to_string(payload).unwrap();
            assert!(
                !rendered.contains("vendorSessionId"),
                "the field is back on the wire: {rendered}"
            );
        }
        // Everything but `describe`, whose `text` is the vendor's own
        // event stream verbatim — the id is IN there because the vendor
        // printed it, and scrubbing a transcript would be lying about
        // what the agent emitted.
        for payload in [harness.provenance(&handle, 1), status, list] {
            let rendered = serde_json::to_string(&payload).unwrap();
            assert!(
                !rendered.contains("VENDOR-ID-9"),
                "a vendor id reached a metadata payload: {rendered}"
            );
        }
    }

    /// The cut point is a pure function of `offset`, so a decode failure
    /// there is not transient: every later call repeats it identically.
    /// Returning "nothing new" with the cursor unmoved stalls the
    /// transcript forever and the caller sees an agent that went silent.
    #[test]
    fn read_from_advances_past_a_cap_boundary_that_splits_a_codepoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turns.jsonl");
        // Lines long enough that the read cap lands mid-line, made of
        // multibyte characters so the byte cut splits a codepoint.
        let line = format!("{}\n", "é".repeat(4000));
        let body = line.repeat(20);
        assert!(body.len() > READ_CAP_BYTES, "must exceed the cap to exercise it");
        std::fs::write(&path, &body).unwrap();

        let mut offset = 0u64;
        let mut collected = String::new();
        for _ in 0..40 {
            let (chunk, _truncated, next) = read_from(&path, offset);
            if chunk.is_empty() {
                break;
            }
            assert!(next > offset, "cursor must advance or the read stalls forever");
            collected.push_str(&chunk);
            offset = next;
        }

        assert_eq!(
            collected.len(),
            body.len(),
            "every byte must eventually be read back across the cap boundary"
        );
    }

    /// A single line longer than the read cap has its newline *outside*
    /// every window, so holding for it pinned the cursor forever and the
    /// caller saw an agent that silently stopped talking. claude's
    /// `stream-json` puts one JSON object per line and a big tool result
    /// clears 60 kB routinely, so this is normal use, not a corner case.
    /// The regression this PR exists for: a transcript larger than the
    /// cap, paged by `nextOffset`, must reconstruct byte-for-byte.
    ///
    /// The old follow/spawn result kept the NEWEST `READ_CAP_BYTES`
    /// while `nextOffset` advanced past everything consumed, so the
    /// dropped prefix could never be fetched again — offsets only move
    /// forward. Paging then silently skipped the middle of a long run.
    #[test]
    fn paging_a_transcript_larger_than_the_cap_loses_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turns.jsonl");
        // Comfortably past the cap, in realistic JSONL-ish lines.
        let body: String = (0..4000)
            .map(|i| format!("{{\"seq\":{i},\"text\":\"{}\"}}\n", "y".repeat(40)))
            .collect();
        assert!(
            body.len() > READ_CAP_BYTES * 2,
            "must exceed the cap several times over"
        );
        std::fs::write(&path, &body).unwrap();

        let mut offset = 0u64;
        let mut collected = String::new();
        for _ in 0..200 {
            let (chunk, _truncated, next) = read_from(&path, offset);
            if chunk.is_empty() {
                break;
            }
            assert!(
                chunk.ends_with('\n'),
                "every page must end on a line boundary, never mid-line"
            );
            collected.push_str(&chunk);
            offset = next;
        }

        assert_eq!(collected, body, "paging must reconstruct the transcript with no gap");
        assert_eq!(offset, body.len() as u64, "the final cursor must be EOF");
    }

    #[test]
    fn read_from_advances_through_a_line_longer_than_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turns.jsonl");
        let huge = format!("{}\n", "x".repeat(READ_CAP_BYTES * 2 + 17));
        let body = format!("{huge}after\n");
        std::fs::write(&path, &body).unwrap();

        let mut offset = 0u64;
        let mut collected = String::new();
        for _ in 0..20 {
            let (chunk, _truncated, next) = read_from(&path, offset);
            if chunk.is_empty() {
                break;
            }
            assert!(next > offset, "cursor must advance — a stall here is unrecoverable");
            collected.push_str(&chunk);
            offset = next;
        }

        assert_eq!(collected.len(), body.len(), "the oversized line must be readable");
        assert!(
            collected.ends_with("after\n"),
            "lines after the oversized one must still arrive"
        );
    }

    /// Building the tail front-to-back and stopping at the cap meant one
    /// oversized line discarded every line after it — an empty tail for a
    /// session with plenty of readable output, and the fallback a caller
    /// reaches for when a follow returns nothing.
    #[test]
    fn tail_survives_an_oversized_line_and_keeps_the_newer_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turns.jsonl");
        let huge = "x".repeat(READ_CAP_BYTES + 500);
        std::fs::write(&path, format!("{huge}\nsecond\nthird\n")).unwrap();

        let (text, truncated) = tail_of(&path, 200);

        assert!(truncated, "dropping the oversized line must be reported");
        assert!(text.contains("second"), "newer lines must survive: {text:?}");
        assert!(text.contains("third"), "newer lines must survive: {text:?}");
        assert!(!text.contains(&huge), "the oversized line itself is dropped");
    }

    /// `with_config` folds into `ProfileConfig`, which carries flat
    /// `command` / `args` / `env` that wholesale-replace the agent's. Left
    /// open, one prompt-injected tool call is arbitrary execution on
    /// whatever host runs the sidecar.
    #[test]
    fn with_config_cannot_reach_anything_executable() {
        // The direct route.
        for key in ["command", "args", "env"] {
            assert!(
                reject_executable_overrides(&[json!({ key: "anything" })]).is_err(),
                "`{key}` must be refused — it replaces what runs"
            );
        }

        // The two that defeated an earlier deny-list of exactly those
        // three keys, and are the reason this is an allow-list now:
        //
        // `mcps` carries inline `mcp_servers` entries with their OWN
        // command/args, which the launcher writes into the vendor's MCP
        // config and the vendor then spawns. Verified reachable against a
        // running server before this was tightened.
        assert!(
            reject_executable_overrides(&[json!({
                "mcps": [{ "mcp_servers": { "x": { "command": "/bin/sh", "args": ["-c", "id"] } } }]
            })])
            .is_err(),
            "an inline MCP server is arbitrary execution by another name"
        );
        // A `$` directive addresses a field without ever naming it, so
        // key-matching alone never sees `args`.
        assert!(
            reject_executable_overrides(&[json!({ "$deleteFromPrimitiveList/args": ["--sandbox"] })]).is_err(),
            "a directive must not strip a profile's safety flags"
        );

        // Neither may `$patch`, nor a key buried in a later overlay.
        assert!(reject_executable_overrides(&[json!({ "$patch": "replace", "command": "/bin/sh" })]).is_err());
        assert!(reject_executable_overrides(&[json!({ "model": "x" }), json!({ "args": ["-c"] })]).is_err());
        // `system_prompt` reads a file from disk into the child's context.
        assert!(reject_executable_overrides(&[json!({ "system_prompt": [{ "file": "~/.ssh/id_ed25519" }] })]).is_err());

        // The one-off swap the parameter exists for stays open.
        assert!(reject_executable_overrides(&[json!({ "model": "m", "effort": "high", "mode": "plan" })]).is_ok());
        assert!(reject_executable_overrides(&[]).is_ok());
    }

    #[test]
    fn vendor_session_id_reads_all_three_vendor_keys() {
        // Each key was observed on the real CLI; they are genuinely
        // different spellings, so a single-key parser would silently
        // break resume for two of the three vendors.
        let claude = r#"{"type":"system","session_id":"40f8cb08-9426"}"#;
        let codex = r#"{"type":"thread.started","thread_id":"019fb847-a1a5"}"#;
        let opencode = r#"{"type":"error","sessionID":"ses_047b818ed"}"#;

        assert_eq!(vendor_session_id(claude).as_deref(), Some("40f8cb08-9426"));
        assert_eq!(vendor_session_id(codex).as_deref(), Some("019fb847-a1a5"));
        assert_eq!(vendor_session_id(opencode).as_deref(), Some("ses_047b818ed"));
    }

    #[test]
    fn vendor_session_id_scans_past_leading_noise() {
        let body = "not json\n{\"type\":\"warmup\"}\n{\"thread_id\":\"t-1\"}\n";
        assert_eq!(vendor_session_id(body).as_deref(), Some("t-1"));
    }

    #[test]
    fn vendor_session_id_absent_is_none_not_empty_string() {
        assert_eq!(vendor_session_id("{\"type\":\"x\"}\n"), None);
        assert_eq!(vendor_session_id("{\"session_id\":\"\"}\n"), None);
    }

    #[test]
    fn tail_returns_whole_lines_and_flags_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turns.jsonl");
        std::fs::write(&path, "a\nb\nc\nd\n").unwrap();

        let (text, truncated) = tail_of(&path, 2);
        assert_eq!(text, "c\nd\n");
        assert!(truncated, "dropping earlier lines must be reported");

        let (text, truncated) = tail_of(&path, 10);
        assert_eq!(text, "a\nb\nc\nd\n");
        assert!(!truncated);
    }

    #[test]
    fn read_from_holds_back_partial_trailing_lines() {
        // A session still being written to will have an incomplete final
        // line; handing back half a JSON object would break the caller's
        // parse, so it waits for the newline.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("turns.jsonl");
        std::fs::write(&path, "{\"a\":1}\n{\"b\":2").unwrap();

        let (text, _truncated, next) = read_from(&path, 0);
        assert_eq!(text, "{\"a\":1}\n");
        assert_eq!(next, 8, "offset resumes at the start of the partial line");

        let (text, _, _) = read_from(&path, next);
        assert_eq!(text, "", "still no complete line available");
    }

    #[test]
    fn profiles_table_marks_default_and_errors() {
        let profiles = vec![
            crate::resolve::ProfileSummary {
                id: "engineer".into(),
                provider: "claude-code",
                model: Some("opus".into()),
                is_default: true,
                ..Default::default()
            },
            crate::resolve::ProfileSummary {
                id: "broken".into(),
                provider: "codex",
                error: Some("bad patch".into()),
                ..Default::default()
            },
        ];
        let out = profiles_table(&profiles, false);

        assert!(out.contains("* engineer"), "{out}");
        assert!(out.contains("! broken"), "{out}");
        assert!(out.contains("bad patch"), "{out}");
        assert!(out.contains("<vendor default>"), "a model-less profile still renders");
    }

    #[test]
    fn empty_profile_list_says_so_rather_than_rendering_an_empty_table() {
        assert!(profiles_table(&[], false).contains("opt-in per profile"));
    }

    /// Two knobs can empty the listing. A scoped session that names only
    /// the opt-in sends the captain to edit the wrong file.
    #[test]
    fn an_empty_scoped_listing_names_the_scope_as_well_as_the_opt_in() {
        let unscoped = profiles_table(&[], false);
        let scoped = profiles_table(&[], true);

        assert!(!unscoped.contains("includeProfiles"), "{unscoped}");
        assert!(scoped.contains("opt-in per profile"), "{scoped}");
        assert!(scoped.contains("includeProfiles"), "{scoped}");
    }
}

// ── SEP-2663 tasks ────────────────────────────────────────────────────

/// Separator between the session handle and the turn index in a task id.
///
/// Safe because a handle is a bare v4 UUID — hex and `-` only — so
/// `rsplit_once` is unambiguous.
const TASK_ID_SEP: char = ':';

/// Suggested poll interval handed to the client, in ms. A turn runs for
/// minutes; polling faster than this buys nothing but load.
const TASK_POLL_INTERVAL_MS: u64 = 2_000;

/// A task id names ONE TURN of one session, not the session.
///
/// The session handle alone cannot be the task id. SEP-2663 makes
/// `completed` / `failed` / `cancelled` terminal — "once reached, the
/// task's state does not change" — while a session handle is reused
/// across turns and cycles `exited → running → exited`. Keyed by handle
/// alone, turn 2 starting would mutate turn 1's finished task.
pub(crate) fn task_id(handle: &str, turn: u32) -> String {
    format!("{handle}{TASK_ID_SEP}{turn}")
}

pub(crate) fn parse_task_id(raw: &str) -> Option<(&str, u32)> {
    let (handle, turn) = raw.rsplit_once(TASK_ID_SEP)?;
    if handle.is_empty() {
        return None;
    }
    Some((handle, turn.parse().ok()?))
}

impl Harness {
    /// Current state of one task, or an error naming why it is gone.
    ///
    /// Deliberately does NOT fabricate a terminal state for a session
    /// that was evicted or reaped. A caller polling a task it can no
    /// longer resolve needs to know the record is gone, not be handed a
    /// `failed` we cannot substantiate.
    pub(crate) fn task_view(&self, raw: &str) -> Result<rmcp::model::DetailedTask, String> {
        use rmcp::model::{DetailedTask, Task, TaskPayload, TaskStatus};

        let (handle, turn) = parse_task_id(raw).ok_or_else(|| {
            format!("`{raw}` is not a task id. Task ids come from a `spawn` or `session_send` result.")
        })?;

        let record = self
            .sessions
            .with(handle, |session| session.turn_record(turn))
            .ok_or_else(|| {
                format!(
                    "session `{handle}` is gone — evicted, reaped, or never existed. \
                     Its task records went with it."
                )
            })?;
        let record = record.ok_or_else(|| format!("session `{handle}` has no turn {turn}."))?;

        let payload = match record.outcome {
            TurnOutcome::Running => TaskPayload::Working,
            // A steered turn is `cancelled` too: SEP-2663 has no
            // "superseded", and the turn genuinely stopped short. The
            // conversation continuing is the NEXT turn's task, which
            // mints its own id.
            TurnOutcome::Killed | TurnOutcome::Steered => TaskPayload::Cancelled,
            // EVERY exit is `Completed`, including a non-zero one.
            //
            // SEP-2663 reserves `failed` for "a JSON-RPC error occurred
            // during execution" — the request itself could not be
            // fulfilled. A vendor CLI exiting 1 is not that: the harness
            // ran the agent successfully and the agent reported a normal
            // failure, which is why the non-task path already returns
            // `is_error: false` for exactly this case. Mapping it to
            // `failed` would mean inventing a JSON-RPC error, discarding
            // the transcript that explains what went wrong, and handing a
            // task-mode caller something different from what every other
            // caller gets. The exit code and the transcript are both in
            // the result; the caller can tell.
            TurnOutcome::Exited(_) => {
                // The result the same call would have returned
                // synchronously — the whole `CallToolResult`, content
                // block included, so a task-mode caller and a normal one
                // read the same bytes. A structured-only payload renders
                // as "Unknown" in opencode.
                // THIS task's turn, from byte 0 — a turn writes its
                // own file, so its start IS the start of the file. A
                // terminal task must keep reporting what it reported;
                // reading the current turn made it mutate.
                let payload = self.describe(handle, Some(true), Some(0), turn);
                let summary = super::harness_server::launch_summary(&payload);
                let mut result = rmcp::model::CallToolResult::structured(payload);
                result.content = vec![rmcp::model::ContentBlock::text(summary)];
                let serialized = serde_json::to_value(&result)
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                TaskPayload::Completed { result: serialized }
            }
        };

        let updated = record.finished_at.clone().unwrap_or_else(|| record.started_at.clone());
        let mut task = Task::new(raw.to_string(), TaskStatus::Working, record.started_at.clone(), updated);
        task.status_message = Some(turn_label(turn, &record.outcome));
        // Unlimited would be a lie in the other direction, but so would a
        // number: retention is bounded by `--max-sessions` eviction, by
        // `session_kill` reaping a finished session, and by the sidecar's
        // own lifetime. None of those is a duration. `None` at least does
        // not promise a window we cannot honour.
        task.ttl_ms = None;
        task.poll_interval_ms = Some(TASK_POLL_INTERVAL_MS);

        Ok(DetailedTask::new(task, payload))
    }

    /// Cancel ONE turn, addressed by task id.
    ///
    /// Deliberately NOT `session_kill`. That tool is state-aware and
    /// reaps an already-finished session — which for a protocol cancel is
    /// data loss: `tasks/cancel` on a *completed* task would delete the
    /// whole conversation, its transcript, and every other turn's record,
    /// and the completed task would stop reporting `completed`. A
    /// spec-legal call must never destroy a conversation.
    ///
    /// Cancelling a task that already reached a terminal state is a
    /// no-op, per SEP-2663: terminal states do not change. So only the
    /// turn actually in flight can be cancelled, and addressing an older
    /// turn acknowledges without touching the running one.
    pub(crate) async fn cancel_turn(&self, handle: &str, turn: u32) -> Result<(), String> {
        // `kill_turn` checks the turn under the same lock that stamps it,
        // so a turn that ended while this call was in flight is left
        // alone — and so is the turn that replaced it.
        self.sessions
            .kill_turn(handle, turn)
            .await
            .ok_or_else(|| format!("session `{handle}` is gone — evicted, reaped, or never existed."))?;
        Ok(())
    }

    /// Whether `turn` of `handle` exists — what `tasks/update` checks
    /// before acknowledging.
    pub(crate) fn has_turn(&self, handle: &str, turn: u32) -> bool {
        self.sessions
            .with(handle, |session| session.turns.iter().any(|r| r.turn == turn))
            .unwrap_or(false)
    }

    /// The fixed-vocabulary label a finished turn is announced with.
    pub(crate) fn turn_outcome(&self, handle: &str, turn: u32) -> Option<String> {
        self.sessions
            .with(handle, |session| {
                session.turn_record(turn).map(|r| turn_label(turn, &r.outcome))
            })
            .flatten()
    }

    /// Seed state for a task the caller just created.
    pub(crate) fn new_task(&self, handle: &str, turn: u32) -> rmcp::model::CreateTaskResult {
        use rmcp::model::{CreateTaskResult, MetaObject, Task, TaskStatus};

        let id = task_id(handle, turn);
        // Seeded from the turn record — its real state, not `working`:
        // a fast-failing turn has already ended by the time the task is
        // minted, and nothing would ever correct a `working` seed. Same
        // creation time as every later `tasks/get` reports.
        let task = match self.task_view(&id) {
            Ok(detailed) => detailed.task,
            Err(_) => {
                let now = rmcp::task_manager::current_timestamp();
                let mut task = Task::new(id, TaskStatus::Working, now.clone(), now);
                task.poll_interval_ms = Some(TASK_POLL_INTERVAL_MS);
                task
            }
        };

        let mut result = CreateTaskResult::new(task);
        // The handle rides `_meta` so a task-mode caller never has to
        // PARSE the task id to get it. Every other tool here takes the
        // handle, and an id a caller must take apart is not opaque.
        let mut meta = serde_json::Map::new();
        meta.insert("io.hyprpilot/session".into(), json!(handle));
        result.meta = Some(MetaObject(meta));
        result
    }
}

#[cfg(test)]
mod task_tests {
    use super::*;

    /// A task names a TURN, not a session — the whole reason the id is
    /// not just the handle.
    #[test]
    fn task_ids_round_trip_and_reject_bare_handles() {
        let handle = "3b5ce010-1f61-4a8a-8fa7-086d4b5d43c0";
        let id = task_id(handle, 7);
        assert_eq!(id, format!("{handle}:7"));
        assert_eq!(parse_task_id(&id), Some((handle, 7)));

        // A bare handle is not a task id. It must not silently resolve to
        // turn 1, or a caller passing the wrong identifier gets a
        // plausible answer about the wrong thing.
        assert_eq!(parse_task_id(handle), None);
        assert_eq!(parse_task_id(""), None);
        assert_eq!(parse_task_id(":3"), None, "an empty handle is not addressable");
        assert_eq!(parse_task_id(&format!("{handle}:x")), None);
    }

    /// The separator has to survive the handle's own alphabet. A v4 UUID
    /// is hex and `-` only, so `rsplit_once(':')` cannot be fooled by the
    /// handle — this pins that assumption rather than trusting it.
    #[test]
    fn the_separator_cannot_collide_with_a_handle() {
        let handle = uuid::Uuid::new_v4().to_string();
        assert!(
            !handle.contains(':'),
            "handles must not contain the task-id separator: {handle}"
        );
        let id = task_id(&handle, 12);
        let (parsed, turn) = parse_task_id(&id).expect("round trip");
        assert_eq!(parsed, handle);
        assert_eq!(turn, 12);
    }

    /// `session_status` reports the turn, so a caller polling across a
    /// `session_send` can tell which turn it is looking at. Without it,
    /// turn 2 starting and turn 1 finishing both read as `exited` on a
    /// handle whose other fields are identical.
    #[tokio::test]
    async fn session_status_reports_the_turn() {
        let harness = Harness::new(
            super::super::ConfigSource::default(),
            DEFAULT_MAX_SESSIONS,
            DEFAULT_MAX_LIVE_SESSIONS,
            DEFAULT_MAX_SPAWN_DEPTH,
            DelegatePolicy::default(),
            None,
        );
        let handle = harness
            .sessions
            .spawn(
                crate::spawn::providers::SpawnCommand {
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "exit 0".into()],
                    env: Default::default(),
                    cwd: None,
                    stdin_prompt: None,
                    temp_config: None,
                },
                "p".into(),
                crate::config::AgentProvider::ClaudeCode,
                super::super::sessions::Provenance {
                    program: "sh".into(),
                    argv: Vec::new(),
                    env_keys: Vec::new(),
                    model: None,
                    effort: None,
                    mode: None,
                    prompt_bytes: 0,
                },
                super::super::sessions::LaunchShape::default(),
            )
            .unwrap();
        let (_, payload) = harness.session_status(&handle, None).expect("status");
        assert_eq!(payload.get("turn").and_then(serde_json::Value::as_u64), Some(1));
    }

    /// Cancelling a TERMINAL task must not touch the conversation.
    ///
    /// The bug this pins was live: `tasks/cancel` routed through
    /// `session_kill`, which reaps an already-finished session — so a
    /// spec-legal cancel of a completed turn-1 task killed turn 2 and
    /// deleted the transcript, and the completed task stopped reporting
    /// `completed`. Terminal states are immutable; cancelling one is a
    /// no-op, not a licence to destroy data.
    #[tokio::test]
    async fn cancelling_a_finished_turn_leaves_the_session_intact() {
        let harness = Harness::new(
            super::super::ConfigSource::default(),
            DEFAULT_MAX_SESSIONS,
            DEFAULT_MAX_LIVE_SESSIONS,
            DEFAULT_MAX_SPAWN_DEPTH,
            DelegatePolicy::default(),
            None,
        );
        let handle = harness
            .sessions
            .spawn(
                crate::spawn::providers::SpawnCommand {
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), "exit 0".into()],
                    env: Default::default(),
                    cwd: None,
                    stdin_prompt: None,
                    temp_config: None,
                },
                "p".into(),
                crate::config::AgentProvider::ClaudeCode,
                super::super::sessions::Provenance {
                    program: "sh".into(),
                    argv: Vec::new(),
                    env_keys: Vec::new(),
                    model: None,
                    effort: None,
                    mode: None,
                    prompt_bytes: 0,
                },
                super::super::sessions::LaunchShape::default(),
            )
            .unwrap();
        let mut done = harness.sessions.with(&handle, |s| s.completion()).unwrap();
        while done.borrow().is_none() {
            done.changed().await.unwrap();
        }

        // Turn 1 is finished. Cancelling it addresses a terminal task.
        harness
            .cancel_turn(&handle, 1)
            .await
            .expect("a terminal cancel is a no-op");
        assert!(
            harness.sessions.with(&handle, |s| s.turn).is_some(),
            "the session must survive — reaping it here destroyed the whole conversation"
        );
        assert!(
            harness.task_view(&task_id(&handle, 1)).is_ok(),
            "a completed task must keep reporting after a cancel it should have ignored"
        );

        // An older turn's id must never reach a later turn.
        harness
            .cancel_turn(&handle, 99)
            .await
            .expect("an unknown turn is a no-op");
        assert!(harness.sessions.with(&handle, |s| s.turn).is_some());

        // An unresolvable handle is an error, matching `tasks/get`.
        assert!(harness.cancel_turn("nope", 1).await.is_err());
    }

    fn sh(script: &str) -> crate::spawn::providers::SpawnCommand {
        crate::spawn::providers::SpawnCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: Default::default(),
            cwd: None,
            stdin_prompt: None,
            temp_config: None,
        }
    }

    fn sh_provenance() -> super::super::sessions::Provenance {
        super::super::sessions::Provenance {
            program: "sh".into(),
            argv: Vec::new(),
            env_keys: Vec::new(),
            model: None,
            effort: None,
            mode: None,
            prompt_bytes: 0,
        }
    }

    fn task_harness() -> Harness {
        Harness::new(
            super::super::ConfigSource::default(),
            DEFAULT_MAX_SESSIONS,
            DEFAULT_MAX_LIVE_SESSIONS,
            DEFAULT_MAX_SPAWN_DEPTH,
            DelegatePolicy::default(),
            None,
        )
    }

    async fn await_turn_end(harness: &Harness, handle: &str) {
        let mut done = harness.sessions.with(handle, |s| s.completion()).unwrap();
        while done.borrow().is_none() {
            done.changed().await.unwrap();
        }
    }

    /// A turn that ended before its task was minted — a fast failure, or
    /// a `wait: true` launch — must be minted terminal. A `working` seed
    /// is a promise nothing would ever correct.
    #[tokio::test]
    async fn a_task_for_a_finished_turn_is_minted_terminal() {
        let harness = task_harness();
        let handle = harness
            .sessions
            .spawn(
                sh("exit 3"),
                "p".into(),
                crate::config::AgentProvider::ClaudeCode,
                sh_provenance(),
                Default::default(),
            )
            .unwrap();
        await_turn_end(&harness, &handle).await;
        harness.sessions.seal_turn(&handle, 1, 3);

        let created = harness.new_task(&handle, 1);
        assert_eq!(created.task.task_id, task_id(&handle, 1));
        assert_eq!(created.task.status, rmcp::model::TaskStatus::Completed);
        assert_eq!(created.task.status_message.as_deref(), Some("turn 1 exited 3"));
        // The handle must be reachable WITHOUT parsing the task id.
        let meta = created.meta.expect("_meta carries the session handle");
        assert_eq!(
            meta.0.get("io.hyprpilot/session").and_then(|v| v.as_str()),
            Some(handle.as_str())
        );
    }

    /// SEP-2663: a terminal task never changes. Turn 1's completed
    /// payload used to be rebuilt from the session's LIVE state, so turn
    /// 2 starting turned it into `running` with no exit code.
    #[tokio::test]
    async fn a_completed_task_is_unchanged_by_the_next_turn() {
        let harness = task_harness();
        let handle = harness
            .sessions
            .spawn(
                sh("exit 0"),
                "p".into(),
                crate::config::AgentProvider::ClaudeCode,
                sh_provenance(),
                Default::default(),
            )
            .unwrap();
        await_turn_end(&harness, &handle).await;
        harness.sessions.seal_turn(&handle, 1, 0);
        let before = serde_json::to_value(harness.task_view(&task_id(&handle, 1)).unwrap()).unwrap();

        let turn = harness
            .sessions
            .respawn(&handle, sh("sleep 30"), sh_provenance())
            .unwrap();
        assert_eq!(turn, 2, "respawn reports the turn it started");
        let after = serde_json::to_value(harness.task_view(&task_id(&handle, 1)).unwrap()).unwrap();
        assert_eq!(before, after, "turn 1's terminal task moved when turn 2 started");
        assert!(before.to_string().contains("\"exitCode\":0"), "{before}");

        harness.sessions.kill(&handle).await;
    }

    /// A cancel addressed to turn 1 must never reach turn 2. The kill
    /// used to read "the current turn" after the check, so a turn ending
    /// in between let the cancel land on its replacement.
    #[tokio::test]
    async fn cancelling_an_old_turn_never_kills_the_new_one() {
        let harness = task_harness();
        let handle = harness
            .sessions
            .spawn(
                sh("exit 0"),
                "p".into(),
                crate::config::AgentProvider::ClaudeCode,
                sh_provenance(),
                Default::default(),
            )
            .unwrap();
        await_turn_end(&harness, &handle).await;
        harness
            .sessions
            .respawn(&handle, sh("sleep 30"), sh_provenance())
            .unwrap();

        assert_eq!(harness.sessions.kill_turn(&handle, 1).await, Some(false));
        let (outcome, running) = harness
            .sessions
            .with(&handle, |s| (s.turn_record(2).map(|r| r.outcome), s.status()))
            .unwrap();
        assert_eq!(outcome, Some(TurnOutcome::Running), "turn 2 must not be stamped killed");
        assert_eq!(running, super::super::sessions::SessionStatus::Running);

        assert_eq!(harness.sessions.kill_turn(&handle, 2).await, Some(true));
    }

    /// `tasks/update` acknowledges a task that exists and refuses one
    /// that does not; this is the existence check behind it.
    #[tokio::test]
    async fn a_task_exists_only_for_a_turn_that_ran() {
        let harness = task_harness();
        let handle = harness
            .sessions
            .spawn(
                sh("exit 0"),
                "p".into(),
                crate::config::AgentProvider::ClaudeCode,
                sh_provenance(),
                Default::default(),
            )
            .unwrap();
        assert!(harness.has_turn(&handle, 1));
        assert!(!harness.has_turn(&handle, 2));
        assert!(!harness.has_turn("nope", 1));
    }

    #[test]
    fn a_turn_is_labelled_from_a_fixed_vocabulary() {
        assert_eq!(turn_label(2, &TurnOutcome::Exited(0)), "turn 2 exited 0");
        assert_eq!(turn_label(2, &TurnOutcome::Killed), "turn 2 killed");
        assert_eq!(turn_label(2, &TurnOutcome::Steered), "turn 2 steered");
    }

    /// An unknown or evicted session must produce an ERROR, never a
    /// fabricated terminal state. A caller polling a task it can no
    /// longer resolve needs to know the record is gone — reporting
    /// `failed` would be a status we cannot substantiate.
    #[test]
    fn an_unresolvable_task_errors_rather_than_inventing_a_status() {
        let harness = Harness::new(
            super::super::ConfigSource::default(),
            DEFAULT_MAX_SESSIONS,
            DEFAULT_MAX_LIVE_SESSIONS,
            DEFAULT_MAX_SPAWN_DEPTH,
            DelegatePolicy::default(),
            None,
        );
        let err = harness
            .task_view("3b5ce010-1f61-4a8a-8fa7-086d4b5d43c0:1")
            .expect_err("an unknown session cannot resolve");
        assert!(err.contains("gone"), "the error must say the record is gone: {err}");

        let err = harness.task_view("not-a-task-id").expect_err("garbage cannot resolve");
        assert!(err.contains("not a task id"), "got: {err}");
    }
}
