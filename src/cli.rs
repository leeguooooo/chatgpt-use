//! CLI argument definitions (clap). Owned by the orchestrator; the cmd modules
//! consume these structs but do not modify this file.

use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Parser, Debug)]
#[command(
    name = "chatgpt-use",
    version,
    about = "Drive your ChatGPT web subscription as a coding-agent backend (no API key)."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Mode 1 · sidekick — one-shot question with optional file context, no tools.
    Ask(AskArgs),
    /// Mode 2 · brain — ChatGPT drives local tools in an agent loop until done.
    Run(RunArgs),
    /// Code review by ChatGPT that explores the repository itself: starting
    /// from the change against --base, it reads whatever code it needs
    /// (read-only tools, in a throwaway worktree) and reports verified bugs.
    Review(ReviewArgs),
    /// Mode 3 · drop-in — Anthropic-compatible /v1/messages shim for Claude Code.
    Serve(ServeArgs),
    /// MCP channel — local MCP server exposing project tools to a regular GPT-5.5
    /// (native tool-calling; reach it from ChatGPT via a public tunnel).
    Mcp(McpArgs),
    /// Executor handoff — feed a delegation packet to Codex / Claude Code to run.
    Handoff(HandoffArgs),
    /// One-time setup — generate an auth token at ~/.chatgpt-use/auth.json and
    /// print the next steps (the `mcp` command auto-loads it when --token is omitted).
    Init(InitArgs),
    /// Closed loop — dispatch a task to ChatGPT which DOES it on the local project
    /// via its chatgpt-use MCP connector (read/build/test/logs), then reports back.
    /// Requires the connector connected + an `mcp --profile full` server running.
    Work(WorkArgs),
    /// Refresh the chatgpt-use connector in ChatGPT settings (re-runs tools/list).
    /// Run this after restarting the `mcp` server so ChatGPT re-discovers the tools.
    Refresh(RefreshArgs),
    /// Caller-facing MCP server on stdio: ask / status / resume / cancel as
    /// tools for any MCP-capable agent (Codex, Claude Code, …). Unlike `mcp`,
    /// which ChatGPT calls over a tunnel, this one is called BY your agent and
    /// exposes no file or shell tools.
    #[command(after_help = "Notes:\n  \
        --busy has no effect here: a tool call never queues behind another run; it returns \
        status \"busy\" at once.\n  \
        Long turns: raise --timeout (default 300 s) AND the agent's tool-call timeout, the \
        agent's a little higher, e.g. --timeout 900 with a 960 s agent limit.")]
    AgentMcp(AgentMcpArgs),
    /// Report what happened to an `ask --request-id` request, from its receipt.
    /// Never touches the browser.
    Status(StatusArgs),
    /// Pick up an `ask --request-id` request whose caller lost it: wait for its
    /// reply on the server without sending anything. Prints one JSON envelope.
    Resume(ResumeArgs),
    /// Stop the generation behind an `ask --request-id` request; reports
    /// `cancelled` only when the conversation record confirms it.
    Cancel(CancelArgs),
    /// Install the latest release (through the route chatgpt-use was installed
    /// with) and refresh the installed skill. `--check` / `--json` change nothing.
    Upgrade(UpgradeArgs),
}

#[derive(clap::Args, Debug)]
pub struct UpgradeArgs {
    /// Only report `current -> latest` and the skill installs; change nothing.
    #[arg(long)]
    pub check: bool,
    /// Like --check, as JSON: {name, current, latest, update_available, skills}.
    #[arg(long)]
    pub json: bool,
}

#[derive(clap::Args, Debug)]
pub struct AgentMcpArgs {
    /// Defaults for every ask; a tool call may override model, project and
    /// timeout. (`--busy` is inert here; see the subcommand's after_help.)
    #[command(flatten)]
    pub channel: ChannelArgs,
}

#[derive(clap::Args, Debug)]
pub struct CancelArgs {
    /// The id given to `ask --request-id`.
    pub request_id: String,
    #[command(flatten)]
    pub channel: ChannelArgs,
}

#[derive(clap::Args, Debug)]
pub struct ResumeArgs {
    /// The id given to `ask --request-id`.
    pub request_id: String,
    /// Validate the reply against this JSON Schema, as `ask --output-schema` does.
    #[arg(long = "output-schema", value_name = "FILE")]
    pub output_schema: Option<String>,
    #[command(flatten)]
    pub channel: ChannelArgs,
}

#[derive(clap::Args, Debug)]
pub struct StatusArgs {
    /// The id given to `ask --request-id`.
    pub request_id: String,
}

/// What to do when another run holds the shared ChatGPT window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum BusyPolicy {
    /// Queue behind it (the default).
    Wait,
    /// Fail at once with status "busy".
    Fail,
}

#[derive(Args, Debug)]
pub struct WorkArgs {
    /// The task for ChatGPT to carry out on the local project via its connector tools.
    pub task: String,
    /// If ChatGPT replies without evidence it actually ran the tools (a thin or
    /// hedging report), re-nudge it this many extra times in the same conversation.
    #[arg(long, default_value_t = 1)]
    pub retries: u32,
    /// Keep the task going across turns: ChatGPT ends each report with
    /// `STATUS: DONE` or `STATUS: CONTINUE`, and we auto-send "continue" until it
    /// says DONE or `--max-turns` is hit. Lets one task span many tool steps.
    #[arg(long)]
    pub r#loop: bool,
    /// Hard cap on turns when --loop is set (each turn is one model reply).
    #[arg(long, default_value_t = 8)]
    pub max_turns: u32,
    /// The ChatGPT app (MCP connector) to @-mention into each message so the
    /// turn can call its tools. Empty: mention none.
    #[arg(long, default_value = "chatgpt-use")]
    pub connector: String,
    #[command(flatten)]
    pub channel: ChannelArgs,
}

#[derive(Args, Debug)]
pub struct RefreshArgs {
    /// Display name of the connector to refresh in ChatGPT settings.
    #[arg(long, default_value = "chatgpt-use")]
    pub connector: String,
    /// Override the settings URL to open (default: the Connectors settings page).
    #[arg(long)]
    pub url: Option<String>,
    #[command(flatten)]
    pub channel: ChannelArgs,
}

#[derive(Args, Debug)]
pub struct InitArgs {
    /// Overwrite an existing token.
    #[arg(long)]
    pub force: bool,
}

/// Which local coding agent executes a handed-off plan.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Executor {
    Codex,
    ClaudeCode,
}

/// Flags shared by every mode that opens a ChatGPT web channel.
#[derive(Args, Debug, Clone)]
pub struct ChannelArgs {
    /// Which Chrome profile to drive: auto (default) | relay | "Profile 3".
    #[arg(long, default_value = "auto")]
    pub profile: String,
    /// chrome-use session name. Defaults to the shared "chatgpt-web" session so
    /// every run reuses ONE ChatGPT window; override only to get a separate tab.
    #[arg(long)]
    pub session: Option<String>,
    /// File the conversation under a ChatGPT Project (empty = plain chat).
    #[arg(long, default_value = "chatgpt-use")]
    pub project: String,
    /// Total wall-clock budget per model turn, in seconds.
    #[arg(long, default_value_t = 300)]
    pub timeout: u64,
    /// Select the composer "Intelligence" level: instant | medium | high |
    /// "extra high" | pro (or a raw menu label). GPT-5.5 Pro can only be reached
    /// here (it has no Apps/MCP). `current` leaves the picker alone and uses
    /// the account's current model. Default: the account's current level
    /// (`work` defaults to instant).
    #[arg(long)]
    pub model: Option<String>,
    /// When another run is using the ChatGPT window: wait for it, or fail at
    /// once (error kind "busy") without touching the browser.
    #[arg(long, value_enum, default_value_t = BusyPolicy::Wait)]
    pub busy: BusyPolicy,
}

#[derive(Args, Debug)]
pub struct AskArgs {
    /// The question / instruction to send to ChatGPT.
    pub prompt: String,
    /// Files whose contents are prepended as context (repeatable).
    #[arg(long = "file")]
    pub files: Vec<String>,
    /// Line selector for the --file it follows: a single line (42), a range
    /// (3-10) or a list (1,4,5,9-11), 1-based (repeatable; at most one --line
    /// per --file). Selected lines are sent as "N| line" context, at most
    /// 512 KiB in total across one ask.
    #[arg(long = "line", value_name = "SPEC")]
    pub lines: Vec<String>,
    /// Images uploaded to the message as attachments, so ChatGPT can see them
    /// (repeatable; png, jpg, jpeg, gif or webp). Plain ask mode only.
    #[arg(long = "image")]
    pub images: Vec<String>,
    /// Delegation mode: ask (plain text) | plan | review | debug | research.
    /// Non-ask modes send a typed delegation packet and parse a structured reply.
    #[arg(long, value_enum, default_value_t = crate::delegation::Mode::Ask)]
    pub mode: crate::delegation::Mode,
    /// Print ONE JSON envelope on stdout instead of text, with an exit code
    /// to match: {status, result: {text}, conversation_id, request_id, error}.
    /// Same statuses and codes as --output-schema. For --mode plan|review|...
    /// it prints the parsed delegation packet instead.
    #[arg(long)]
    pub json: bool,
    /// Read stdin as context, waiting for it to close. By default stdin is read
    /// only when it is not a terminal and data arrives within a few seconds.
    #[arg(long, conflicts_with = "no_stdin")]
    pub stdin: bool,
    /// Never read stdin.
    #[arg(long = "no-stdin")]
    pub no_stdin: bool,
    /// Ask for one JSON value, validate it against this JSON Schema file and
    /// print ONE result envelope on stdout: status completed | schema_violation
    /// | unparseable | incomplete | unavailable | failed | schema_error, with a
    /// matching exit code. Plain ask mode only; implies JSON output.
    #[arg(long = "output-schema", value_name = "FILE")]
    pub output_schema: Option<String>,
    /// Caller-chosen id for this request (letters, digits, . _ -; up to 128).
    /// A receipt at ~/.chatgpt-use/requests/<id>.json records it from before
    /// submission to the end of the turn; `chatgpt-use status <id>` reads it.
    /// An id whose request may have reached ChatGPT is never sent again.
    #[arg(long = "request-id", value_name = "ID")]
    pub request_id: Option<String>,
    #[command(flatten)]
    pub channel: ChannelArgs,
}

#[derive(Args, Debug)]
pub struct ReviewArgs {
    /// Review the change since this ref's merge-base with HEAD. Uncommitted
    /// and untracked work is included.
    #[arg(long, default_value = "main")]
    pub base: String,
    /// Extra direction for the reviewer (what to focus on).
    #[arg(long)]
    pub focus: Option<String>,
    /// Hard cap on tool rounds (each is one ChatGPT message).
    #[arg(long, default_value_t = 20)]
    pub max_steps: u32,
    /// Leave the review worktree in place afterwards (its path is printed).
    #[arg(long)]
    pub keep: bool,
    #[command(flatten)]
    pub channel: ChannelArgs,
}

#[derive(Args, Debug)]
pub struct RunArgs {
    /// The task for ChatGPT to accomplish by calling local tools.
    pub task: String,
    /// Working directory the tools operate in (default: current dir).
    #[arg(long)]
    pub cwd: Option<String>,
    /// Require interactive approval before each side-effecting tool call.
    #[arg(long)]
    pub approve: bool,
    /// Hard cap on agent-loop iterations.
    #[arg(long, default_value_t = 40)]
    pub max_steps: u32,
    /// Command-gating level for `bash` (safe|trusted|dangerous). Local Mode-2
    /// defaults to trusted.
    #[arg(long, value_enum, default_value_t = PermissionMode::Trusted)]
    pub permission_mode: PermissionMode,
    #[command(flatten)]
    pub channel: ChannelArgs,
}

#[derive(Args, Debug)]
pub struct ServeArgs {
    /// Port for the local Anthropic-compatible endpoint.
    #[arg(long, default_value_t = 8787)]
    pub port: u16,
    /// Bind host.
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    #[command(flatten)]
    pub channel: ChannelArgs,
}

#[derive(Args, Debug)]
pub struct McpArgs {
    /// Port for the local MCP server (expose via a public tunnel for ChatGPT).
    #[arg(long, default_value_t = 8788)]
    pub port: u16,
    /// Bind host.
    #[arg(long, default_value = "127.0.0.1")]
    pub host: String,
    /// Root directory the exposed tools operate in (default: current dir).
    #[arg(long)]
    pub cwd: Option<String>,
    /// Shared secret required to call the server (recommended when tunneled).
    #[arg(long)]
    pub token: Option<String>,
    /// Which tools to expose: read-only (read_file/list_dir/grep — DEFAULT, safe
    /// for a public tunnel) or full (also write_file/bash — only on a trusted,
    /// non-exposed setup).
    #[arg(long, value_enum, default_value_t = ToolProfile::ReadOnly)]
    pub profile: ToolProfile,
    /// Command-gating level for `bash` under --profile full (safe|trusted|dangerous).
    #[arg(long, value_enum, default_value_t = PermissionMode::Safe)]
    pub permission_mode: PermissionMode,
    /// Authentication mode: token (default shared-secret Bearer) or oauth
    /// (OAuth 2.1 Authorization-Code + PKCE for ChatGPT "OAuth" connector mode).
    #[arg(long, value_enum, default_value_t = AuthMode::Token)]
    pub auth_mode: AuthMode,
    /// Per-command timeout (seconds) for the persistent `bash` terminal under
    /// --profile full; 0 = unlimited. Bounds a hung command so it can't freeze
    /// the single-threaded server. The shell keeps cwd + exported env across calls.
    #[arg(long, default_value_t = 300)]
    pub bash_timeout: u64,
    /// Directory to expose to the `list_skills`/`read_skill` tools (lets ChatGPT
    /// discover + follow local agent skills, then run them via bash). Defaults to
    /// `~/.claude/skills`. Pass an empty string to DISABLE skill discovery.
    #[arg(long)]
    pub skills_dir: Option<String>,
}

/// Authentication mode for the MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AuthMode {
    /// Shared-secret Bearer token (default). Pass `--token` or use `chatgpt-use init`.
    Token,
    /// OAuth 2.1 Authorization-Code + PKCE (S256). ChatGPT "OAuth" connector mode.
    #[value(name = "oauth", alias = "o-auth")]
    OAuth,
}

/// Tool-exposure profile for the MCP channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ToolProfile {
    /// read_file / list_dir / grep + git_* only — safe to expose over a tunnel.
    ReadOnly,
    /// All tools incl. write_file / edit_file / bash — trusted/local use only.
    Full,
}

/// How aggressively to gate side-effecting commands (`bash`). Borrowed from
/// coding-tools-mcp's permission modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PermissionMode {
    /// Block destructive, network, and shell-substitution commands; filter
    /// secret-looking env vars. The default.
    Safe,
    /// Allow local-dev commands (incl. network); still filters secret env vars.
    Trusted,
    /// No gates at all. Only on a fully trusted machine.
    Dangerous,
}

#[derive(Args, Debug)]
pub struct HandoffArgs {
    /// Path to a delegation-packet JSON file, or "-" to read it from stdin.
    pub packet: String,
    /// Which local agent runs the plan.
    #[arg(long, value_enum, required = true)]
    pub to: Executor,
    /// Working directory the executor runs in (default: current dir).
    #[arg(long)]
    pub cwd: Option<String>,
    /// Actually launch the executor. Without it, print the assembled command (dry-run).
    #[arg(long)]
    pub execute: bool,
}
