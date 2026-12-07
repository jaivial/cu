//! `cu mcp`: the daemon's browser tools for any Model Context Protocol client
//! (pi, Claude Code, Codex, Cursor...), over stdio.
//!
//! The client launches `cu mcp` and speaks JSON-RPC 2.0 to it, one message per
//! line on stdin and stdout. Every tool is one request to the running daemon,
//! on the same routes the CLI uses, so the browser, its tabs, the vault and the
//! login form stay where they are: this process only translates. Logs go to
//! stderr; stdout carries protocol messages and nothing else.
//!
//! The session is this process. Page tools without `tab` or `context` work in
//! the tab the daemon leases to this pid, so one MCP connection is one page,
//! two connections never share one, and the tabs a connection opened are
//! closed when it ends (the daemon's collector is the backstop when the
//! process is killed instead).
//!
//! Credentials: `type` and `act` fill a password or a one-time code like any
//! other text when the agent has one to enter (a test account, a secret the
//! person handed over). Nothing echoes it back: no tool returns a field's value
//! (the snapshot never names a password field by its value) and this process
//! logs no arguments. When the person would rather type their own, `login_url`
//! hands them the local form, exactly like `cu login`.

use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::thread;

use crate::server::json_string;

/// Protocol revisions this server speaks, newest first. A client asking for
/// one of them gets it back; any other request gets the newest.
const PROTOCOL_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const PARSE_ERROR: i32 = -32700;
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;
const INTERNAL_ERROR: i32 = -32603;

/// What the client reads at `initialize`. pi lists the first line next to the
/// server's name in its system prompt, so it says what `cu` is in one breath.
const INSTRUCTIONS: &str = "cu drives one persistent local Chrome: navigate, read compact ref-addressable snapshots, act by ref, wait for the page, screenshots, console, network requests, script evaluation and QA marks.

- This MCP connection is one browser session: page tools without `tab` or `context` work in its own tab, opened on first use and closed when the connection ends. Another client is another session with its own tab; `tabs` says which tabs are `yours`, and the others belong to somebody else: leave them alone. `new_tab: true` on a page tool opens one more for this session.
- When several agents share this connection (a harness that runs one MCP client for all its sessions and subagents), the session's tab is shared too, and a call without `tab` lands on whichever page was opened last. Open your own with `navigate` and `new_tab: true`, keep the tab id the reply names, pass it as `tab` on every call, and `close_tab` it when you are done. Calls that name a `tab` also run side by side instead of one after the other.
- `navigate` answers the page's snapshot with its status. Read with `snapshot` (one line per element, interactive ones carry a ref such as e3) or `text` when the answer is words. Use `screenshot` only when pixels matter; give it a `path` and `inline: false` to keep the image out of the conversation.
- Act by ref with `click` and `type`, or `act` for several steps in one call; `act` answers the resulting snapshot (`click` and `type` do with `snapshot: true`). A stale ref means the page changed: take a new snapshot.
- Never pause to let a page finish. `wait` returns the moment a text, a selector or an address is there (or `gone`) and fails naming what never came; put it after the action whose result arrives later.
- Every reply to `navigate`, `click`, `type`, `act` and `wait` carries `\"console\"` when the page logged an error, threw, or had a request fail or answer 4xx/5xx since your last call: read it, it is what the action broke. `console` has the rest (warnings, logs), `net` lists the API calls the page made with method, status and duration, and `eval` runs a script in the page and answers its value.
- Popups and extra tabs: `tabs` lists them, any page tool takes `tab`, `close_tab` dismisses one of yours. `context` gives an isolated cookie jar.
- Credentials: `type` (or `act`) fills a password or a one-time code like any other field when you have one to enter. cu never echoes it back; do not repeat it in your answers. `login_url` is for when the person should type their own.
- A human-verification page pauses actions on its tab: `handoff` shows the state, `handoff` with `wait` parks until the person is done.";

/// One daemon request a tool call turns into.
#[derive(Clone, Debug, PartialEq)]
pub struct Call {
    pub method: &'static str,
    /// The route with its query string.
    pub path: String,
    pub body: Option<String>,
    /// A page command with neither `tab` nor `context`: the daemon works in
    /// this session's own tab, so the host names the session in a header.
    pub session: bool,
    /// Ask the daemon for a fresh tab for this session (`new_tab`).
    pub fresh: bool,
    /// A read the daemon parks (a hand-off `wait`, up to its ceiling): it
    /// still names the session, so the daemon resolves the same tab, but it
    /// does not take a turn in the session's queue, where it would hold up
    /// every later call on the page long after the client gave up on it.
    pub parked: bool,
}

impl Call {
    fn plain(method: &'static str, path: impl Into<String>, body: Option<&str>) -> Call {
        Call {
            method,
            path: path.into(),
            body: body.map(str::to_string),
            session: false,
            fresh: false,
            parked: false,
        }
    }
}

/// What the server needs from the `cu` binary: the daemon, reached the way the
/// CLI reaches it (and started the way the CLI starts it), and the address of
/// the login form.
pub trait Host: Send + Sync {
    /// One daemon request: the reply's head and body on a 2xx, the reply's
    /// body (or the transport error) otherwise.
    fn request(&self, call: &Call) -> Result<(String, String), String>;
    /// Where a person enters credentials.
    fn login_url(&self) -> String;
}

/// Serve MCP on `input`/`output` until the client closes `input`.
///
/// Calls on this session's own page run one at a time, in the order they
/// arrived, on a worker of their own: they act on one page, and two of them
/// racing would open two tabs, or read the page before the navigation sent
/// ahead of them. Calls that name a `tab` or a `context`, and those that touch
/// no page, run on threads of their own, so a hand-off `wait` in one tab does
/// not hold up a snapshot in another. When `input` ends, the calls still
/// running are answered before the session's tabs are closed.
pub fn serve<R, W>(input: R, output: W, host: Arc<dyn Host>) -> Result<(), String>
where
    R: BufRead,
    W: Write + Send + 'static,
{
    let (page, queue) = mpsc::channel::<Job>();
    thread::spawn(move || {
        for job in queue {
            job();
        }
    });
    let server = Arc::new(Server {
        host,
        out: Mutex::new(Box::new(output)),
        page,
        opened: Mutex::new(Vec::new()),
        pinned: Mutex::new(None),
        running: Mutex::new(0),
        settled: Condvar::new(),
    });
    for line in input.lines() {
        match line {
            Ok(line) => server.handle(&line),
            Err(e) => {
                eprintln!("cu mcp: reading stdin: {e}");
                break;
            }
        }
    }
    let mut running = lock(&server.running);
    while *running > 0 {
        running = server
            .settled
            .wait(running)
            .unwrap_or_else(|e| e.into_inner());
    }
    drop(running);
    server.close_opened();
    Ok(())
}

/// A tool call, ready to run.
type Job = Box<dyn FnOnce() + Send>;

struct Server {
    host: Arc<dyn Host>,
    out: Mutex<Box<dyn Write + Send>>,
    /// The worker that runs the calls on this session's own page, in order.
    page: mpsc::Sender<Job>,
    /// The tabs the daemon opened for this session, closed when it ends.
    opened: Mutex<Vec<String>>,
    /// The tab this session works in, once the daemon named it. Later calls
    /// name it themselves (`?tab=`) instead of leaning on the daemon's lease,
    /// which is keyed on this process's pid as the daemon's `/proc` sees it:
    /// from another pid namespace (a container that shares the host's network
    /// but not its pids) that pid is a different process or none, and every
    /// call landed in a fresh tab -- `navigate`, then `snapshot` of a blank one.
    pinned: Mutex<Option<String>>,
    /// Tool calls not answered yet, and the signal that one was.
    running: Mutex<usize>,
    settled: Condvar,
}

/// One tool call not answered yet, counted until it is dropped (a panicking
/// call included, so the end of the session never waits for it forever).
struct Running<'a>(&'a Server);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        *lock(&self.0.running) -= 1;
        self.0.settled.notify_all();
    }
}

/// A lock whose holder panicked is still a usable lock here: the data behind
/// it is a writer, a counter or a list of tab ids, never half-updated state.
fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Server {
    fn handle(self: &Arc<Self>, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let message = match Json::parse(line) {
            Ok(message) => message,
            Err(e) => {
                return self.send(&error(
                    &Json::Null,
                    PARSE_ERROR,
                    &format!("parse error: {e}"),
                ));
            }
        };
        if !matches!(message, Json::Object(_)) {
            return self.send(&error(
                &Json::Null,
                INVALID_REQUEST,
                "expected one JSON-RPC object per line (batches are not supported)",
            ));
        }
        let Some(method) = message.get("method").and_then(Json::as_str) else {
            // A response to a request: this server never sends any.
            return;
        };
        // Without an id it is a notification (`notifications/initialized`,
        // `notifications/cancelled`, ...): nothing to answer.
        let Some(id) = message.get("id").cloned() else {
            return;
        };
        let params = message.get("params").cloned().unwrap_or(Json::Null);
        match method {
            "initialize" => self.send(&reply(&id, &initialize(&params))),
            "ping" => self.send(&reply(&id, "{}")),
            "tools/list" => match tools_list() {
                Ok(tools) => self.send(&reply(&id, &tools)),
                Err(e) => self.send(&error(&id, INTERNAL_ERROR, &e)),
            },
            "tools/call" => self.dispatch(id, &params),
            _ => self.send(&error(
                &id,
                METHOD_NOT_FOUND,
                &format!("method not found: {method}"),
            )),
        }
    }

    /// One message, one line. Valid JSON holds no raw line break (string
    /// contents are escaped), so the line is the message.
    fn send(&self, message: &str) {
        let mut out = lock(&self.out);
        let written = out
            .write_all(message.as_bytes())
            .and_then(|_| out.write_all(b"\n"))
            .and_then(|_| out.flush());
        if let Err(e) = written {
            eprintln!("cu mcp: writing stdout: {e}");
        }
    }

    /// `tools/call`: checked and planned here, in arrival order, then run on
    /// the page worker or on a thread of its own. A call that names no known
    /// tool is a protocol error; a tool that fails answers `isError` with the
    /// reason, so the model can read it and correct the call.
    fn dispatch(self: &Arc<Self>, id: Json, params: &Json) {
        let failed = |reason: String| reply(&id, &tool_result(&[Content::Text(reason)], true));
        let Some(name) = params.get("name").and_then(Json::as_str) else {
            return self.send(&error(
                &id,
                INVALID_PARAMS,
                "tools/call needs the tool's name",
            ));
        };
        if !TOOLS.iter().any(|tool| tool.name == name) {
            return self.send(&error(
                &id,
                INVALID_PARAMS,
                &format!("unknown tool: {name}"),
            ));
        }
        let args = match params.get("arguments") {
            None | Some(Json::Null) => Json::Object(Vec::new()),
            Some(object @ Json::Object(_)) => object.clone(),
            Some(_) => return self.send(&failed("`arguments` must be an object".into())),
        };
        // `login_url` is the one tool that asks the daemon nothing.
        let call = match name {
            "login_url" => None,
            _ => match plan(name, &Args(&args)) {
                Ok(call) => Some(call),
                Err(e) => return self.send(&failed(e)),
            },
        };
        let on_page = call
            .as_ref()
            .is_some_and(|call| call.session && !call.parked);
        let name = name.to_string();
        *lock(&self.running) += 1;
        let server = Arc::clone(self);
        let job: Job = Box::new(move || {
            let _answered = Running(&server);
            let result = match server.run(&name, &Args(&args), call.as_ref()) {
                Ok(content) => tool_result(&content, false),
                Err(e) => tool_result(&[Content::Text(e)], true),
            };
            server.send(&reply(&id, &result));
        });
        if !on_page {
            thread::spawn(job);
        } else if let Err(mpsc::SendError(job)) = self.page.send(job) {
            // The page worker is gone (it never stops on its own): run the
            // call here rather than drop it.
            job();
        }
    }

    fn run(&self, name: &str, args: &Args, call: Option<&Call>) -> Result<Vec<Content>, String> {
        let Some(call) = call else {
            return Ok(vec![Content::Text(format!(
                "Send the person this link to sign in: {}\nThey type their credentials into that local form and the daemon enters them into the browser. Navigate to the site's sign-in page first. (When you already have the credentials, `type` fills them directly.)",
                self.host.login_url()
            ))]);
        };
        let (head, body) = self.in_session(call).map_err(|e| e.trim().to_string())?;
        let mut content = match name {
            "screenshot" => shot_content(&body, args)?,
            "text" => vec![Content::Text(readable_text(&body))],
            "navigate" => vec![Content::Text(readable_navigate(&body))],
            "eval" => vec![Content::Text(readable_eval(&body)?)],
            "wait" => vec![Content::Text(readable_wait(&body))],
            "tabs" if !matches!(args.flag("gc"), Ok(Some(true))) => {
                // This session's tabs, as this process knows them: the page
                // the daemon gave it and the ones it asked for.
                let mut mine = lock(&self.opened).clone();
                mine.extend(lock(&self.pinned).clone());
                vec![Content::Text(tabs_with_owner(&body, &mine))]
            }
            _ => vec![Content::Text(readable(&body))],
        };
        if name == "close_tab"
            && let Some(id) = args.str("id")
        {
            lock(&self.opened).retain(|open| open != id);
            let mut pinned = lock(&self.pinned);
            if pinned.as_deref() == Some(id) {
                *pinned = None;
            }
        }
        // The daemon names the tab only when it resolved the session itself:
        // the first page call, a `new_tab`, or the fallback after a lost tab.
        if call.session
            && let Some(tab) = header(&head, "x-cu-tab")
        {
            *lock(&self.pinned) = Some(tab.to_string());
            if header(&head, "x-cu-tab-new").is_some() {
                lock(&self.opened).push(tab.to_string());
                content.push(Content::Text(format!(
                    "cu: this session works in a fresh tab ({tab}); page tools without `tab` use it, and it is closed when this MCP session ends. If other agents share this MCP connection, pass \"tab\":\"{tab}\" on every call to stay on your page."
                )));
            }
        }
        Ok(content)
    }

    /// One daemon request; a call on this session's page goes to the pinned
    /// tab when there is one. A pinned tab that is gone (closed by hand,
    /// collected, crashed) is forgotten and the call goes to the session
    /// instead, where the daemon opens a fresh one.
    fn in_session(&self, call: &Call) -> Result<(String, String), String> {
        let pinned = match call.session && !call.fresh {
            true => lock(&self.pinned).clone(),
            false => None,
        };
        let Some(tab) = pinned else {
            return self.host.request(call);
        };
        let separator = if call.path.contains('?') { '&' } else { '?' };
        let named = Call {
            path: format!("{}{separator}tab={}", call.path, url_encode(&tab)),
            session: false,
            ..call.clone()
        };
        match self.host.request(&named) {
            Err(e) if e.contains("no such tab") => {
                let mut pinned = lock(&self.pinned);
                if pinned.as_deref() == Some(tab.as_str()) {
                    *pinned = None;
                }
                drop(pinned);
                lock(&self.opened).retain(|open| *open != tab);
                self.host.request(call)
            }
            other => other,
        }
    }

    /// Close the tabs this session opened: the connection is over and nobody
    /// else can reach them by session. A killed process never gets here; the
    /// daemon collects its tabs once they have been idle long enough.
    fn close_opened(&self) {
        let tabs = std::mem::take(&mut *lock(&self.opened));
        for id in tabs {
            let _ = self
                .host
                .request(&Call::plain("DELETE", format!("/v1/tabs/{id}"), Some("{}")));
        }
    }
}

/// `initialize`: the protocol version, what this server offers and how to use it.
fn initialize(params: &Json) -> String {
    let asked = params.get("protocolVersion").and_then(Json::as_str);
    let version = asked
        .filter(|v| PROTOCOL_VERSIONS.contains(v))
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    format!(
        "{{\"protocolVersion\":{},\"capabilities\":{{\"tools\":{{\"listChanged\":false}}}},\"serverInfo\":{{\"name\":\"cu\",\"title\":\"cu browser\",\"version\":{}}},\"instructions\":{}}}",
        json_string(version),
        json_string(env!("CARGO_PKG_VERSION")),
        json_string(INSTRUCTIONS)
    )
}

fn reply(id: &Json, result: &str) -> String {
    format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{},\"result\":{result}}}",
        id.to_json()
    )
}

fn error(id: &Json, code: i32, message: &str) -> String {
    format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":{},\"error\":{{\"code\":{code},\"message\":{}}}}}",
        id.to_json(),
        json_string(message)
    )
}

/// One block of a tool's answer.
enum Content {
    Text(String),
    Image { data: String, mime: &'static str },
}

fn tool_result(content: &[Content], is_error: bool) -> String {
    let blocks: Vec<String> = content
        .iter()
        .map(|block| match block {
            Content::Text(text) => {
                format!("{{\"type\":\"text\",\"text\":{}}}", json_string(text))
            }
            Content::Image { data, mime } => format!(
                "{{\"type\":\"image\",\"data\":{},\"mimeType\":\"{mime}\"}}",
                json_string(data)
            ),
        })
        .collect();
    format!(
        "{{\"content\":[{}],\"isError\":{is_error}}}",
        blocks.join(",")
    )
}

/// How a page tool picks its page.
#[derive(Clone, Copy, PartialEq)]
enum Target {
    /// Not a page command.
    None,
    /// `tab` or `context`, else this session's page.
    Page,
    /// The same, plus `new_tab`.
    PageOrNew,
}

/// One tool: what the model reads in `tools/list`.
struct Tool {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    /// The members of the input schema's `properties` (the page-targeting
    /// ones are added from `target`).
    properties: &'static str,
    required: &'static [&'static str],
    target: Target,
    read_only: bool,
    destructive: bool,
    idempotent: bool,
    open_world: bool,
}

const TAB_PROPERTY: &str = r#""tab":{"type":"string","description":"Work in this tab id (from `tabs`, e.g. a popup a click opened) instead of this session's page."}"#;
const CONTEXT_PROPERTY: &str = r#""context":{"type":"string","description":"Work in this isolated browser context (its own cookie jar), created on first use, instead of this session's page."}"#;
const NEW_TAB_PROPERTY: &str = r#""new_tab":{"type":"boolean","description":"Open a fresh page for this session instead of reusing the one it has."}"#;

const TOOLS: &[Tool] = &[
    Tool {
        name: "status",
        title: "Daemon status",
        description: "Whether the cu daemon and its browser are up, and what they are: cu's version, the browser's engine (slimium, chromium) and product, whether it is headless, and how idle tabs are kept.",
        properties: "",
        required: &[],
        target: Target::None,
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    },
    Tool {
        name: "navigate",
        title: "Navigate",
        description: "Open a URL, wait up to ~3 s for the page to settle, and answer its HTTP status and its snapshot (the page, one line per element with refs). `\"settled\":false` means it was still loading: `wait` for what you expect. `\"console\"` lists the errors and failed requests of the load. A session saved in the vault for the domain is injected first unless `inject` is false. A navigation that cannot happen is an error, not silence.",
        properties: r#""url":{"type":"string","description":"Absolute URL to open."},"snapshot":{"type":"boolean","description":"Answer the page's snapshot too (default true)."},"inject":{"type":"boolean","description":"Inject a vault-saved session for the domain (default true)."}"#,
        required: &["url"],
        target: Target::PageOrNew,
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: true,
    },
    Tool {
        name: "snapshot",
        title: "Page snapshot",
        description: "The page in a few hundred bytes: one line per element, interactive ones with a `ref` (e3) that `click`, `type`, `act`, `inspect` and `mark` take. Lines under `- frame:` are inside an iframe; their refs work like any other. Read this rather than a screenshot.",
        properties: "",
        required: &[],
        target: Target::Page,
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    },
    Tool {
        name: "text",
        title: "Page text",
        description: "The page's visible words (prose, messages, API responses), iframes and open shadow roots included, capped at 16 000 characters. Use it when the answer is words rather than something to act on.",
        properties: "",
        required: &[],
        target: Target::Page,
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    },
    Tool {
        name: "click",
        title: "Click",
        description: "Click the element with this snapshot ref. Answers the outcome: `navigated`, a `download` it started, a `popup` it opened (see `tabs`); `snapshot: true` adds the resulting page.",
        properties: r#""ref":{"type":"string","description":"Snapshot ref, e.g. e3."},"snapshot":{"type":"boolean","description":"Also answer the resulting snapshot (default false)."}"#,
        required: &["ref"],
        target: Target::Page,
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    },
    Tool {
        name: "type",
        title: "Type",
        description: "Replace the value of the field with this snapshot ref with `text`; `submit` presses Enter afterwards. Answers like `click`. Fills password and one-time-code fields too; the value is never echoed back.",
        properties: r#""ref":{"type":"string","description":"Snapshot ref of the field, e.g. e2."},"text":{"type":"string","description":"What to type."},"submit":{"type":"boolean","description":"Press Enter after typing (default false)."},"snapshot":{"type":"boolean","description":"Also answer the resulting snapshot (default false)."}"#,
        required: &["ref", "text"],
        target: Target::Page,
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    },
    Tool {
        name: "act",
        title: "Batch of actions",
        description: "Run several steps on one connection and get the resulting page back, e.g. [{\"do\":\"type\",\"ref\":\"e2\",\"text\":\"Ada\"},{\"do\":\"click\",\"ref\":\"e5\"}]. Steps: click (ref); type or fill (ref, text, clear default true, submit); press (key: Enter, Tab, Escape, arrows...); select (ref, value or label); navigate (url); scroll (dy/dx px or to: top|bottom, optional ref); tap, longpress, swipe, pinch (ref or x and y; dx, dy, scale, ms); emulate (mode: mobile|tablet|desktop|custom, width, height, optional orientation: portrait|landscape and scale: device pixel ratio; mobile is a 390x844 portrait phone at 3x with touch and an Android Chrome User-Agent, held through reloads until desktop; a click on an emulated tab is a touch tap); wait (text, selector or url to wait for, optional gone: true to wait for it to go away and timeout in seconds, default 10; or ms for a plain pause): use it after an action whose result arrives later, instead of pausing; upload (files, relative to the server's working directory; optional ref). `\"ok\":false` names the step that failed and why; a stale ref means take a new snapshot. `\"console\"` in the reply lists the errors, uncaught exceptions and failed requests since the last reply for this tab.",
        properties: r#""actions":{"type":"array","items":{"type":"object"},"description":"The steps, in order. Each is an object with \"do\" and that step's fields."},"snapshot":{"type":"boolean","description":"End with a fresh snapshot (default true)."}"#,
        required: &["actions"],
        target: Target::Page,
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    },
    Tool {
        name: "viewport",
        title: "Set the viewport",
        description: "Give this tab a viewport it keeps through every later command (navigate, click, type, act, screenshot, reloads) until `off: true`: e.g. width 375, height 812 for a phone. `mobile` true (the default below 820 px wide) is a whole phone: touch, a mobile User-Agent, clicks become taps; false is a narrow desktop window with the mouse and the browser's own User-Agent. `dpr` is the device pixel ratio. Popups this tab opens get the same viewport. Answers what is in force.",
        properties: r#""width":{"type":"number","description":"CSS pixels."},"height":{"type":"number","description":"CSS pixels."},"mobile":{"type":"boolean","description":"A phone (touch, mobile User-Agent) or a desktop window; default by width."},"dpr":{"type":"number","description":"Device pixel ratio (default 3 for a phone, 1 for a desktop window)."},"orientation":{"type":"string","enum":["portrait","landscape"]},"off":{"type":"boolean","description":"Back to the browser's own window."}"#,
        required: &[],
        target: Target::Page,
        read_only: false,
        destructive: false,
        idempotent: true,
        open_world: false,
    },
    Tool {
        name: "wait",
        title: "Wait for the page",
        description: "Wait until the page shows a text, has an element matching a selector, or is at an address (or, with `gone`, until it no longer does), then answer the snapshot. Returns the moment it is true and fails naming what never came. Use it after an action whose result arrives later, instead of pausing a guessed number of seconds. Give exactly one of `text`, `selector`, `url`; `ms` alone is a plain pause.",
        properties: r#""text":{"type":"string","description":"Visible text to wait for."},"selector":{"type":"string","description":"CSS selector of an element to wait for (present and with a size)."},"url":{"type":"string","description":"Part of the address to wait for."},"gone":{"type":"boolean","description":"Wait for it to go away instead (a spinner, a toast)."},"timeout":{"type":"number","description":"Seconds to wait at most (default 10, at most 60; keep it under the client's tool timeout)."},"ms":{"type":"number","description":"A plain pause in milliseconds, when nothing can be waited for."},"snapshot":{"type":"boolean","description":"Answer the resulting snapshot (default true)."}"#,
        required: &[],
        target: Target::Page,
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    },
    Tool {
        name: "eval",
        title: "Run a script in the page",
        description: "Evaluate JavaScript in the page, as the DevTools console would, and answer its value: a string as it is, anything else as JSON; a promise is awaited. For what no other tool reads: a computed style, a count, storage, a call to the page's own API. A script that throws is an error with its message.",
        properties: r#""js":{"type":"string","description":"The expression or script, e.g. document.querySelectorAll('tr').length or (async () => (await fetch('/api/me')).status)()."}"#,
        required: &["js"],
        target: Target::Page,
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: false,
    },
    Tool {
        name: "screenshot",
        title: "Screenshot",
        description: "Capture the page as an image (JPEG, or PNG with format png). width/height/scale emulate a viewport for the capture (restored afterwards); ref or selector clip one element (with padding px); annotate labels snapshot refs on the image (\"all\" or \"e1,e4\"); marks boxes the QA marks numbered like the report. `path` also saves it to a file; `inline: false` then skips returning the image.",
        properties: r#""format":{"type":"string","enum":["jpeg","png"],"description":"Image format (default jpeg; a path ending in .png picks png)."},"quality":{"type":"number","description":"JPEG quality, 1-100."},"width":{"type":"number","description":"Viewport width in CSS px for this capture."},"height":{"type":"number","description":"Viewport height in CSS px for this capture."},"scale":{"type":"number","description":"Device scale factor, e.g. 2 for a sharp image."},"ref":{"type":"string","description":"Clip to the element with this snapshot ref."},"selector":{"type":"string","description":"Clip to the element this CSS selector finds."},"padding":{"type":"number","description":"Px of context around a clipped element."},"annotate":{"type":"string","description":"Snapshot refs to label on the image: \"all\" or a comma list such as \"e1,e4\"."},"marks":{"type":"boolean","description":"Box this tab's QA marks, numbered like the `marks` report."},"path":{"type":"string","description":"Also save the image to this file (relative to the server's working directory)."},"inline":{"type":"boolean","description":"Return the image in the result (default true; false needs path)."}"#,
        required: &[],
        target: Target::Page,
        read_only: false,
        destructive: false,
        idempotent: true,
        open_world: false,
    },
    Tool {
        name: "tabs",
        title: "List tabs",
        description: "Every open tab: id, url, title, opener and `yours` (whether this session opened it). Pass an id as `tab` to any page tool, e.g. to work in a popup a click opened. Tabs that are not yours belong to another agent or to the browser: do not navigate or close them. With `gc: true` the daemon collects now instead: tabs of exited sessions and of sessions idle past its TTL, unheld idle tabs, then the oldest down to its cap; a live session's tab is never closed.",
        properties: r#""gc":{"type":"boolean","description":"Collect stale tabs now and answer what was closed and what is open (counts, live sessions, frozen tabs)."}"#,
        required: &[],
        target: Target::None,
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    },
    Tool {
        name: "close_tab",
        title: "Close a tab",
        description: "Close a tab by id: a popup, or a page this session is done with. The browser's last tab is refused.",
        properties: r#""id":{"type":"string","description":"Tab id from `tabs`."},"tab":{"type":"string","description":"Same as `id` (the name page tools use)."}"#,
        required: &[],
        target: Target::None,
        read_only: false,
        destructive: true,
        idempotent: true,
        open_world: false,
    },
    Tool {
        name: "close_context",
        title: "Close a context",
        description: "Close an isolated browser context a page tool opened with `context`, its tabs and its cookie jar with it. Save its logins first with `session_save` if they are needed later.",
        properties: r#""name":{"type":"string","description":"Context name."}"#,
        required: &["name"],
        target: Target::None,
        read_only: false,
        destructive: true,
        idempotent: true,
        open_world: false,
    },
    Tool {
        name: "console",
        title: "Page console",
        description: "What the page wrote to its console, plus uncaught exceptions, CSP violations and network failures, as text lines (or JSON).",
        properties: r#""level":{"type":"string","description":"debug, log, info, trace, warn, error, exception, csp, network or dialog (the JavaScript dialogs cu answered); a comma list; LEVEL+ for that level and above (warn+); or all (default)."},"grep":{"type":"string","description":"Only entries containing this text."},"limit":{"type":"number","description":"At most this many entries (default 200)."},"since":{"type":"number","description":"Only entries after this sequence number."},"clear":{"type":"boolean","description":"Empty the buffer after reading."},"json":{"type":"boolean","description":"Answer JSON instead of text lines."}"#,
        required: &[],
        target: Target::Page,
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: false,
    },
    Tool {
        name: "net",
        title: "Page requests",
        description: "The fetch and XHR requests the page made, newest last: method, address, status and duration, as text lines (or JSON). What a network tab shows of the page's API calls.",
        properties: r#""grep":{"type":"string","description":"Only requests whose method and address contain this text."},"failed":{"type":"boolean","description":"Only requests that did not answer or answered 4xx/5xx."},"limit":{"type":"number","description":"At most this many requests (default 200)."},"since":{"type":"number","description":"Only requests after this sequence number."},"json":{"type":"boolean","description":"Answer JSON instead of text lines."}"#,
        required: &[],
        target: Target::Page,
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    },
    Tool {
        name: "inspect",
        title: "Inspect an element",
        description: "How to find an element again and what renders it: a unique selector (`a >>> b` steps into a shadow root), test id, landmarks, box and key styles, and on a development build the component and its source file.",
        properties: r#""ref":{"type":"string","description":"Snapshot ref, e.g. e3."},"selector":{"type":"string","description":"CSS selector, instead of a ref."}"#,
        required: &[],
        target: Target::Page,
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    },
    Tool {
        name: "mark",
        title: "Mark a QA finding",
        description: "Pin a QA note to an element instead of describing it in prose. `marks` collects them into a report a developer can act on. Field values are never recorded.",
        properties: r#""ref":{"type":"string","description":"Snapshot ref, e.g. e7."},"selector":{"type":"string","description":"CSS selector, instead of a ref."},"note":{"type":"string","description":"What is wrong."},"severity":{"type":"string","enum":["blocker","major","minor","nit"],"description":"How bad it is."}"#,
        required: &["note"],
        target: Target::Page,
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: false,
    },
    Tool {
        name: "marks",
        title: "QA marks report",
        description: "The QA marks of the page: JSON, or the Markdown report (format md) with per mark the note, a unique selector, test id, landmarks, box, styles and, on a dev build, the component and source file. `clear` removes them.",
        properties: r#""format":{"type":"string","enum":["json","md"],"description":"json (default) or md for the report."},"clear":{"type":"boolean","description":"Remove every mark of the page instead of reading them."}"#,
        required: &[],
        target: Target::Page,
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: false,
    },
    Tool {
        name: "upload",
        title: "Upload files",
        description: "Put files into a file input. `ref` is the input or the control that opens the picker (file inputs are usually hidden and have no ref); `selector` names it by CSS instead, for pages with several hidden inputs; without either, the page's only file input. Paths are resolved against the server's working directory.",
        properties: r#""files":{"type":"array","items":{"type":"string"},"description":"Paths of the files to upload."},"ref":{"type":"string","description":"The file input, or the button that opens the picker."},"selector":{"type":"string","description":"CSS selector of the file input (or its control), instead of a ref."}"#,
        required: &["files"],
        target: Target::Page,
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    },
    Tool {
        name: "inject",
        title: "Registered page scripts",
        description: "Scripts the daemon keeps injected into every tab whose URL matches a glob, across reloads, new tabs and browser restarts. add (name, match, js, optional retry_ms to re-run until the result starts with ok/started/already, keep_open URL to open when no tab matches), list (with each tab's last result), rm, run (evaluate now on the matching tabs).",
        properties: r#""action":{"type":"string","enum":["add","list","rm","run"]},"name":{"type":"string"},"match":{"type":"string","description":"URL glob, * and ?."},"js":{"type":"string","description":"The script; its value is the result."},"retry_ms":{"type":"number"},"keep_open":{"type":"string","description":"URL to open in a background tab when nothing matches (once a minute at most)."}"#,
        required: &["action"],
        target: Target::None,
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: false,
    },
    Tool {
        name: "grant",
        title: "Persistent permission grants",
        description: "Browser permissions the daemon keeps granted to an origin, re-applied when the browser restarts. add (name, origin, permissions), list (with the last error), rm.",
        properties: r#""action":{"type":"string","enum":["add","list","rm"]},"name":{"type":"string"},"origin":{"type":"string"},"permissions":{"type":"array","items":{"type":"string"},"description":"CDP PermissionType names, e.g. localNetworkAccess, clipboardReadWrite."}"#,
        required: &["action"],
        target: Target::None,
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: false,
    },
    Tool {
        name: "downloads",
        title: "Downloads",
        description: "Files the browser finished downloading, newest first, with their paths. The click that started a download already named it.",
        properties: "",
        required: &[],
        target: Target::None,
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    },
    Tool {
        name: "dialog",
        title: "JavaScript dialogs",
        description: "JavaScript dialogs (alert, confirm, prompt, the \"Leave site?\" of beforeunload) on the page. cu answers each one by policy the moment it opens -- beforeunload and alert accepted, confirm and prompt dismissed by default -- and logs it; an action's reply lists the dialogs it caused. With policy manual a dialog stays open and page tools on its tab fail at once naming it, until you answer it here. No arguments: the dialog waiting (if any), the policy and the log. `answer`: accept or dismiss the waiting dialog (`text` answers a prompt). `policy`: this tab's own, e.g. \"confirm=manual\" or \"all=accept\"; \"default\" goes back to the daemon's.",
        properties: r#""answer":{"type":"string","enum":["accept","dismiss"],"description":"Answer the dialog waiting on the tab."},"text":{"type":"string","description":"The text to answer a prompt with (with answer accept)."},"policy":{"type":"string","description":"KIND=ANSWER list for this tab: KIND alert, confirm, prompt, beforeunload or all; ANSWER accept, dismiss or manual; or default."}"#,
        required: &[],
        target: Target::Page,
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: false,
    },
    Tool {
        name: "handoff",
        title: "Human hand-off",
        description: "The human-verification state of the page: whether a person is needed, for how long, and the passes so far. `wait` parks until the person is done or the seconds run out (keep it under the client's tool timeout, 60 s in pi by default); `release` gives the tab back to automation once they finished.",
        properties: r#""wait":{"type":"number","description":"Seconds to wait for the person to finish."},"release":{"type":"boolean","description":"Release the pause on the tab instead of reading the state."}"#,
        required: &[],
        target: Target::Page,
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: false,
    },
    Tool {
        name: "session_save",
        title: "Save the session",
        description: "Save the browser's logins (the persistent profile, or a context's cookie jar) under a name, encrypted, to restore later with `session_load`.",
        properties: r#""name":{"type":"string","description":"Session name: letters, digits, - and _."},"context":{"type":"string","description":"Save this context's cookie jar instead of the persistent profile."}"#,
        required: &["name"],
        target: Target::None,
        read_only: false,
        destructive: false,
        idempotent: true,
        open_world: false,
    },
    Tool {
        name: "session_load",
        title: "Load a saved session",
        description: "Restore logins saved with `session_save` into the persistent profile, or live into a context.",
        properties: r#""name":{"type":"string","description":"Session name used when it was saved."},"context":{"type":"string","description":"Load into this context instead of the persistent profile."}"#,
        required: &["name"],
        target: Target::None,
        read_only: false,
        destructive: true,
        idempotent: true,
        open_world: false,
    },
    Tool {
        name: "login_url",
        title: "Login form link",
        description: "The link to the local login form, for the person to sign in: they type their credentials there and the daemon enters them into the browser. For when the person enters their own; with credentials in hand, `type` fills the field directly.",
        properties: "",
        required: &[],
        target: Target::None,
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    },
];

/// `tools/list`. Every schema goes through the parser and out again, so what
/// the client gets is checked JSON on one line, whatever the source looks like.
fn tools_list() -> Result<String, String> {
    let mut tools = Vec::new();
    for tool in TOOLS {
        let mut properties: Vec<&str> = Vec::new();
        if !tool.properties.is_empty() {
            properties.push(tool.properties);
        }
        if tool.target != Target::None {
            properties.push(TAB_PROPERTY);
            properties.push(CONTEXT_PROPERTY);
        }
        if tool.target == Target::PageOrNew {
            properties.push(NEW_TAB_PROPERTY);
        }
        let required: Vec<String> = tool.required.iter().map(|r| json_string(r)).collect();
        let raw = format!(
            "{{\"name\":{},\"title\":{},\"description\":{},\"inputSchema\":{{\"type\":\"object\",\"properties\":{{{}}},\"required\":[{}]}},\"annotations\":{{\"title\":{},\"readOnlyHint\":{},\"destructiveHint\":{},\"idempotentHint\":{},\"openWorldHint\":{}}}}}",
            json_string(tool.name),
            json_string(tool.title),
            json_string(tool.description),
            properties.join(","),
            required.join(","),
            json_string(tool.title),
            tool.read_only,
            tool.destructive,
            tool.idempotent,
            tool.open_world,
        );
        let checked = Json::parse(&raw).map_err(|e| format!("tool {}: {e}", tool.name))?;
        tools.push(checked.to_json());
    }
    Ok(format!("{{\"tools\":[{}]}}", tools.join(",")))
}

/// A tool's arguments.
struct Args<'a>(&'a Json);

impl<'a> Args<'a> {
    fn value(&self, key: &str) -> Option<&'a Json> {
        self.0.get(key).filter(|v| !matches!(v, Json::Null))
    }

    /// A non-blank string (a number counts, as written: a session named 1).
    fn str(&self, key: &str) -> Option<&'a str> {
        match self.value(key) {
            Some(Json::String(s)) if !s.trim().is_empty() => Some(s),
            Some(Json::Number(n)) => Some(n),
            _ => None,
        }
    }

    fn required(&self, key: &str) -> Result<&'a str, String> {
        self.str(key).ok_or_else(|| format!("`{key}` is required"))
    }

    /// A string that may be empty but must be there (the text to type).
    fn text(&self, key: &str) -> Result<&'a str, String> {
        match self.value(key) {
            Some(Json::String(s)) => Ok(s),
            Some(Json::Number(n)) => Ok(n),
            _ => Err(format!("`{key}` is required and must be a string")),
        }
    }

    fn flag(&self, key: &str) -> Result<Option<bool>, String> {
        match self.value(key) {
            None => Ok(None),
            Some(Json::Bool(b)) => Ok(Some(*b)),
            Some(Json::String(s)) if s == "true" => Ok(Some(true)),
            Some(Json::String(s)) if s == "false" => Ok(Some(false)),
            Some(_) => Err(format!("`{key}` must be true or false")),
        }
    }

    /// A number, as the text that goes into a query (a numeric string counts).
    fn number(&self, key: &str) -> Result<Option<&'a str>, String> {
        match self.value(key) {
            None => Ok(None),
            Some(Json::Number(n)) => Ok(Some(n)),
            Some(Json::String(s)) if s.trim().parse::<f64>().is_ok() => Ok(Some(s.trim())),
            Some(_) => Err(format!("`{key}` must be a number")),
        }
    }

    /// A snapshot ref, checked before it goes anywhere.
    fn reference(&self, key: &str) -> Result<Option<&'a str>, String> {
        match self.str(key) {
            Some(r) if crate::actions::valid_ref(r) => Ok(Some(r)),
            Some(r) => Err(format!("\"{r}\" is not a snapshot ref (e.g. e3)")),
            None => Ok(None),
        }
    }
}

/// A page command: in `tab`, in `context`, or (neither) in this session's page.
fn page(
    args: &Args,
    method: &'static str,
    route: &str,
    mut query: Vec<(&'static str, String)>,
    body: Option<String>,
) -> Result<Call, String> {
    let tab = args.str("tab");
    let context = args.str("context");
    let fresh = args.flag("new_tab")?.unwrap_or(false);
    if tab.is_some() && context.is_some() {
        return Err("give either `tab` or `context`, not both".into());
    }
    if fresh && (tab.is_some() || context.is_some()) {
        return Err(
            "`new_tab` opens a page of this session's own; leave out `tab` and `context`".into(),
        );
    }
    if let Some(tab) = tab {
        query.push(("tab", tab.to_string()));
    }
    if let Some(context) = context {
        query.push(("context", context.to_string()));
    }
    Ok(Call {
        method,
        path: with_query(route, &query),
        body,
        session: tab.is_none() && context.is_none(),
        fresh,
        parked: false,
    })
}

fn with_query(route: &str, query: &[(&str, String)]) -> String {
    if query.is_empty() {
        return route.to_string();
    }
    let pairs: Vec<String> = query
        .iter()
        .map(|(key, value)| format!("{key}={}", url_encode(value)))
        .collect();
    format!("{route}?{}", pairs.join("&"))
}

/// Percent-encode a query value (a CSS selector has `#`, `&`, spaces...).
fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The daemon request a tool call is.
fn plan(name: &str, args: &Args) -> Result<Call, String> {
    match name {
        "status" => Ok(Call::plain("GET", "/v1/status?detail=1", None)),
        "tabs" => match args.flag("gc")? {
            Some(true) => Ok(Call::plain("POST", "/v1/tabs/gc", Some("{}"))),
            _ => Ok(Call::plain("GET", "/v1/tabs", None)),
        },
        "viewport" => {
            let step = if args.flag("off")? == Some(true) {
                "{\"do\":\"emulate\",\"mode\":\"desktop\"}".to_string()
            } else {
                let width = args
                    .number("width")?
                    .ok_or("`width` is required (or `off: true`)")?;
                let height = args
                    .number("height")?
                    .ok_or("`height` is required (or `off: true`)")?;
                let mut step = format!(
                    "{{\"do\":\"emulate\",\"mode\":\"custom\",\"width\":{width},\"height\":{height}"
                );
                if let Some(mobile) = args.flag("mobile")? {
                    step.push_str(&format!(",\"mobile\":{mobile}"));
                }
                if let Some(dpr) = args.number("dpr")? {
                    step.push_str(&format!(",\"scale\":{dpr}"));
                }
                if let Some(orientation) = args.str("orientation") {
                    step.push_str(&format!(",\"orientation\":{}", json_string(orientation)));
                }
                step.push('}');
                step
            };
            page(
                args,
                "POST",
                "/v1/act",
                Vec::new(),
                Some(format!("{{\"actions\":[{step}],\"snapshot\":false}}")),
            )
        }
        "inject" => {
            let name = || {
                args.str("name")
                    .map(json_string)
                    .unwrap_or_else(|| "\"\"".into())
            };
            match args.required("action")? {
                "list" => Ok(Call::plain("GET", "/v1/inject", None)),
                "rm" => Ok(Call::plain(
                    "POST",
                    "/v1/inject/rm",
                    Some(&format!("{{\"name\":{}}}", name())),
                )),
                "run" => Ok(Call::plain(
                    "POST",
                    "/v1/inject/run",
                    Some(&format!("{{\"name\":{}}}", name())),
                )),
                "add" => {
                    let retry = args.number("retry_ms")?.unwrap_or("0");
                    let body = format!(
                        "{{\"name\":{},\"match\":{},\"js\":{},\"retry_ms\":{retry},\"keep_open\":{}}}",
                        name(),
                        json_string(args.required("match")?),
                        json_string(args.required("js")?),
                        json_string(args.str("keep_open").unwrap_or(""))
                    );
                    Ok(Call::plain("POST", "/v1/inject", Some(&body)))
                }
                other => Err(format!("action is add, list, rm or run, not {other}")),
            }
        }
        "grant" => {
            let name = || {
                args.str("name")
                    .map(json_string)
                    .unwrap_or_else(|| "\"\"".into())
            };
            match args.required("action")? {
                "list" => Ok(Call::plain("GET", "/v1/grant", None)),
                "rm" => Ok(Call::plain(
                    "POST",
                    "/v1/grant/rm",
                    Some(&format!("{{\"name\":{}}}", name())),
                )),
                "add" => {
                    let list: Vec<String> = match args.value("permissions") {
                        Some(Json::Array(items)) => items
                            .iter()
                            .filter_map(|i| match i {
                                Json::String(s) => Some(json_string(s)),
                                _ => None,
                            })
                            .collect(),
                        Some(Json::String(s)) => vec![json_string(s)],
                        _ => Vec::new(),
                    };
                    let permissions = format!("[{}]", list.join(","));
                    let body = format!(
                        "{{\"name\":{},\"origin\":{},\"permissions\":{permissions}}}",
                        name(),
                        json_string(args.required("origin")?)
                    );
                    Ok(Call::plain("POST", "/v1/grant", Some(&body)))
                }
                other => Err(format!("action is add, list or rm, not {other}")),
            }
        }
        "downloads" => Ok(Call::plain("GET", "/v1/downloads", None)),
        "close_tab" => {
            // Every page tool names a tab `tab`; accept it here too.
            let id = match args.required("id") {
                Ok(id) => id,
                Err(_) => args.required("tab").map_err(|_| "`id` (or `tab`) is required".to_string())?,
            };
            if !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Err(format!("\"{id}\" is not a tab id (see `tabs`)"));
            }
            Ok(Call::plain("DELETE", format!("/v1/tabs/{id}"), Some("{}")))
        }
        "close_context" => {
            let context = args.required("name")?;
            if !crate::server::valid_name(context) {
                return Err("a context name is letters, digits, - and _".into());
            }
            Ok(Call::plain(
                "DELETE",
                format!("/v1/contexts/{context}"),
                Some("{}"),
            ))
        }
        "session_save" | "session_load" => {
            let session = args.required("name")?;
            if !crate::server::valid_name(session) {
                return Err("a session name is letters, digits, - and _".into());
            }
            let mut path = format!("/v1/session/{session}");
            if name == "session_load" {
                path.push_str("/load");
            }
            if let Some(context) = args.str("context") {
                path = with_query(&path, &[("context", context.to_string())]);
            }
            Ok(Call::plain("POST", path, Some("{}")))
        }
        "navigate" => {
            let url = args.required("url")?;
            let inject = args.flag("inject")?.unwrap_or(true);
            // The page an agent navigates to is the page it reads next.
            let snapshot = args.flag("snapshot")?.unwrap_or(true);
            let body = format!(
                "{{\"url\":{},\"inject\":{inject},\"snapshot\":{snapshot}}}",
                json_string(url)
            );
            page(args, "POST", "/v1/navigate", Vec::new(), Some(body))
        }
        "snapshot" => page(args, "GET", "/v1/snapshot", Vec::new(), None),
        "text" => page(args, "GET", "/v1/text", Vec::new(), None),
        "click" => {
            let reference = args.reference("ref")?.ok_or("`ref` is required")?;
            let body = format!(
                "{{\"ref\":{}{}}}",
                json_string(reference),
                snapshot_flag(args)?
            );
            page(args, "POST", "/v1/click", Vec::new(), Some(body))
        }
        "type" => {
            let reference = args.reference("ref")?.ok_or("`ref` is required")?;
            let text = args.text("text")?;
            let submit = args.flag("submit")?.unwrap_or(false);
            let body = format!(
                "{{\"ref\":{},\"text\":{},\"submit\":{submit}{}}}",
                json_string(reference),
                json_string(text),
                snapshot_flag(args)?
            );
            page(args, "POST", "/v1/type", Vec::new(), Some(body))
        }
        "eval" => {
            let js = args.text("js")?;
            let body = format!(
                "{{\"actions\":[{{\"do\":\"eval\",\"js\":{}}}],\"snapshot\":false}}",
                json_string(js)
            );
            page(args, "POST", "/v1/act", Vec::new(), Some(body))
        }
        "wait" => {
            let mut step = String::from("{\"do\":\"wait\"");
            let mut conditions = 0;
            for key in ["text", "selector", "url"] {
                if let Some(value) = args.str(key) {
                    step.push_str(&format!(",\"{key}\":{}", json_string(value)));
                    conditions += 1;
                }
            }
            let pause = args.number("ms")?;
            match (conditions, pause) {
                (1, None) => {}
                (0, Some(ms)) => step.push_str(&format!(",\"ms\":{ms}")),
                (0, None) => {
                    return Err("`wait` needs one of `text`, `selector` or `url` (or `ms` for a plain pause)".into());
                }
                _ => {
                    return Err(
                        "`wait` takes exactly one of `text`, `selector`, `url` or `ms`".into(),
                    );
                }
            }
            if args.flag("gone")? == Some(true) {
                step.push_str(",\"gone\":true");
            }
            if let Some(seconds) = args.number("timeout")? {
                step.push_str(&format!(",\"timeout\":{seconds}"));
            }
            step.push('}');
            let snapshot = match args.flag("snapshot")? {
                Some(false) => ",\"snapshot\":false",
                _ => "",
            };
            let body = format!("{{\"actions\":[{step}]{snapshot}}}");
            page(args, "POST", "/v1/act", Vec::new(), Some(body))
        }
        "act" => {
            let actions = actions(args.value("actions"))?;
            let snapshot = match args.flag("snapshot")? {
                Some(false) => ",\"snapshot\":false",
                _ => "",
            };
            let body = format!("{{\"actions\":{actions}{snapshot}}}");
            page(args, "POST", "/v1/act", Vec::new(), Some(body))
        }
        "upload" => {
            let files = match args.value("files") {
                Some(Json::Array(items)) => items
                    .iter()
                    .map(|item| item.as_str().ok_or("`files` holds paths (strings)"))
                    .collect::<Result<Vec<_>, _>>()?,
                Some(Json::String(one)) => vec![one.as_str()],
                _ => return Err("`files` is required: a list of paths".into()),
            };
            if files.is_empty() {
                return Err("`files` is empty".into());
            }
            let files = files
                .iter()
                .map(|f| absolute_file(f).map(|p| json_string(&p)))
                .collect::<Result<Vec<_>, _>>()?;
            let reference = match (args.reference("ref")?, args.str("selector")) {
                (Some(r), _) => format!(",\"ref\":{}", json_string(r)),
                (None, Some(s)) => format!(",\"selector\":{}", json_string(s)),
                (None, None) => String::new(),
            };
            // Through a batch, which works in the session's page like every
            // other page command.
            let body = format!(
                "{{\"actions\":[{{\"do\":\"upload\"{reference},\"files\":[{}]}}],\"snapshot\":false}}",
                files.join(",")
            );
            page(args, "POST", "/v1/act", Vec::new(), Some(body))
        }
        "screenshot" => {
            let path = args.str("path");
            let png = match args.str("format") {
                Some("png") => true,
                Some("jpeg" | "jpg") => false,
                Some(other) => return Err(format!("format is jpeg or png, not {other}")),
                None => path.is_some_and(|p| p.to_ascii_lowercase().ends_with(".png")),
            };
            if args.flag("inline")? == Some(false) && path.is_none() {
                return Err("`inline: false` needs a `path` to save the image to".into());
            }
            let mut query = vec![("format", (if png { "png" } else { "jpeg" }).to_string())];
            for key in ["quality", "width", "height", "scale", "padding"] {
                if let Some(n) = args.number(key)? {
                    query.push((key, n.to_string()));
                }
            }
            let reference = args.reference("ref")?;
            let selector = args.str("selector");
            if reference.is_some() && selector.is_some() {
                return Err("give either `ref` or `selector`, not both".into());
            }
            if let Some(r) = reference {
                query.push(("ref", r.to_string()));
            }
            if let Some(css) = selector {
                query.push(("selector", css.to_string()));
            }
            let annotate = match args.value("annotate") {
                Some(Json::Array(items)) => {
                    let refs: Vec<&str> = items.iter().filter_map(Json::as_str).collect();
                    (!refs.is_empty()).then(|| refs.join(","))
                }
                _ => args.str("annotate").map(str::to_string),
            };
            if let Some(annotate) = annotate {
                query.push(("annotate", annotate));
            }
            if args.flag("marks")? == Some(true) {
                query.push(("marks", "1".into()));
            }
            page(args, "GET", "/v1/screenshot", query, None)
        }
        "console" => {
            let mut query = Vec::new();
            for key in ["level", "grep"] {
                if let Some(value) = args.str(key) {
                    query.push((key, value.to_string()));
                }
            }
            for key in ["limit", "since"] {
                if let Some(n) = args.number(key)? {
                    query.push((key, n.to_string()));
                }
            }
            if args.flag("clear")? == Some(true) {
                query.push(("clear", "1".into()));
            }
            if args.flag("json")? != Some(true) {
                query.push(("format", "text".into()));
            }
            page(args, "GET", "/v1/console", query, None)
        }
        "net" => {
            let mut query = Vec::new();
            if let Some(value) = args.str("grep") {
                query.push(("grep", value.to_string()));
            }
            for key in ["limit", "since"] {
                if let Some(n) = args.number(key)? {
                    query.push((key, n.to_string()));
                }
            }
            if args.flag("failed")? == Some(true) {
                query.push(("failed", "1".into()));
            }
            if args.flag("json")? != Some(true) {
                query.push(("format", "text".into()));
            }
            page(args, "GET", "/v1/net", query, None)
        }
        "inspect" => {
            let query = element(args)?;
            page(args, "GET", "/v1/inspect", vec![query], None)
        }
        "mark" => {
            let (key, value) = element(args)?;
            let note = args.required("note")?;
            let severity = match args.str("severity") {
                Some(s) => format!(",\"severity\":{}", json_string(s)),
                None => String::new(),
            };
            let body = format!(
                "{{\"{key}\":{},\"note\":{}{severity}}}",
                json_string(&value),
                json_string(note)
            );
            page(args, "POST", "/v1/marks", Vec::new(), Some(body))
        }
        "marks" => {
            if args.flag("clear")? == Some(true) {
                return page(args, "DELETE", "/v1/marks", Vec::new(), Some("{}".into()));
            }
            let query = match args.str("format") {
                Some("md") => vec![("format", "md".to_string())],
                Some("json") | None => Vec::new(),
                Some(other) => return Err(format!("format is json or md, not {other}")),
            };
            page(args, "GET", "/v1/marks", query, None)
        }
        "dialog" => match (args.str("answer"), args.str("policy")) {
            (Some(_), Some(_)) => Err("give either `answer` or `policy`, not both".into()),
            (Some(answer @ ("accept" | "dismiss")), None) => {
                let body = match args.str("text") {
                    Some(text) if answer == "accept" => {
                        format!("{{\"text\":{}}}", json_string(text))
                    }
                    _ => "{}".to_string(),
                };
                page(
                    args,
                    "POST",
                    &format!("/v1/dialog/{answer}"),
                    Vec::new(),
                    Some(body),
                )
            }
            (Some(other), None) => Err(format!("`answer` is accept or dismiss, not {other:?}")),
            (None, Some(spec)) => page(
                args,
                "POST",
                "/v1/dialog/policy",
                Vec::new(),
                Some(format!("{{\"policy\":{}}}", json_string(spec))),
            ),
            (None, None) => page(args, "GET", "/v1/dialog", Vec::new(), None),
        },
        "handoff" => {
            if args.flag("release")? == Some(true) {
                return page(
                    args,
                    "POST",
                    "/v1/challenge/release",
                    Vec::new(),
                    Some("{}".into()),
                );
            }
            match args.number("wait")? {
                Some(seconds) if seconds.parse::<f64>().is_ok_and(|s| s > 0.0) => {
                    let mut call = page(
                        args,
                        "GET",
                        "/v1/challenge",
                        vec![("wait", seconds.to_string())],
                        None,
                    )?;
                    call.parked = true;
                    Ok(call)
                }
                _ => page(args, "GET", "/v1/handoff", Vec::new(), None),
            }
        }
        other => Err(format!("unknown tool: {other}")),
    }
}

/// A file to upload, absolute and existing: the daemon reads it on this
/// machine, and resolves a relative path against its own working directory
/// rather than this server's.
fn absolute_file(path: &str) -> Result<String, String> {
    fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .map_err(|e| format!("{path}: {e}"))
}

/// `,"snapshot":true` when a single action asks for the resulting page (the
/// daemon leaves it out of a click or a type by default).
fn snapshot_flag(args: &Args) -> Result<&'static str, String> {
    Ok(match args.flag("snapshot")? {
        Some(true) => ",\"snapshot\":true",
        _ => "",
    })
}

/// `ref` or `selector` (exactly one), as the query pair the daemon takes.
fn element(args: &Args) -> Result<(&'static str, String), String> {
    match (args.reference("ref")?, args.str("selector")) {
        (Some(_), Some(_)) => Err("give either `ref` or `selector`, not both".into()),
        (Some(r), None) => Ok(("ref", r.to_string())),
        (None, Some(css)) => Ok(("selector", css.to_string())),
        (None, None) => Err("`ref` or `selector` is required".into()),
    }
}

/// The `actions` of `act` as the JSON array the daemon parses: a list of
/// objects, or that list as a JSON string (some models send it that way).
/// `"do"` goes first in every step, ahead of any text that might mention it.
fn actions(value: Option<&Json>) -> Result<String, String> {
    let parsed;
    let list = match value {
        Some(Json::Array(items)) => items,
        Some(Json::String(text)) => {
            parsed = Json::parse(text).map_err(|e| format!("`actions` is not JSON: {e}"))?;
            match &parsed {
                Json::Array(items) => items,
                _ => return Err("`actions` must be a list of steps".into()),
            }
        }
        _ => return Err("`actions` is required: a list of steps".into()),
    };
    if list.is_empty() {
        return Err("`actions` is empty".into());
    }
    let mut steps = Vec::new();
    for step in list {
        let Json::Object(members) = step else {
            return Err("every step is an object such as {\"do\":\"click\",\"ref\":\"e3\"}".into());
        };
        let upload = step.get("do").and_then(Json::as_str) == Some("upload");
        let mut ordered: Vec<(String, Json)> = members
            .iter()
            .filter(|(key, _)| key == "do")
            .cloned()
            .collect();
        for (key, value) in members.iter().filter(|(key, _)| key != "do") {
            // The daemon resolves a relative path against its own working
            // directory; the caller means this server's, as with `upload`.
            let value = match (upload, key.as_str(), value) {
                (true, "file", Json::String(path)) => Json::String(absolute_file(path)?),
                (true, "files", Json::Array(paths)) => Json::Array(
                    paths
                        .iter()
                        .map(|path| match path {
                            Json::String(path) => absolute_file(path).map(Json::String),
                            other => Ok(other.clone()),
                        })
                        .collect::<Result<_, _>>()?,
                ),
                _ => value.clone(),
            };
            ordered.push((key.clone(), value));
        }
        steps.push(Json::Object(ordered).to_json());
    }
    Ok(format!("[{}]", steps.join(",")))
}

/// A daemon reply as the model reads it best: a reply carrying a page
/// snapshot answers the rest of the reply on the first line and the snapshot
/// as plain lines below it, instead of one long JSON-escaped string.
fn readable(body: &str) -> String {
    let body = body.trim();
    let Ok(Json::Object(members)) = Json::parse(body) else {
        return body.to_string();
    };
    let Some(snapshot) = members
        .iter()
        .find(|(key, _)| key == "snapshot")
        .and_then(|(_, v)| v.as_str())
    else {
        return body.to_string();
    };
    let rest: Vec<(String, Json)> = members
        .iter()
        .filter(|(key, _)| key != "snapshot")
        .cloned()
        .collect();
    if rest.is_empty() {
        snapshot.trim_end().to_string()
    } else {
        format!("{}\n{}", Json::Object(rest).to_json(), snapshot.trim_end())
    }
}

/// The reply of `navigate` without what only cu needs: the DevTools ids, the
/// timings, a challenge assessment that says "ready" and a vault note that
/// says there is nothing saved. What is left is the status, whether the page
/// settled, what went wrong while it loaded, and the snapshot: about a fifth
/// of the characters, on every navigation of every session.
fn readable_navigate(body: &str) -> String {
    let Ok(Json::Object(members)) = Json::parse(body.trim()) else {
        return readable(body);
    };
    let kept: Vec<(String, Json)> = members
        .into_iter()
        .filter(|(key, value)| match key.as_str() {
            "result" | "settled_ms" | "queued_ms" => false,
            "challenge" => value.get("state").and_then(Json::as_str) != Some("ready"),
            "vault" => {
                value.get("session").and_then(Json::as_str) != Some("none")
                    || value.get("credentials").is_some_and(|c| c.to_json() != "0")
            }
            _ => true,
        })
        .collect();
    readable(&Json::Object(kept).to_json())
}

/// The reply of `eval` as the value itself; a script that threw is an error
/// (the caller marks the tool result as one). What the page got wrong while
/// the script ran follows on a line of its own.
fn readable_eval(body: &str) -> Result<String, String> {
    let reply = Json::parse(body.trim()).map_err(|_| body.trim().to_string())?;
    let first = match reply.get("results") {
        Some(Json::Array(results)) => results.first(),
        _ => None,
    };
    let failed = reply.get("ok") != Some(&Json::Bool(true));
    if failed {
        return Err(first
            .and_then(|r| r.get("error"))
            .or_else(|| reply.get("error"))
            .and_then(Json::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| body.trim().to_string()));
    }
    let mut out = first
        .and_then(|r| r.get("value"))
        .and_then(Json::as_str)
        .unwrap_or("undefined")
        .to_string();
    if let Some(console) = reply.get("console") {
        out.push_str(&format!("\n{{\"console\":{}}}", console.to_json()));
    }
    Ok(out)
}

/// The reply of a `wait` that was met, as what it says and the page: "there
/// after 420 ms", what went wrong meanwhile, the snapshot. One that was not
/// met stays as the daemon wrote it, with the step that failed and why.
fn readable_wait(body: &str) -> String {
    let Ok(Json::Object(members)) = Json::parse(body.trim()) else {
        return readable(body);
    };
    let field = |name: &str| members.iter().find(|(key, _)| key == name).map(|(_, v)| v);
    if field("ok") != Some(&Json::Bool(true)) {
        return readable(body);
    }
    let said = match field("results") {
        Some(Json::Array(results)) => results
            .first()
            .and_then(|r| r.get("value"))
            .and_then(Json::as_str),
        _ => None,
    };
    let mut out = said.unwrap_or("waited").to_string();
    if let Some(console) = field("console") {
        out.push_str(&format!("\n{{\"console\":{}}}", console.to_json()));
    }
    if let Some(snapshot) = field("snapshot").and_then(Json::as_str) {
        out.push('\n');
        out.push_str(snapshot.trim_end());
    }
    out
}

/// `GET /v1/tabs` with `yours` on each tab: whether this session opened it.
fn tabs_with_owner(body: &str, mine: &[String]) -> String {
    let Ok(Json::Object(mut members)) = Json::parse(body.trim()) else {
        return body.trim().to_string();
    };
    for (key, value) in members.iter_mut() {
        if key != "tabs" {
            continue;
        }
        if let Json::Array(tabs) = value {
            for tab in tabs.iter_mut() {
                let id = tab.get("id").and_then(Json::as_str).map(str::to_string);
                if let (Json::Object(fields), Some(id)) = (tab, id) {
                    fields.retain(|(name, _)| name != "yours");
                    fields.push(("yours".into(), Json::Bool(mine.contains(&id))));
                }
            }
        }
    }
    Json::Object(members).to_json()
}

/// `GET /v1/text` as the words themselves, with a note when they were cut.
fn readable_text(body: &str) -> String {
    let body = body.trim();
    let Ok(Json::Object(members)) = Json::parse(body) else {
        return body.to_string();
    };
    if members
        .iter()
        .any(|(key, _)| key != "text" && key != "truncated")
    {
        return body.to_string();
    }
    let Some(text) = members
        .iter()
        .find(|(key, _)| key == "text")
        .and_then(|(_, v)| v.as_str())
    else {
        return body.to_string();
    };
    let truncated = members
        .iter()
        .any(|(key, v)| key == "truncated" && *v == Json::Bool(true));
    if truncated {
        format!("{}\n[cut at the 16 000-character cap]", text.trim())
    } else {
        text.trim().to_string()
    }
}

/// The screenshot reply as an image block, and its size (and where it was
/// saved) as a line of text.
fn shot_content(body: &str, args: &Args) -> Result<Vec<Content>, String> {
    let reply =
        Json::parse(body.trim()).map_err(|_| "the daemon's screenshot reply is not JSON")?;
    let png = reply.get("format").and_then(Json::as_str) == Some("png");
    let field = if png { "png_base64" } else { "jpeg_base64" };
    let Some(data) = reply.get(field).and_then(Json::as_str) else {
        return Err(reply
            .get("error")
            .and_then(Json::as_str)
            .unwrap_or("the daemon returned no image")
            .to_string());
    };
    let Json::Object(members) = &reply else {
        return Err("the daemon's screenshot reply is not an object".into());
    };
    let mut meta: Vec<(String, Json)> = members
        .iter()
        .filter(|(key, _)| key != field)
        .cloned()
        .collect();
    if let Some(path) = args.str("path") {
        let bytes = crate::server::decode_base64(data)?;
        fs::write(path, bytes).map_err(|e| format!("{path}: {e}"))?;
        meta.push(("saved".into(), Json::String(absolute(Path::new(path)))));
    }
    let mut content = Vec::new();
    if args.flag("inline")? != Some(false) {
        content.push(Content::Image {
            data: data.to_string(),
            mime: if png { "image/png" } else { "image/jpeg" },
        });
    }
    content.push(Content::Text(Json::Object(meta).to_json()));
    Ok(content)
}

fn absolute(path: &Path) -> String {
    let full: PathBuf = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|dir| dir.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    full.to_string_lossy().into_owned()
}

/// A header of a reply head, by name.
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// A JSON value, read whole. The rest of the crate reads known fields out of
/// known replies; a protocol peer sends arbitrary nesting (a tool's arguments,
/// a list of steps), so this side parses for real.
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    /// A number exactly as written, so a request id is echoed back verbatim.
    Number(String),
    String(String),
    Array(Vec<Json>),
    /// Members in the order they came.
    Object(Vec<(String, Json)>),
}

/// Deeper than any message this server needs, shallow enough that a hostile
/// one cannot exhaust the stack.
const MAX_DEPTH: usize = 128;

impl Json {
    pub fn parse(text: &str) -> Result<Json, String> {
        let mut parser = Parser {
            bytes: text.as_bytes(),
            at: 0,
            depth: 0,
        };
        parser.space();
        let value = parser.value()?;
        parser.space();
        if parser.at != parser.bytes.len() {
            return Err(format!("unexpected text at byte {}", parser.at));
        }
        Ok(value)
    }

    /// An object's member, by key.
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(members) => members.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::String(s) => Some(s),
            _ => None,
        }
    }

    /// Compact JSON, on one line.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Number(n) => out.push_str(n),
            Json::String(s) => out.push_str(&json_string(s)),
            Json::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Json::Object(members) => {
                out.push('{');
                for (i, (key, value)) in members.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&json_string(key));
                    out.push(':');
                    value.write(out);
                }
                out.push('}');
            }
        }
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    at: usize,
    depth: usize,
}

impl Parser<'_> {
    fn space(&mut self) {
        while matches!(self.bytes.get(self.at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        if self.bytes.get(self.at) == Some(&byte) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn value(&mut self) -> Result<Json, String> {
        match self.bytes.get(self.at) {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => self.string().map(Json::String),
            Some(b't') => self.word("true", Json::Bool(true)),
            Some(b'f') => self.word("false", Json::Bool(false)),
            Some(b'n') => self.word("null", Json::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(_) => Err(format!("unexpected character at byte {}", self.at)),
            None => Err("unexpected end of input".into()),
        }
    }

    fn nest(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err("nested too deep".into());
        }
        self.at += 1;
        self.space();
        Ok(())
    }

    fn object(&mut self) -> Result<Json, String> {
        self.nest()?;
        let mut members = Vec::new();
        if !self.eat(b'}') {
            loop {
                self.space();
                if self.bytes.get(self.at) != Some(&b'"') {
                    return Err(format!("expected a key at byte {}", self.at));
                }
                let key = self.string()?;
                self.space();
                if !self.eat(b':') {
                    return Err(format!("expected ':' at byte {}", self.at));
                }
                self.space();
                members.push((key, self.value()?));
                self.space();
                if self.eat(b',') {
                    continue;
                }
                if self.eat(b'}') {
                    break;
                }
                return Err(format!("expected ',' or '}}' at byte {}", self.at));
            }
        }
        self.depth -= 1;
        Ok(Json::Object(members))
    }

    fn array(&mut self) -> Result<Json, String> {
        self.nest()?;
        let mut items = Vec::new();
        if !self.eat(b']') {
            loop {
                self.space();
                items.push(self.value()?);
                self.space();
                if self.eat(b',') {
                    continue;
                }
                if self.eat(b']') {
                    break;
                }
                return Err(format!("expected ',' or ']' at byte {}", self.at));
            }
        }
        self.depth -= 1;
        Ok(Json::Array(items))
    }

    fn word(&mut self, word: &str, value: Json) -> Result<Json, String> {
        if self.bytes[self.at..].starts_with(word.as_bytes()) {
            self.at += word.len();
            Ok(value)
        } else {
            Err(format!("unexpected character at byte {}", self.at))
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.at;
        while matches!(self.bytes.get(self.at), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        self.at - start
    }

    fn number(&mut self) -> Result<Json, String> {
        let start = self.at;
        self.eat(b'-');
        match self.bytes.get(self.at) {
            Some(b'0') => self.at += 1,
            Some(b'1'..=b'9') => {
                self.digits();
            }
            _ => return Err(format!("invalid number at byte {start}")),
        }
        if self.eat(b'.') && self.digits() == 0 {
            return Err(format!("invalid number at byte {start}"));
        }
        if matches!(self.bytes.get(self.at), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.bytes.get(self.at), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if self.digits() == 0 {
                return Err(format!("invalid number at byte {start}"));
            }
        }
        // Only ASCII digits and signs were consumed.
        Ok(Json::Number(
            String::from_utf8_lossy(&self.bytes[start..self.at]).into_owned(),
        ))
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let digits = self
            .bytes
            .get(self.at..self.at + 4)
            .filter(|d| d.iter().all(u8::is_ascii_hexdigit))
            .ok_or_else(|| format!("invalid \\u escape at byte {}", self.at))?;
        self.at += 4;
        // Four ASCII hex digits always parse.
        Ok(u32::from_str_radix(&String::from_utf8_lossy(digits), 16).unwrap_or(0xFFFD))
    }

    fn string(&mut self) -> Result<String, String> {
        self.at += 1;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let Some(&byte) = self.bytes.get(self.at) else {
                return Err("unterminated string".into());
            };
            self.at += 1;
            match byte {
                b'"' => break,
                b'\\' => {
                    let Some(&escape) = self.bytes.get(self.at) else {
                        return Err("unterminated string".into());
                    };
                    self.at += 1;
                    let c = match escape {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => self.unicode()?,
                        _ => return Err(format!("invalid escape at byte {}", self.at - 1)),
                    };
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
                0x00..=0x1f => {
                    return Err(format!(
                        "raw control character in a string at byte {}",
                        self.at - 1
                    ));
                }
                _ => out.push(byte),
            }
        }
        // The input was a `&str` and escapes add whole characters, so this
        // is valid UTF-8.
        String::from_utf8(out).map_err(|_| "a string is not valid UTF-8".into())
    }

    /// The character of a `\u` escape. Outside the BMP (emoji) it is a
    /// UTF-16 surrogate pair, `\ud83e\udd16`: the two halves are joined.
    fn unicode(&mut self) -> Result<char, String> {
        let code = self.hex4()?;
        if !(0xD800..0xDC00).contains(&code) {
            return Ok(char::from_u32(code).unwrap_or('\u{fffd}'));
        }
        if !self.bytes[self.at..].starts_with(b"\\u") {
            return Ok('\u{fffd}');
        }
        let resume = self.at;
        self.at += 2;
        let low = self.hex4()?;
        if (0xDC00..0xE000).contains(&low) {
            Ok(
                char::from_u32(0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00))
                    .unwrap_or('\u{fffd}'),
            )
        } else {
            // A lone high half: replace it and read the next escape on its own.
            self.at = resume;
            Ok('\u{fffd}')
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan_of(args: &str) -> Result<Call, String> {
        let json = Json::parse(args).expect("args parse");
        plan("dialog", &Args(&json))
    }

    #[test]
    fn the_dialog_tool_reads_answers_and_sets_the_policy() {
        let read = plan_of("{}").unwrap();
        assert_eq!((read.method, read.path.as_str()), ("GET", "/v1/dialog"));
        assert!(read.session);
        let accept = plan_of(r#"{"answer":"accept","text":"Ada","tab":"T1"}"#).unwrap();
        assert_eq!(accept.method, "POST");
        assert_eq!(accept.path, "/v1/dialog/accept?tab=T1");
        assert_eq!(accept.body.as_deref(), Some(r#"{"text":"Ada"}"#));
        let dismiss = plan_of(r#"{"answer":"dismiss","text":"ignored"}"#).unwrap();
        assert_eq!(dismiss.path, "/v1/dialog/dismiss");
        assert_eq!(dismiss.body.as_deref(), Some("{}"));
        let policy = plan_of(r#"{"policy":"confirm=manual"}"#).unwrap();
        assert_eq!(policy.path, "/v1/dialog/policy");
        assert_eq!(
            policy.body.as_deref(),
            Some(r#"{"policy":"confirm=manual"}"#)
        );
        assert!(plan_of(r#"{"answer":"maybe"}"#).is_err());
        assert!(plan_of(r#"{"answer":"accept","policy":"all=accept"}"#).is_err());
        assert!(tools_list().unwrap().contains("\"name\":\"dialog\""));
    }

    fn planned(tool: &str, args: &str) -> Result<Call, String> {
        let json = Json::parse(args).expect("args parse");
        plan(tool, &Args(&json))
    }

    #[test]
    fn navigate_asks_for_the_page_it_lands_on() {
        let call = planned("navigate", r#"{"url":"https://example.com/"}"#).unwrap();
        assert_eq!((call.method, call.path.as_str()), ("POST", "/v1/navigate"));
        assert_eq!(
            call.body.as_deref(),
            Some(r#"{"url":"https://example.com/","inject":true,"snapshot":true}"#)
        );
        let bare = planned(
            "navigate",
            r#"{"url":"https://example.com/","snapshot":false}"#,
        );
        assert!(
            bare.unwrap()
                .body
                .unwrap()
                .ends_with(r#""snapshot":false}"#)
        );
    }

    #[test]
    fn a_navigate_reply_keeps_what_an_agent_reads() {
        let reply = r#"{"result":{"id":2,"result":{"frameId":"F","loaderId":"L"}},"settled_ms":9,"settled":true,"challenge":{"state":"ready","signals":["status 200"]},"status":200,"queued_ms":0,"console":{"new":1,"entries":[{"level":"error","text":"boom"}]},"vault":{"session":"none","credentials":0},"snapshot":"- url: https://example.com/\n- ref=e1 link \"More\"\n"}"#;
        assert_eq!(
            readable_navigate(reply),
            "{\"settled\":true,\"status\":200,\"console\":{\"new\":1,\"entries\":[{\"level\":\"error\",\"text\":\"boom\"}]}}\n- url: https://example.com/\n- ref=e1 link \"More\""
        );
        // A challenge that is not "ready" and a vault that has something stay.
        let held = r#"{"result":{},"settled":false,"challenge":{"state":"human_required"},"status":403,"vault":{"session":"injected","credentials":2}}"#;
        let text = readable_navigate(held);
        assert!(text.contains("human_required") && text.contains("\"credentials\":2"));
        assert!(!text.contains("\"result\""));
        // An error is passed on as it is.
        assert_eq!(
            readable_navigate(r#"{"error":"url is required"}"#),
            r#"{"error":"url is required"}"#
        );
    }

    #[test]
    fn eval_is_one_script_and_answers_its_value() {
        let call = planned("eval", r#"{"js":"document.title","tab":"T1"}"#).unwrap();
        assert_eq!(call.path, "/v1/act?tab=T1");
        assert_eq!(
            call.body.as_deref(),
            Some(r#"{"actions":[{"do":"eval","js":"document.title"}],"snapshot":false}"#)
        );
        assert!(planned("eval", "{}").is_err());
        assert_eq!(
            readable_eval(
                r#"{"ok":true,"results":[{"ok":true,"navigated":false,"ms":0,"value":"{\"rows\":40}"}],"ms":1}"#
            ),
            Ok(r#"{"rows":40}"#.to_string())
        );
        // No value is `undefined`; what the script broke comes after it.
        assert_eq!(
            readable_eval(
                r#"{"ok":true,"results":[{"ok":true}],"ms":1,"console":{"new":1,"entries":[]}}"#
            ),
            Ok("undefined\n{\"console\":{\"new\":1,\"entries\":[]}}".to_string())
        );
        // A script that threw is the tool's error.
        assert_eq!(
            readable_eval(
                r#"{"ok":false,"results":[{"ok":false,"error":"eval: ReferenceError: x is not defined"}],"failed":0,"error":"eval: ReferenceError: x is not defined","ms":1}"#
            ),
            Err("eval: ReferenceError: x is not defined".to_string())
        );
    }

    #[test]
    fn wait_takes_one_condition_or_a_pause() {
        let text = planned("wait", r#"{"text":"Saved","timeout":5}"#).unwrap();
        assert_eq!(text.path, "/v1/act");
        assert_eq!(
            text.body.as_deref(),
            Some(r#"{"actions":[{"do":"wait","text":"Saved","timeout":5}]}"#)
        );
        let gone = planned(
            "wait",
            r#"{"selector":".spinner","gone":true,"snapshot":false}"#,
        )
        .unwrap();
        assert_eq!(
            gone.body.as_deref(),
            Some(
                r#"{"actions":[{"do":"wait","selector":".spinner","gone":true}],"snapshot":false}"#
            )
        );
        let pause = planned("wait", r#"{"ms":250}"#).unwrap();
        assert_eq!(
            pause.body.as_deref(),
            Some(r#"{"actions":[{"do":"wait","ms":250}]}"#)
        );
        assert!(planned("wait", "{}").is_err());
        assert!(planned("wait", r#"{"text":"a","url":"/b"}"#).is_err());
        assert!(planned("wait", r#"{"text":"a","ms":10}"#).is_err());
        // Met: what it says and the page. Not met: the daemon's own words.
        assert_eq!(
            readable_wait(
                r#"{"ok":true,"results":[{"ok":true,"navigated":false,"ms":421,"value":"there after 420 ms"}],"ms":421,"snapshot":"- page: Done\n"}"#
            ),
            "there after 420 ms\n- page: Done"
        );
        let missed = r#"{"ok":false,"results":[{"ok":false,"error":"the text \"Saved\" did not appear within 5 s"}],"failed":0,"error":"the text \"Saved\" did not appear within 5 s","ms":5001}"#;
        assert!(readable_wait(missed).contains("did not appear within 5 s"));
    }

    #[test]
    fn tabs_say_which_are_this_sessions() {
        let body = r#"{"tabs":[{"id":"A","url":"https://a/","title":"a","default":false,"opener":null},{"id":"B","url":"about:blank","title":"","default":true,"opener":null,"yours":true}]}"#;
        let text = tabs_with_owner(body, &["A".to_string()]);
        let parsed = Json::parse(&text).unwrap();
        let Some(Json::Array(tabs)) = parsed.get("tabs") else {
            panic!("{text}")
        };
        assert_eq!(tabs[0].get("yours"), Some(&Json::Bool(true)));
        // What the daemon said about another session's header does not count.
        assert_eq!(tabs[1].get("yours"), Some(&Json::Bool(false)));
    }

    #[test]
    fn status_asks_for_the_detail_and_the_new_tools_are_listed() {
        let status = planned("status", "{}").unwrap();
        assert_eq!(status.path, "/v1/status?detail=1");
        let list = tools_list().unwrap();
        for tool in ["wait", "eval", "net"] {
            assert!(list.contains(&format!("\"name\":\"{tool}\"")), "{tool}");
        }
        for word in [
            "`wait`",
            "`eval`",
            "`net`",
            "\"console\"",
            "`yours`",
            "share this connection",
        ] {
            assert!(INSTRUCTIONS.contains(word), "{word}");
        }
    }
}
