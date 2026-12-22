//! chatgpt-use — drive a logged-in ChatGPT web subscription as a coding-agent
//! backend via `chrome-use`. Three modes share one engine (see README):
//!   ask   — Mode 1 (sidekick): one-shot question, no tools
//!   run   — Mode 2 (brain): ChatGPT drives local tools in an agent loop
//!   serve — Mode 3 (drop-in): Anthropic-compatible shim for Claude Code
//!
//! main.rs owns the CLI surface and module wiring ONLY. Implementation lives in
//! the leaf modules below, each independently owned so they never collide.

mod channel; // chrome-use-driven transport to the ChatGPT web conversation
mod cli; // clap argument definitions
mod cmd; // subcommand entry points (ask / run / serve / mcp / handoff)
mod delegation; // structured delegation packets (the planner/reviewer main line)
mod ledger; // append-only audit trail at ~/.chatgpt-use/ledger.jsonl
mod oauth; // OAuth 2.1 + PKCE provider for the MCP server
mod platform; // OS-specific paths and process conventions
mod receipt; // ask --request-id: durable per-request receipts
mod protocol; // tool-call text protocol: types, system prompt, parsing, rendering
mod structured; // ask --output-schema: validate a reply against a caller's JSON Schema
mod throttle; // account-wide rate-limit cooldown and request-pace warnings
mod tools; // local tool executor (read_file / write_file / bash / grep / list_dir)
mod update; // release check behind `upgrade` and the daily new-version notice

use clap::{CommandFactory, FromArgMatches};
use cli::{Cli, Command};

fn main() {
    // clap has already handled --help / --version (they exit inside parse).
    // Two steps so `ask` can pair each --line with the --file it follows.
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    if let Command::Upgrade(args) = &cli.command {
        std::process::exit(cmd::upgrade::run(args));
    }
    // Once a day: one "new version" line on stderr; stdout stays for results.
    update::maybe_notify(&mut std::io::stderr());
    let result = match &cli.command {
        Command::Ask(args) => cmd::ask::run(args, &matches),
        Command::Run(args) => cmd::run::run(args),
        Command::Review(args) => cmd::review::run(args),
        Command::Serve(args) => cmd::serve::run(args),
        Command::Mcp(args) => cmd::mcp::run(args),
        Command::Handoff(args) => cmd::handoff::run(args),
        Command::Init(args) => cmd::init::run(args),
        Command::Work(args) => cmd::work::run(args),
        Command::Refresh(args) => cmd::refresh::run(args),
        Command::Status(args) => cmd::status::run(args),
        Command::Resume(args) => cmd::resume::run(args),
        Command::Cancel(args) => cmd::cancel::run(args),
        Command::AgentMcp(args) => cmd::agent_mcp::run(args),
        Command::Upgrade(_) => unreachable!("handled above"),
    };
    if let Err(e) = result {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
