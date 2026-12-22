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
/// Shared budget for everything the --line selectors render into one ask.
/// Selectors exist to send a bounded excerpt; a pile of them (or a few huge
/// lines) is stdin's problem in another shape, so it fails before sending.
pub const SELECTED_BYTES_LIMIT: usize = 512 * 1024;

/// How long default (auto) mode waits for the first byte from a piped stdin.
/// Some harnesses hand a child an open pipe they never write to or close; a
/// plain read would hang there for good.
const STDIN_FIRST_BYTE_WAIT: Duration = Duration::from_secs(5);
/// How long default mode waits, in all, for a piped stdin to close.
const STDIN_TOTAL_WAIT: Duration = Duration::from_secs(60);

/// One `--file` together with its `--line` selector, as paired from the
/// command line (see `pair_files_lines`). An MCP caller passes both arrays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileArg {
    pub path: String,
    /// Raw selector spec (`42`, `3-10`, `1,4,5,9-11`); `None` sends the whole file.
    pub lines: Option<String>,
}

/// One ask, as every front end describes it.
pub struct AskInput {
    pub prompt: String,
    /// Context files with their optional line selectors, read by [`execute`].
    pub files: Vec<FileArg>,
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

pub fn run(args: &AskArgs, matches: &clap::ArgMatches) -> Result<()> {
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
    let machine = args.mode == Mode::Ask && (args.json || args.output_schema.is_some());
    // Pairing is a CLI-surface concern: fail before stdin is even read, but
    // still with the one envelope a machine caller was promised.
    let files = match pair_files_lines(matches) {
        Ok(files) => files,
        Err(e) if machine => return print_envelope(&failure_envelope(&e, args.request_id.as_deref())),
        Err(e) => return Err(e),
    };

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
        return run_delegation_mode(args, &files, opts, stdin.as_deref());
    }

    let mut envelope = match stdin {
        // Nothing was claimed or sent; still one envelope, still the id.
        StdinRead::Failed(e) => failure_envelope(&e, args.request_id.as_deref()),
        read => {
            let input = AskInput {
                prompt: args.prompt.clone(),
                files,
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
        return print_envelope(&envelope);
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

/// The envelope of an ask that failed before anything was claimed or sent.
fn failure_envelope(e: &anyhow::Error, request_id: Option<&str>) -> Value {
    let mut envelope = structured::failure(e);
    if let Some(id) = request_id {
        envelope["request_id"] = id.into();
    }
    envelope
}

/// Machine output: the envelope on stdout, its status as the exit code.
fn print_envelope(envelope: &Value) -> Result<()> {
    println!("{envelope}");
    let code = structured::exit_code(envelope["status"].as_str().unwrap_or("failed"));
    if code != 0 {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        std::process::exit(code);
    }
    Ok(())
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

/// Pair each `--line` with the `--file` it follows on the command line. clap
/// keeps each option's repeats but loses the interleaving, so the raw matches
/// are consulted: `indices_of` yields each value's argv position, `get_raw`
/// the values themselves, in the same order. At most one --line per --file,
/// and none before the first --file.
fn pair_files_lines(matches: &clap::ArgMatches) -> Result<Vec<FileArg>> {
    let Some((name, sub)) = matches.subcommand() else {
        anyhow::bail!("expected a subcommand to pair --file with --line");
    };
    anyhow::ensure!(name == "ask", "--file/--line pairing applies to the ask subcommand");
    let files: Vec<(usize, &std::ffi::OsStr)> = sub
        .indices_of("files")
        .into_iter()
        .flatten()
        .zip(sub.get_raw("files").into_iter().flatten())
        .collect();
    let mut lines: Vec<(usize, &std::ffi::OsStr)> = sub
        .indices_of("lines")
        .into_iter()
        .flatten()
        .zip(sub.get_raw("lines").into_iter().flatten())
        .collect();
    lines.sort_unstable();
    let mut paired: Vec<(&std::ffi::OsStr, Option<&std::ffi::OsStr>)> =
        files.iter().map(|(_, path)| (*path, None)).collect();
    for (lidx, line) in &lines {
        // The --file this --line follows: the last --file before it on argv.
        let pos = match files.iter().rposition(|(fidx, _)| fidx < lidx) {
            Some(pos) => pos,
            None => anyhow::bail!("--line {line:?} appears before any --file"),
        };
        if paired[pos].1.is_some() {
            anyhow::bail!("multiple --line for --file {}", paired[pos].0.to_string_lossy());
        }
        paired[pos].1 = Some(line);
    }
    paired
        .into_iter()
        .map(|(path, spec)| {
            Ok(FileArg {
                path: path.to_str().context("--file path is not valid unicode")?.to_string(),
                lines: spec
                    .map(|s| s.to_str().context("--line spec is not valid unicode").map(str::to_string))
                    .transpose()?,
            })
        })
        .collect()
}

/// Parse one `--line` spec (`42`, `3-10` or `1,4,5,9-11`) into ranges. The
/// result stays lazy: a `1-999999999999` range costs one pair, never a vector
/// of indices, and is only checked against the file's real length once the
/// lines are rendered.
fn parse_line_spec(spec: &str) -> Result<Vec<(usize, usize)>> {
    anyhow::ensure!(!spec.is_empty(), "empty --line spec");
    anyhow::ensure!(spec.chars().all(|c| c.is_ascii_digit() || c == ',' || c == '-'), "invalid characters in --line {spec:?}");
    let mut ranges = Vec::new();
    for part in spec.split(',') {
        anyhow::ensure!(!part.is_empty(), "empty item in --line {spec:?}");
        if let Some((a, b)) = part.split_once('-') {
            anyhow::ensure!(!a.is_empty() && !b.is_empty() && !b.contains('-'), "invalid line range {part:?}");
            let start: usize = a.parse().context("invalid line range start")?;
            let end: usize = b.parse().context("invalid line range end")?;
            anyhow::ensure!(start >= 1 && end >= start, "line ranges are 1-based and ascending: {part:?}");
            ranges.push((start, end));
        } else {
            let n: usize = part.parse().context("invalid line number")?;
            anyhow::ensure!(n >= 1, "line numbers are one-based; 0 is invalid");
            ranges.push((n, n));
        }
    }
    Ok(ranges)
}

/// Render the selected ranges as `N| line` context, charging every rendered
/// line to the ask-wide `budget` and failing the moment it is exceeded, so an
/// over-large selection is rejected before anything is sent.
fn select_file_lines(contents: &str, ranges: &[(usize, usize)], path: &str, spec: &str, budget: &mut usize) -> Result<String> {
    let all: Vec<&str> = contents.lines().collect();
    let mut out = String::new();
    for &(start, end) in ranges {
        anyhow::ensure!(end <= all.len(), "--line {spec:?} on {path} selects beyond the end of the file ({} lines)", all.len());
        for n in start..=end {
            let piece = format!("{n}| {}", all[n - 1]);
            // A newline is only written between lines.
            *budget += piece.len() + usize::from(!out.is_empty());
            anyhow::ensure!(*budget <= SELECTED_BYTES_LIMIT, "selected context exceeds {} KiB in total (reached while reading {path}); nothing was sent. Narrow the --line selectors.", SELECTED_BYTES_LIMIT / 1024);
            if !out.is_empty() { out.push('\n'); }
            out.push_str(&piece);
        }
    }
    Ok(out)
}

/// Sorted and merged, so reordered or overlapping selectors send and annotate
/// each line once.
fn merge_line_ranges(ranges: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut sorted = ranges.to_vec();
    sorted.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for &(start, end) in &sorted {
        match merged.last_mut() {
            Some((_, last)) if start <= last.saturating_add(1) => *last = (*last).max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// Merged ranges as `1,4-5,9-11` for the context-file header.
fn format_line_ranges(ranges: &[(usize, usize)]) -> String {
    ranges.iter().map(|&(s, e)| if s == e { s.to_string() } else { format!("{s}-{e}") }).collect::<Vec<_>>().join(",")
}

/// Read one `--file` and its optional `--line` selector into the display path
/// (annotated with the selected ranges) and the content to attach. The spec is
/// parsed before the file is read; the rendered selection adds to the ask-wide
/// `budget`. Shared by the plain ask core and the delegation modes.
fn load_context_file(file: &FileArg, budget: &mut usize) -> Result<(String, String)> {
    let ranges = file.lines.as_deref().map(parse_line_spec).transpose()?.map(|r| merge_line_ranges(&r));
    let contents = fs::read_to_string(&file.path)
        .with_context(|| format!("failed to read context file: {}", file.path))?;
    match (ranges, file.lines.as_deref()) {
        (Some(ranges), Some(spec)) => {
            let selected = select_file_lines(&contents, &ranges, &file.path, spec, budget)?;
            Ok((format!("{} (lines: {})", file.path, format_line_ranges(&ranges)), selected))
        }
        _ => Ok((file.path.clone(), contents)),
    }
}

/// The ask message: each context file, then stdin, as fenced blocks, then the
/// prompt.
fn ask_message(input: &AskInput) -> Result<String> {
    let mut files = Vec::new();
    // One budget for every selection in this ask; see SELECTED_BYTES_LIMIT.
    let mut budget = 0usize;
    for file in &input.files {
        files.push(load_context_file(file, &mut budget)?);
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

fn run_delegation_mode(args: &AskArgs, files: &[FileArg], opts: ChannelOptions, stdin: Option<&str>) -> Result<()> {
    // Collect all --file contents (and stdin) into one compact context block.
    let mut context = String::new();
    let mut budget = 0usize;
    for file in files {
        let (path, contents) = load_context_file(file, &mut budget)?;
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
    use clap::CommandFactory;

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
    fn parses_line_specs_into_lazy_ranges() {
        assert_eq!(parse_line_spec("42").unwrap(), vec![(42, 42)]);
        assert_eq!(parse_line_spec("3-5").unwrap(), vec![(3, 5)]);
        assert_eq!(parse_line_spec("1,4,5,9-11").unwrap(), vec![(1, 1), (4, 4), (5, 5), (9, 11)]);
        assert_eq!(parse_line_spec("7-7").unwrap(), vec![(7, 7)]);
    }

    #[test]
    fn rejects_invalid_line_specs() {
        for spec in ["0", "-1", "3-2", "1,,2", "", "1-", "-3", "1-2-3", "abc", "a.rs:1"] {
            assert!(parse_line_spec(spec).is_err(), "expected {spec:?} to fail");
        }
    }

    fn ask_matches(args: &[&str]) -> clap::ArgMatches {
        let mut argv = vec!["chatgpt-use".to_string()];
        argv.extend(args.iter().map(|s| s.to_string()));
        crate::cli::Cli::command().try_get_matches_from(argv).unwrap()
    }

    #[test]
    fn pairs_each_line_with_the_file_it_follows() {
        let m = ask_matches(&["ask", "q", "--file", "a.rs", "--line", "1-2", "--file", "b.rs", "--line", "9", "--file", "c.rs"]);
        assert_eq!(
            pair_files_lines(&m).unwrap(),
            vec![
                FileArg { path: "a.rs".into(), lines: Some("1-2".into()) },
                FileArg { path: "b.rs".into(), lines: Some("9".into()) },
                FileArg { path: "c.rs".into(), lines: None },
            ]
        );
    }

    #[test]
    fn two_line_selectors_on_one_file_are_rejected() {
        let m = ask_matches(&["ask", "q", "--file", "a.rs", "--line", "1", "--line", "2"]);
        let err = pair_files_lines(&m).unwrap_err().to_string();
        assert!(err.contains("multiple --line"), "{err}");
    }

    #[test]
    fn a_line_selector_needs_a_file_before_it() {
        let m = ask_matches(&["ask", "q", "--line", "1", "--file", "a.rs"]);
        let err = pair_files_lines(&m).unwrap_err().to_string();
        assert!(err.contains("before any --file"), "{err}");
        let m = ask_matches(&["ask", "q", "--line", "1"]);
        assert!(pair_files_lines(&m).is_err());
    }

    #[test]
    fn selects_lines_with_numbers_and_formats_ranges() {
        let contents = "one\ntwo\nthree\nfour\nfive\n";
        let mut budget = 0usize;
        let selected = select_file_lines(contents, &[(1, 1), (3, 4)], "a.rs", "1,3-4", &mut budget).unwrap();
        assert_eq!(selected, "1| one\n3| three\n4| four");
        assert_eq!(format_line_ranges(&merge_line_ranges(&[(1, 1), (4, 4), (5, 5), (9, 11)])), "1,4-5,9-11");
        assert_eq!(format_line_ranges(&[(42, 42)]), "42");
        assert!(select_file_lines(contents, &[(6, 6)], "a.rs", "6", &mut budget).is_err());
        // Overlapping or reordered selectors annotate the same lines once.
        assert_eq!(merge_line_ranges(&[(5, 5), (1, 3), (2, 4)]), vec![(1, 5)]);
    }

    #[test]
    fn overlapping_selectors_send_each_line_once() {
        let path = std::env::temp_dir().join(format!("cgu-overlap-{}.rs", std::process::id()));
        fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap();
        let file = FileArg { path: path.display().to_string(), lines: Some("2-4,1-3".into()) };
        let (name, text) = load_context_file(&file, &mut 0).unwrap();
        assert!(name.ends_with("(lines: 1-4)"), "{name}");
        assert_eq!(text, "1| one\n2| two\n3| three\n4| four");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_selection_of_exactly_the_limit_fits() {
        // "1| " + x + "\n" + "2| y" is exactly the limit.
        let contents = format!("{}\ny\n", "x".repeat(SELECTED_BYTES_LIMIT - 8));
        let text = select_file_lines(&contents, &[(1, 2)], "a", "1-2", &mut 0).unwrap();
        assert_eq!(text.len(), SELECTED_BYTES_LIMIT);
        assert!(select_file_lines(&contents, &[(1, 2)], "a", "1-2", &mut 1).is_err());
    }

    #[test]
    fn a_pairing_failure_keeps_the_request_id_in_its_envelope() {
        let m = ask_matches(&["ask", "q", "--json", "--line", "1"]);
        let env = failure_envelope(&pair_files_lines(&m).unwrap_err(), Some("req-1"));
        assert_eq!(env["status"], "failed");
        assert_eq!(env["request_id"], "req-1");
    }

    #[test]
    fn ask_message_includes_only_selected_file_lines() {
        let dir = std::env::temp_dir().join(format!("cgu-ask-lines-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.rs");
        fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap();
        let mut i = input("question");
        i.files = vec![FileArg { path: path.display().to_string(), lines: Some("2,4".into()) }];
        let message = ask_message(&i).unwrap();
        assert!(message.contains(&format!("Context file: {} (lines: 2,4)", path.display())));
        assert!(message.contains("2| two\n4| four"));
        assert!(!message.contains("1| one"));
        assert!(!message.contains("3| three"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_runaway_range_parses_lazily_and_fails_against_the_real_file() {
        let dir = std::env::temp_dir().join(format!("cgu-runaway-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tiny.rs");
        fs::write(&path, "one\n").unwrap();
        // A huge range costs one pair, never a vector of a million indices.
        assert_eq!(parse_line_spec("1-999999999999").unwrap(), vec![(1, 999_999_999_999usize)]);
        let file = FileArg { path: path.display().to_string(), lines: Some("1-999999999999".into()) };
        let mut budget = 0usize;
        let err = load_context_file(&file, &mut budget).unwrap_err().to_string();
        assert!(err.contains("beyond the end"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_selected_context_shares_one_byte_budget() {
        let dir = std::env::temp_dir().join(format!("cgu-budget-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.rs");
        fs::write(&path, vec!["x".repeat(70); 9000].join("\n")).unwrap();
        let file = FileArg { path: path.display().to_string(), lines: Some("1-9000".into()) };
        let mut budget = 0usize;
        let err = load_context_file(&file, &mut budget).unwrap_err().to_string();
        assert!(err.contains("512 KiB") && err.contains("nothing was sent"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_context_file_applies_selector_and_annotates_path() {
        let dir = std::env::temp_dir().join(format!("cgu-load-ctx-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.rs");
        fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap();
        let mut budget = 0usize;
        let file = FileArg { path: path.display().to_string(), lines: Some("2,4".into()) };
        let (display, contents) = load_context_file(&file, &mut budget).unwrap();
        assert_eq!(display, format!("{} (lines: 2,4)", path.display()));
        assert_eq!(contents, "2| two\n4| four");
        let plain = FileArg { path: path.display().to_string(), lines: None };
        let (display, contents) = load_context_file(&plain, &mut budget).unwrap();
        assert_eq!(display, path.display().to_string());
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
        i.files = vec![FileArg { path: "/nonexistent/cgu-ask-test".into(), lines: None }];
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
