//! Mode 1 · sidekick. One-shot: gather optional file and stdin context, send
//! the prompt through a ChatGPT web channel, report the reply. No tool loop.
//!
//! Plain ask is split in two so every front end reports the same thing:
//!
//! - [`execute`] is the core. It sends one turn and returns ONE envelope
//!   (see `structured`), failures included. It never prints to stdout, never
//!   exits and never reads stdin, so the caller-facing MCP server can call it
//!   without a schema error killing the server or a stray line corrupting
//!   JSON-RPC.
//! - [`run`] is the CLI adapter: it reads stdin, calls the core, then prints
//!   the reply text (the default), or the envelope (`--json`,
//!   `--output-schema`) with the matching exit code.
//!
//! For non-Ask modes (Plan / Review / Debug / Research) the context is passed
//! to `delegation::build_prompt` to produce a typed DELEGATION PACKET prompt,
//! and the reply is parsed by `delegation::parse_packet`. The packet is printed
//! either as pretty JSON (--json) or as a human-readable summary.

use crate::channel::{Channel, ChannelOptions};
use crate::cli::AskArgs;
use crate::delegation::{self, Mode};
use crate::structured;
use crate::channel::{ChannelError, ErrorKind, Submitted};
use crate::receipt;
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use anyhow::{Context, Result};
use serde_json::Value;
use std::fs;

/// Largest stdin accepted as context. Beyond this a prompt is unlikely to fit
/// ChatGPT's message limit anyway, and failing before sending is cheaper than
/// a rejected turn.
pub const STDIN_LIMIT: usize = 512 * 1024;
/// How long default (auto) mode waits for the first byte from a piped stdin.
/// Some harnesses hand a child an open pipe they never write to or close; a
/// plain read would hang there for good.
const STDIN_FIRST_BYTE_WAIT: Duration = Duration::from_secs(5);
/// How long default mode waits, in all, for a piped stdin to close.
const STDIN_TOTAL_WAIT: Duration = Duration::from_secs(60);

/// One ask, as every front end describes it.
pub struct AskInput {
    pub prompt: String,
    /// Context file paths, read by [`execute`].
    pub files: Vec<String>,
    /// Image paths uploaded as attachments (see `Channel::attach_images`).
    pub images: Vec<String>,
    /// Context text already in hand (the CLI's stdin, an MCP argument).
    pub context: Option<String>,
    /// Ask for JSON matching this schema and validate it.
    pub schema: Option<SchemaSource>,
    pub request_id: Option<String>,
    /// Recorded in the receipt; see `receipt::Receipt::owner`.
    pub owner: Option<&'static str>,
    /// Recorded in the receipt; see `receipt::Receipt::owner_token`.
    pub owner_token: Option<String>,
}

pub enum SchemaSource {
    Path(String),
    Inline(Value),
}

pub fn run(args: &AskArgs) -> Result<()> {
    let opts = channel_opts_from_args(args);
    // A request with a receipt is one a caller may cancel: SIGTERM stops its
    // reply and records how that ended, instead of killing us mid-generation.
    if args.request_id.is_some() {
        crate::channel::install_cancel_handler();
    }
    if args.output_schema.is_some() && args.mode != Mode::Ask {
        anyhow::bail!("--output-schema works with plain ask only, not --mode {:?}", args.mode);
    }
    if !args.images.is_empty() && args.mode != Mode::Ask {
        anyhow::bail!("--image works with plain ask only, not --mode {:?}", args.mode);
    }

    let mode = if args.no_stdin {
        StdinMode::Skip
    } else if args.stdin {
        StdinMode::Wait
    } else {
        StdinMode::Auto
    };
    let stdin = read_stdin(mode);

    if args.mode != Mode::Ask {
        let stdin = match stdin {
            StdinRead::Text(t) => Some(t),
            StdinRead::None => None,
            StdinRead::Failed(e) => return Err(e),
        };
        return run_delegation_mode(args, opts, stdin.as_deref());
    }

    let machine = args.json || args.output_schema.is_some();
    let mut envelope = match stdin {
        StdinRead::Failed(e) => {
            // Nothing was claimed or sent; still one envelope, still the id.
            let mut env = structured::failure(&e);
            if let Some(id) = &args.request_id {
                env["request_id"] = id.as_str().into();
            }
            env
        }
        read => {
            let input = AskInput {
                prompt: args.prompt.clone(),
                files: args.files.clone(),
                images: args.images.clone(),
                context: match read {
                    StdinRead::Text(t) => Some(t),
                    _ => None,
                },
                schema: args.output_schema.clone().map(SchemaSource::Path),
                request_id: args.request_id.clone(),
                owner: None,
                owner_token: None,
            };
            execute(&input, opts)
        }
    };

    let status = envelope["status"].as_str().unwrap_or("failed").to_string();
    if machine {
        println!("{envelope}");
        let code = structured::exit_code(&status);
        if code != 0 {
            use std::io::Write;
            let _ = std::io::stdout().flush();
            std::process::exit(code);
        }
        return Ok(());
    }
    // Plain text, as before: the reply on stdout, a failure as an error.
    if status == "completed" {
        if let Some(text) = envelope["result"]["text"].as_str() {
            println!("{text}");
            return Ok(());
        }
    }
    let message = envelope["error"]["message"]
        .take()
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("ask ended with status {status}"));
    Err(anyhow::anyhow!(message))
}

/// The ask core: one turn, one envelope. See the module docs for what it
/// must never do.
pub fn execute(input: &AskInput, mut opts: ChannelOptions) -> Value {
    let schema = match &input.schema {
        None => None,
        Some(source) => match load_schema(source) {
            Ok(s) => Some(s),
            Err(why) => return tag(structured::schema_error(&why), input),
        },
    };
    let request = match ask_message(input) {
        Ok(m) => m,
        Err(e) => return tag(structured::failure(&e), input),
    };
    // Checked before the receipt is claimed: a bad path must not cost a turn.
    let images = match check_images(&input.images) {
        Ok(i) => i,
        Err(e) => return tag(structured::failure(&e), input),
    };
    match claim_receipt(input.request_id.as_deref(), input.owner, input.owner_token.as_deref()) {
        Ok(path) => opts.receipt = path,
        Err(e) => return tag(structured::failure(&e), input),
    }
    let message = match &schema {
        Some(s) => structured::build_message(&request, s),
        None => request,
    };

    let mut convo = None;
    let reply = Channel::connect(&opts).and_then(|mut channel| {
        channel.attach_images(images);
        let reply = channel.send(&message);
        convo = channel.conversation_id().map(str::to_string);
        channel.close();
        reply
    });
    let mut envelope = match (&schema, reply) {
        (Some(s), reply) => structured::evaluate(reply, s),
        (None, Ok(text)) => serde_json::json!({"status": "completed", "result": {"text": text}}),
        (None, Err(e)) => structured::failure(&e),
    };
    if let Some(id) = convo {
        envelope["conversation_id"] = id.into();
    }
    finish_receipt(opts.receipt.as_deref(), &envelope);

    crate::ledger::record(
        if schema.is_some() { "ask_schema" } else { "ask" },
        serde_json::json!({
            "prompt_chars": input.prompt.len(),
            "files": input.files.len(),
            "images": input.images.len(),
            "context_chars": input.context.as_ref().map(|s| s.len()),
            "model": opts.model,
            "status": envelope["status"],
        }),
    );
    tag(envelope, input)
}

/// Stamp the caller's request id on an envelope.
fn tag(mut envelope: Value, input: &AskInput) -> Value {
    if let Some(id) = &input.request_id {
        envelope["request_id"] = id.as_str().into();
    }
    envelope
}

fn load_schema(source: &SchemaSource) -> Result<structured::Schema, String> {
    match source {
        SchemaSource::Path(p) => structured::Schema::load(p),
        SchemaSource::Inline(v) => structured::Schema::from_value(v.clone()),
    }
}

// ---- context ----------------------------------------------------------------

/// Image attachments as absolute paths, each an existing file of a type the
/// ChatGPT composer accepts as an image.
pub fn check_images(paths: &[String]) -> Result<Vec<String>> {
    const KINDS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];
    const MAX_IMAGES: usize = 10;
    if paths.len() > MAX_IMAGES {
        anyhow::bail!("at most {MAX_IMAGES} images per message, got {}", paths.len());
    }
    paths
        .iter()
        .map(|p| {
            let path = std::path::Path::new(p);
            let kind = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if !KINDS.contains(&kind.as_str()) {
                anyhow::bail!("not a supported image ({}): {p}", KINDS.join(", "));
            }
            let full = fs::canonicalize(path).with_context(|| format!("image not found: {p}"))?;
            if !full.is_file() {
                anyhow::bail!("image is not a file: {p}");
            }
            Ok(plain_path(&full.to_string_lossy()))
        })
        .collect()
}

/// `canonicalize` yields a verbatim path on Windows (`\\?\C:\x`, or
/// `\\?\UNC\server\share\x` for a network file); chrome-use wants the plain
/// form (`C:\x`, `\\server\share\x`). Other paths pass through.
fn plain_path(p: &str) -> String {
    if let Some(rest) = p.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    p.strip_prefix(r"\\?\").unwrap_or(p).to_string()
}

#[derive(Debug, PartialEq, Eq)]
struct FileSelection { path: String, lines: Option<Vec<usize>> }

/// Upper bound on how many lines one `--file` selector may expand to, so a
/// crafted range cannot allocate unbounded memory before the file is opened.
const MAX_SELECTED_LINES: usize = 1_000_000;

fn parse_file_selection(spec: &str) -> Result<FileSelection> {
    // A spec that exists on disk keeps its literal meaning, so legacy paths
    // that merely look like selectors (`notes:1`) never change behavior.
    if std::path::Path::new(spec).is_file() {
        return Ok(FileSelection { path: spec.into(), lines: None });
    }
    let Some((path, suffix)) = spec.rsplit_once(':') else { return Ok(FileSelection { path: spec.into(), lines: None }); };
    if !suffix.chars().all(|c| c.is_ascii_digit() || c == ',' || c == '-') { return Ok(FileSelection { path: spec.into(), lines: None }); }
    if path.is_empty() || suffix.is_empty() { anyhow::bail!("invalid line selector in --file {spec:?}"); }
    let mut lines = Vec::new();
    for part in suffix.split(',') {
        if part.is_empty() { anyhow::bail!("empty item in --file line selector: {spec:?}"); }
        if let Some((a, b)) = part.split_once('-') {
            if a.is_empty() || b.is_empty() || b.contains('-') { anyhow::bail!("invalid line range {part:?}"); }
            let start: usize = a.parse().context("invalid line range start")?;
            let end: usize = b.parse().context("invalid line range end")?;
            if start == 0 || end == 0 || start > end { anyhow::bail!("line range must be positive and ascending: {part:?}"); }
            let width = end - start + 1;
            if lines.len().saturating_add(width) > MAX_SELECTED_LINES {
                anyhow::bail!("line selector in --file {spec:?} selects more than {MAX_SELECTED_LINES} lines");
            }
            lines.extend(start..=end);
        } else {
            let n: usize = part.parse().context("invalid line number")?;
            if n == 0 { anyhow::bail!("line numbers are one-based; 0 is invalid"); }
            if lines.len() >= MAX_SELECTED_LINES {
                anyhow::bail!("line selector in --file {spec:?} selects more than {MAX_SELECTED_LINES} lines");
            }
            lines.push(n);
        }
    }
    Ok(FileSelection { path: path.into(), lines: Some(lines) })
}

fn select_file_lines(contents: &str, lines: &[usize], spec: &str) -> Result<String> {
    let all: Vec<&str> = contents.lines().collect();
    if let Some(&n) = lines.iter().find(|&&n| n > all.len()) { anyhow::bail!("line {n} in --file {spec:?} exceeds file length ({})", all.len()); }
    Ok(lines.iter().map(|&n| format!("{n}| {}", all[n - 1])).collect::<Vec<_>>().join("\n"))
}

fn format_line_ranges(lines: &[usize]) -> String {
    let mut out = Vec::new(); let mut it = lines.iter().copied();
    if let Some(mut start) = it.next() { let mut end = start; for n in it {
        if n == end + 1 { end = n; } else { out.push(if start == end { start.to_string() } else { format!("{start}-{end}") }); start = n; end = n; }
    } out.push(if start == end { start.to_string() } else { format!("{start}-{end}") }); }
    out.join(",")
}

/// Read one `--file` spec (`path` or `path:lines`) into the display path
/// (annotated with the selected ranges) and the content to attach. Shared by
/// the plain ask core and the delegation modes so both honor selectors.
fn load_context_file(spec: &str) -> Result<(String, String)> {
    let selection = parse_file_selection(spec)?;
    let contents = fs::read_to_string(&selection.path)
        .with_context(|| format!("failed to read context file: {}", selection.path))?;
    match &selection.lines {
        Some(lines) => {
            let selected = select_file_lines(&contents, lines, spec)?;
            let ranges = format_line_ranges(lines);
            Ok((format!("{} (lines: {ranges})", selection.path), selected))
        }
        None => Ok((selection.path, contents)),
    }
}

/// The ask message: each context file, then stdin, as fenced blocks, then the
/// prompt.
fn ask_message(input: &AskInput) -> Result<String> {
    let mut files = Vec::new();
    for spec in &input.files {
        files.push(load_context_file(spec)?);
    }
    Ok(compose(&files, input.context.as_deref(), &input.prompt))
}

/// Pure assembly of the ask message.
fn compose(files: &[(String, String)], context: Option<&str>, prompt: &str) -> String {
    let mut message = String::new();
    for (path, contents) in files {
        message.push_str(&format!("Context file: {path}\n{}\n\n", fenced(contents)));
    }
    if let Some(text) = context.filter(|t| !t.trim().is_empty()) {
        message.push_str(&format!("Additional context:\n{}\n\n", fenced(text)));
    }
    message.push_str(prompt);
    message
}

/// `text` in a code fence longer than any backtick run inside it, so content
/// that itself holds ``` (a diff of a Markdown file, say) cannot end it early.
fn fenced(text: &str) -> String {
    let longest = text
        .split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}\n{}\n{fence}", text.trim_end_matches('\n'))
}

// ---- stdin ------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StdinMode {
    /// Read it if it is not a terminal, within [`AUTO_WAIT`].
    Auto,
    /// Read it to EOF, however long that takes.
    Wait,
    Skip,
}

enum StdinRead {
    Text(String),
    None,
    Failed(anyhow::Error),
}

/// How long `ask` waits on stdin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StdinWait {
    /// For the first byte (or EOF). `None` waits for good.
    first: Option<Duration>,
    /// For EOF, counted from the start. `None` waits for good.
    total: Option<Duration>,
}

/// Default mode: an explicit deadline at each stage, so neither a pipe that
/// never speaks nor one that never closes can hang the run.
const AUTO_WAIT: StdinWait = StdinWait {
    first: Some(STDIN_FIRST_BYTE_WAIT),
    total: Some(STDIN_TOTAL_WAIT),
};
/// `--stdin`: the caller said the context is coming, so wait for it.
const EXPLICIT_WAIT: StdinWait = StdinWait { first: None, total: None };

fn read_stdin(mode: StdinMode) -> StdinRead {
    let wait = match mode {
        StdinMode::Skip => return StdinRead::None,
        StdinMode::Auto if std::io::stdin().is_terminal() => return StdinRead::None,
        StdinMode::Auto => AUTO_WAIT,
        StdinMode::Wait => EXPLICIT_WAIT,
    };
    read_capped(std::io::stdin(), STDIN_LIMIT, wait)
}

fn not_submitted(message: String) -> StdinRead {
    StdinRead::Failed(ChannelError::new(ErrorKind::NotSubmitted, message).into())
}

/// Read `r` to EOF on a helper thread, up to `cap` bytes, within `wait`.
///
/// A deadline that passes FAILS the ask (`not_submitted`) rather than sending
/// it without the context: a slow `git diff` is still a diff the caller meant
/// to send, and answering without it would look like success. An abandoned
/// reader thread stays parked on its read and ends with the process.
fn read_capped<R: Read + Send + 'static>(mut r: R, cap: usize, wait: StdinWait) -> StdinRead {
    enum Ev {
        Started,
        Done(std::io::Result<Vec<u8>>),
        TooLarge,
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        let mut started = false;
        loop {
            match r.read(&mut chunk) {
                Ok(n) => {
                    if !started {
                        started = true;
                        let _ = tx.send(Ev::Started);
                    }
                    if n == 0 {
                        let _ = tx.send(Ev::Done(Ok(buf)));
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() > cap {
                        let _ = tx.send(Ev::TooLarge);
                        return;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let _ = tx.send(Ev::Done(Err(e)));
                    return;
                }
            }
        }
    });

    let begun = Instant::now();
    let mut started = false;
    loop {
        // The next deadline: the first byte until one arrives, then EOF.
        let limit = if started { wait.total } else { wait.first.or(wait.total) };
        let ev = match limit {
            None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            Some(d) => rx.recv_timeout(d.saturating_sub(begun.elapsed())),
        };
        match ev {
            Ok(Ev::Started) => started = true,
            Ok(Ev::Done(Ok(bytes))) => {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                return if text.trim().is_empty() { StdinRead::None } else { StdinRead::Text(text) };
            }
            Ok(Ev::Done(Err(e))) => return not_submitted(format!("could not read stdin: {e}")),
            Ok(Ev::TooLarge) => {
                return not_submitted(format!(
                    "stdin is larger than {} KiB; nothing was sent. Trim it, or pass the \
                     relevant part with --file",
                    cap / 1024
                ))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let secs = begun.elapsed().as_secs();
                return not_submitted(if started {
                    format!(
                        "stdin was still open after {secs}s; nothing was sent. Pass --stdin to \
                         wait for it to close, or --no-stdin to ignore it"
                    )
                } else {
                    format!(
                        "stdin is open but sent nothing in {secs}s; nothing was sent. Pass \
                         --no-stdin if there is no context to pipe in, or --stdin to wait for it"
                    )
                });
            }
            // The reader always reports before it ends.
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return not_submitted("stdin reader stopped unexpectedly".into())
            }
        }
    }
}

/// Claim the receipt for `--request-id` before anything is sent. Refuses an
/// id whose earlier request may have reached ChatGPT: the caller asked for a
/// receipt precisely so that a lost reply is looked up, not sent twice.
fn claim_receipt(
    request_id: Option<&str>,
    owner: Option<&str>,
    owner_token: Option<&str>,
) -> Result<Option<PathBuf>> {
    let Some(id) = request_id else { return Ok(None) };
    if !receipt::valid_id(id) {
        anyhow::bail!("invalid --request-id {id:?}: use letters, digits, '.', '_' or '-' (up to 128)");
    }
    let path = receipt::path_for(id);
    let mut fresh = receipt::Receipt::accepted(id);
    fresh.owner = owner.map(str::to_string);
    fresh.owner_token = owner_token.map(str::to_string);
    if receipt::create(&path, &fresh)
        .with_context(|| format!("could not write receipt {}", path.display()))?
    {
        return Ok(Some(path));
    }
    // The id is taken. Reuse it only if its receipt proves nothing was sent;
    // an unreadable receipt proves nothing, so it counts as taken.
    let existing = receipt::load(&path);
    if !receipt::may_send(existing.as_ref()) || existing.is_none() {
        let (state, submitted) = existing
            .as_ref()
            .map(|r| (r.state.as_str(), r.submitted.as_str()))
            .unwrap_or(("unreadable", "unknown"));
        // `submitted` describes the EARLIER request — the one a caller must
        // not resend — not this refused call, which sent nothing.
        let prior = if submitted == "yes" { Submitted::Yes } else { Submitted::Unknown };
        return Err(ChannelError::new(
            ErrorKind::Duplicate,
            format!(
                "request {id:?} already exists (state {state}, submitted {submitted}); not \
                 sending it again. Look it up with: chatgpt-use status {id}"
            ),
        )
        .with_submitted(prior)
        .into());
    }
    receipt::save(&path, &fresh)
        .with_context(|| format!("could not write receipt {}", path.display()))?;
    Ok(Some(path))
}

/// Close the receipt, if there is one, with the turn's outcome.
fn finish_receipt(path: Option<&std::path::Path>, envelope: &serde_json::Value) {
    if let Some(path) = path {
        receipt::finish(path, envelope);
    }
}

// ---- Non-Ask delegation modes -----------------------------------------------

fn run_delegation_mode(args: &AskArgs, opts: ChannelOptions, stdin: Option<&str>) -> Result<()> {
    // Collect all --file contents (and stdin) into one compact context block.
    let mut context = String::new();
    for file_spec in &args.files {
        let (path, contents) = load_context_file(file_spec)?;
        context.push_str(&format!("### File: {path}\n{}\n\n", fenced(&contents)));
    }
    if let Some(text) = stdin {
        context.push_str(&format!("### stdin\n{}\n\n", fenced(text)));
    }

    // Build the mode-typed delegation-packet prompt.
    let message = delegation::build_prompt(args.mode, &args.prompt, &context);

    // Connect, send, always close even on error.
    let mut channel = Channel::connect(&opts)?;
    let reply_result = channel.send(&message);
    channel.close();

    let reply = reply_result?;

    // Parse the structured reply into a DelegationPacket.
    let packet = delegation::parse_packet(&reply)
        .with_context(|| "ChatGPT reply did not contain a valid delegation packet")?;

    crate::ledger::record(
        "delegate",
        serde_json::json!({
            "mode": format!("{:?}", args.mode),
            "goal": packet.goal,
            "verdict": format!("{:?}", packet.verdict),
            "model": args.channel.model,
        }),
    );

    if args.json {
        // Machine-readable: emit the packet as pretty JSON.
        let json = serde_json::to_string_pretty(&packet)
            .context("failed to serialize delegation packet")?;
        println!("{json}");
    } else {
        // Human-readable summary.
        print_packet_summary(&packet);
    }

    Ok(())
}

/// Print a structured, human-readable summary of the delegation packet.
fn print_packet_summary(packet: &delegation::DelegationPacket) {
    println!("Goal: {}", packet.goal);
    println!("Verdict: {:?}", packet.verdict);

    if !packet.summary.is_empty() {
        println!("\nSummary:");
        for item in &packet.summary {
            println!("  - {item}");
        }
    }

    if !packet.plan.is_empty() {
        println!("\nPlan:");
        for step in &packet.plan {
            println!("  {}. [{}] {}", step.step, step.target, step.action);
            println!("     Success: {}", step.success_criteria);
        }
    }

    if !packet.risks.is_empty() {
        println!("\nRisks:");
        for risk in &packet.risks {
            println!("  - {risk}");
        }
    }

    if !packet.tests.is_empty() {
        println!("\nTests:");
        for test in &packet.tests {
            println!("  - {test}");
        }
    }

    if !packet.acceptance.is_empty() {
        println!("\nAcceptance:");
        for item in &packet.acceptance {
            println!("  - {item}");
        }
    }

    if !packet.do_not_do.is_empty() {
        println!("\nDo NOT do:");
        for item in &packet.do_not_do {
            println!("  - {item}");
        }
    }
}

/// Map the flattened ChannelArgs onto the engine's ChannelOptions.
fn channel_opts_from_args(args: &AskArgs) -> ChannelOptions {
    ChannelOptions {
        profile: args.channel.profile.clone(),
        session: args.channel.session.clone(),
        project: args.channel.project.clone(),
        timeout_secs: args.channel.timeout,
        model: args.channel.model.clone(),
        busy_fail: args.channel.busy == crate::cli::BusyPolicy::Fail,
        receipt: None,
        ignore_cooldown: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(prompt: &str) -> AskInput {
        AskInput {
            prompt: prompt.into(),
            files: vec![],
            images: vec![],
            context: None,
            schema: None,
            request_id: None,
            owner: None,
            owner_token: None,
        }
    }

    fn opts() -> ChannelOptions {
        ChannelOptions {
            profile: "auto".into(),
            session: None,
            project: String::new(),
            timeout_secs: 5,
            model: None,
            busy_fail: true,
            receipt: None,
            ignore_cooldown: false,
        }
    }

    #[test]
    fn images_are_checked_before_anything_is_sent() {
        let dir = std::env::temp_dir().join(format!("cgu-img-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let png = dir.join("shot.PNG");
        fs::write(&png, b"\x89PNG").unwrap();
        let ok = check_images(&[png.to_string_lossy().into()]).unwrap();
        assert!(!ok[0].starts_with(r"\\?\"));
        assert!(check_images(&[dir.join("notes.txt").to_string_lossy().into()]).is_err());
        assert!(check_images(&[dir.join("missing.png").to_string_lossy().into()]).is_err());
        assert!(check_images(&vec![png.to_string_lossy().into(); 11]).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_verbatim_paths_become_plain_ones() {
        assert_eq!(plain_path(r"\\?\C:\shots\a.png"), r"C:\shots\a.png");
        assert_eq!(plain_path(r"\\?\UNC\nas\share\a.png"), r"\\nas\share\a.png");
        assert_eq!(plain_path(r"\\nas\share\a.png"), r"\\nas\share\a.png");
        assert_eq!(plain_path("/tmp/a.png"), "/tmp/a.png");
    }

    #[test]
    fn parses_file_selection_without_line_selector() {
        for path in ["src/main.rs", r"C:\Users\me\main.rs"] {
            assert_eq!(parse_file_selection(path).unwrap(), FileSelection { path: path.into(), lines: None });
        }
    }

    #[test]
    fn parses_single_line_range_and_chained_selectors() {
        assert_eq!(parse_file_selection("a.rs:42").unwrap().lines, Some(vec![42]));
        assert_eq!(parse_file_selection("a.rs:3-5").unwrap().lines, Some(vec![3, 4, 5]));
        assert_eq!(parse_file_selection("a.rs:1,4,5,9-11").unwrap().lines, Some(vec![1, 4, 5, 9, 10, 11]));
        assert_eq!(parse_file_selection("a.rs:1-1").unwrap().lines, Some(vec![1]));
    }

    #[test]
    fn windows_drive_colon_is_not_mistaken_for_a_selector() {
        let selection = parse_file_selection(r"C:\src\main.rs").unwrap();
        assert_eq!(selection.path, r"C:\src\main.rs");
        assert_eq!(selection.lines, None);
        let selection = parse_file_selection(r"C:\src\main.rs:3-5").unwrap();
        assert_eq!(selection.path, r"C:\src\main.rs");
        assert_eq!(selection.lines, Some(vec![3, 4, 5]));
    }

    #[test]
    fn rejects_invalid_line_selectors() {
        for spec in ["a.rs:0", "a.rs:-1", "a.rs:3-2", "a.rs:1,,2", "a.rs:", ":", "a.rs:1-", "a.rs:-3", "a.rs:1-2-3"] {
            assert!(parse_file_selection(spec).is_err(), "expected {spec:?} to fail");
        }
    }

    #[test]
    fn selects_lines_with_numbers_and_formats_ranges() {
        let contents = "one\ntwo\nthree\nfour\nfive\n";
        let selected = select_file_lines(contents, &[1, 3, 4], "a.rs:1,3-4").unwrap();
        assert_eq!(selected, "1| one\n3| three\n4| four");
        assert_eq!(format_line_ranges(&[1, 4, 5, 9, 10, 11]), "1,4-5,9-11");
        assert_eq!(format_line_ranges(&[42]), "42");
        assert!(select_file_lines(contents, &[6], "a.rs:6").is_err());
    }

    #[test]
    fn ask_message_includes_only_selected_file_lines() {
        let dir = std::env::temp_dir().join(format!("cgu-ask-lines-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.rs");
        fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap();
        let mut i = input("question");
        i.files = vec![format!("{}:2,4", path.display())];
        let message = ask_message(&i).unwrap();
        assert!(message.contains(&format!("Context file: {} (lines: 2,4)", path.display())));
        assert!(message.contains("2| two\n4| four"));
        assert!(!message.contains("1| one"));
        assert!(!message.contains("3| three"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn existing_literal_path_wins_over_selector_syntax() {
        let dir = std::env::temp_dir().join(format!("cgu-literal-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let shadow = dir.join("notes:1");
        fs::write(&shadow, "literal\n").unwrap();
        let spec = shadow.display().to_string();
        let selection = parse_file_selection(&spec).unwrap();
        assert_eq!(selection, FileSelection { path: spec.clone(), lines: None });
        fs::remove_file(&shadow).unwrap();
        fs::write(dir.join("notes"), "whole\n").unwrap();
        let selection = parse_file_selection(&spec).unwrap();
        assert_eq!(selection.path, dir.join("notes").display().to_string());
        assert_eq!(selection.lines, Some(vec![1]));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_runaway_line_ranges() {
        for spec in ["a.rs:1-2000000", "a.rs:1-99999999999", "a.rs:1-600000,600001-1200000"] {
            assert!(parse_file_selection(spec).is_err(), "expected {spec:?} to fail");
        }
    }

    #[test]
    fn load_context_file_applies_selector_and_annotates_path() {
        let dir = std::env::temp_dir().join(format!("cgu-load-ctx-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.rs");
        fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap();
        let spec = format!("{}:2,4", path.display());
        let (display, contents) = load_context_file(&spec).unwrap();
        assert_eq!(display, format!("{} (lines: 2,4)", path.display()));
        assert_eq!(contents, "2| two\n4| four");
        let plain = path.display().to_string();
        let (display, contents) = load_context_file(&plain).unwrap();
        assert_eq!(display, plain);
        assert_eq!(contents, "one\ntwo\nthree\nfour\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compose_puts_files_then_stdin_then_prompt() {
        let m = compose(&[("a.rs".into(), "fn a() {}\n".into())], Some("diff --git x"), "review");
        let (a, s, p) = (m.find("a.rs").unwrap(), m.find("diff --git").unwrap(), m.rfind("review").unwrap());
        assert!(a < s && s < p, "{m}");
        assert!(m.contains("Additional context:"), "{m}");
        assert!(m.ends_with("review"));
    }

    #[test]
    fn blank_stdin_adds_nothing() {
        assert_eq!(compose(&[], Some("  \n"), "q"), "q");
        assert_eq!(compose(&[], None, "q"), "q");
    }

    #[test]
    fn fences_outgrow_backticks_in_the_content() {
        let f = fenced("x\n```\ny\n````\nz");
        assert!(f.starts_with("`````\n") && f.ends_with("\n`````"), "{f}");
        assert!(fenced("plain").starts_with("```\n"));
    }

    const QUICK: StdinWait = StdinWait {
        first: Some(Duration::from_millis(300)),
        total: Some(Duration::from_millis(900)),
    };

    fn failure_message(read: StdinRead) -> String {
        match read {
            StdinRead::Failed(e) => {
                let env = structured::failure(&e);
                assert_eq!(env["status"], "failed");
                assert_eq!(env["error"]["kind"], "not_submitted");
                assert_eq!(env["error"]["submitted"], "no");
                env["error"]["message"].as_str().unwrap().to_string()
            }
            StdinRead::Text(t) => panic!("expected a failure, got text {t:?}"),
            StdinRead::None => panic!("expected a failure, got no context"),
        }
    }

    /// A scripted stdin: each step waits, then yields bytes, EOF or an error;
    /// after the script it blocks for good, like a pipe nobody closes.
    enum Step {
        Wait(u64),
        Bytes(&'static [u8]),
        Eof,
        Fail,
    }
    struct Script(std::collections::VecDeque<Step>);
    impl Read for Script {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            loop {
                match self.0.pop_front() {
                    Some(Step::Wait(ms)) => std::thread::sleep(Duration::from_millis(ms)),
                    Some(Step::Bytes(b)) => {
                        buf[..b.len()].copy_from_slice(b);
                        return Ok(b.len());
                    }
                    Some(Step::Eof) => return Ok(0),
                    Some(Step::Fail) => return Err(std::io::Error::other("broken pipe")),
                    None => std::thread::sleep(Duration::from_secs(3600)),
                }
            }
        }
    }
    fn script(steps: Vec<Step>) -> Script {
        Script(steps.into())
    }

    #[test]
    fn reads_piped_text_to_eof() {
        let r = std::io::Cursor::new(b"hello\nworld\n".to_vec());
        match read_capped(r, 1024, QUICK) {
            StdinRead::Text(t) => assert_eq!(t, "hello\nworld\n"),
            _ => panic!("expected text"),
        }
    }

    #[test]
    fn empty_stdin_is_no_context() {
        let r = std::io::Cursor::new(Vec::new());
        assert!(matches!(read_capped(r, 1024, QUICK), StdinRead::None));
    }

    #[test]
    fn oversized_stdin_fails_before_sending() {
        let r = std::io::Cursor::new(vec![b'x'; 5000]);
        assert!(failure_message(read_capped(r, 1024, EXPLICIT_WAIT)).contains("larger than"));
    }

    #[test]
    fn a_read_error_on_the_first_read_is_a_failure_not_a_panic() {
        for wait in [QUICK, EXPLICIT_WAIT] {
            let msg = failure_message(read_capped(script(vec![Step::Fail]), 1024, wait));
            assert!(msg.contains("could not read stdin"), "{msg}");
        }
    }

    #[test]
    fn a_read_error_mid_stream_is_a_failure() {
        let r = script(vec![Step::Bytes(b"part"), Step::Fail]);
        assert!(failure_message(read_capped(r, 1024, QUICK)).contains("could not read stdin"));
    }

    #[test]
    fn a_silent_open_pipe_fails_closed_in_auto_mode() {
        let started = Instant::now();
        let msg = failure_message(read_capped(script(vec![]), 1024, QUICK));
        assert!(msg.contains("sent nothing") && msg.contains("--no-stdin"), "{msg}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn a_late_first_byte_fails_rather_than_dropping_the_context() {
        let r = script(vec![Step::Wait(600), Step::Bytes(b"slow diff"), Step::Eof]);
        assert!(failure_message(read_capped(r, 1024, QUICK)).contains("sent nothing"));
    }

    #[test]
    fn a_first_byte_in_time_then_a_prompt_close_is_read() {
        let r = script(vec![Step::Wait(100), Step::Bytes(b"diff"), Step::Wait(100), Step::Eof]);
        assert!(matches!(read_capped(r, 1024, QUICK), StdinRead::Text(t) if t == "diff"));
    }

    #[test]
    fn a_pipe_that_never_closes_hits_the_total_deadline() {
        let started = Instant::now();
        let r = script(vec![Step::Bytes(b"some")]);
        let msg = failure_message(read_capped(r, 1024, QUICK));
        assert!(msg.contains("still open") && msg.contains("--stdin"), "{msg}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn explicit_stdin_waits_past_the_auto_deadlines() {
        let r = script(vec![Step::Wait(1200), Step::Bytes(b"late"), Step::Wait(200), Step::Eof]);
        assert!(matches!(read_capped(r, 1024, EXPLICIT_WAIT), StdinRead::Text(t) if t == "late"));
    }

    #[test]
    fn execute_reports_an_unreadable_file_as_one_envelope() {
        let mut i = input("q");
        i.files = vec!["/nonexistent/cgu-ask-test".into()];
        i.request_id = Some("cgu-test-unreadable".into());
        let env = execute(&i, opts());
        assert_eq!(env["status"], "failed");
        assert_eq!(env["error"]["submitted"], "no");
        assert_eq!(env["request_id"], "cgu-test-unreadable");
        assert!(env["error"]["message"].as_str().unwrap().contains("cgu-ask-test"));
        // Failed before the receipt was claimed: the id stays free.
        assert!(receipt::load(&receipt::path_for("cgu-test-unreadable")).is_none());
    }

    #[test]
    fn execute_reports_a_bad_schema_as_schema_error() {
        let mut i = input("q");
        i.schema = Some(SchemaSource::Path("/nonexistent/schema.json".into()));
        let env = execute(&i, opts());
        assert_eq!(env["status"], "schema_error");
        assert_eq!(structured::exit_code("schema_error"), 8);
    }
}
