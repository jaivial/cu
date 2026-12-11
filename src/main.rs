//! `cu`: a local persistent-browser daemon and CLI for AI agents.
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use cu::policy::{BrowserMode, BrowserPolicy};
mod seo_cli;
use cu::server::{self, AppState};

const DEFAULT_PORT: u16 = 8787;
const DEFAULT_CDP_PORT: u16 = 9222;
const DAEMON_PORT: u16 = 8810;
const DAEMON_CDP_BASE: u16 = 9362;

fn main() {
    let mut args: Vec<String> = env::args().skip(1).collect();
    // `--tab ID` runs any page command in another tab (a popup a click
    // opened, found with `cu tabs`); it is lifted out before dispatch.
    let mut tab: Option<String> = None;
    // `--new-tab` asks for a page of this invocation's own, instead of the
    // tab this session is already working in.
    let mut new_tab = false;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--tab" {
            if i + 1 >= args.len() {
                eprintln!("cu: --tab needs a tab id (see `cu tabs`)");
                std::process::exit(1);
            }
            tab = Some(args.remove(i + 1));
            args.remove(i);
        } else if args[i] == "--new-tab" {
            new_tab = true;
            args.remove(i);
        } else {
            i += 1;
        }
    }
    // Append `tab=` to a page command's path, keeping any query it has.
    let on_tab = |path: &str| match &tab {
        None => invocation_tab(path, new_tab),
        Some(id) if path.contains('?') => format!("{path}&tab={id}"),
        Some(id) => format!("{path}?tab={id}"),
    };
    set_new_tab(new_tab);
    let result = match args.first().map(String::as_str) {
        Some("start") => start(&args[1..]),
        // `cu status --detail`: also cu's version, the browser's engine and
        // product, and how idle tabs are kept.
        Some("status") => request(
            "GET",
            if args.iter().any(|a| a == "--detail") {
                "/v1/status?detail=1"
            } else {
                "/v1/status"
            },
            None,
        )
        .map(|s| println!("{s}")),
        Some("challenge") => match args.get(1).map(String::as_str) {
            None => page_request("GET", &on_tab("/v1/challenge"), None).map(|s| println!("{s}")),
            Some("release") => page_request("POST", &on_tab("/v1/challenge/release"), Some("{}"))
                .map(|s| println!("{s}")),
            // `cu challenge wait --timeout S`: park until the person has
            // finished, instead of polling `cu challenge` in a loop.
            Some("wait") => wait_for_handoff(&args[2..], &on_tab),
            Some(other) => Err(format!(
                "unknown challenge command {other}; usage: cu challenge [release|wait]"
            )),
        },
        // `cu handoff`: the hand-off state -- is a person needed, on which
        // tab, for how long -- and the passes already recorded.
        Some("handoff") => match args.get(1).map(String::as_str) {
            None => page_request("GET", &on_tab("/v1/handoff"), None).map(|s| println!("{s}")),
            Some("wait") => wait_for_handoff(&args[2..], &on_tab),
            Some(other) => Err(format!(
                "unknown handoff command {other}; usage: cu handoff [wait]"
            )),
        },
        Some("diagnostics") => request("GET", "/v1/diagnostics", None).map(|s| println!("{s}")),
        Some("targets") => request("GET", "/v1/targets", None).map(|s| println!("{s}")),
        Some("navigate") => {
            let inject = match args.iter().position(|a| a == "--inject") {
                Some(i) => match args.get(i + 1) {
                    Some(v) => v.eq_ignore_ascii_case("on"),
                    None => {
                        eprintln!("cu: --inject needs on or off; defaulting to on");
                        true
                    }
                },
                None => true,
            };
            match args.get(1) {
                Some(url) => page_request(
                    "POST",
                    &on_tab("/v1/navigate"),
                    Some(&format!(
                        "{{\"url\":\"{}\",\"inject\":{}}}",
                        server::json_escape(url),
                        inject
                    )),
                )
                .map(|s| println!("{s}")),
                None => Err("usage: cu navigate <url> [--inject on|off] [--tab ID]".into()),
            }
        }
        Some("shot" | "screenshot") => shot_query(&args[1..]).and_then(|(query, file)| {
            page_request("GET", &on_tab(&format!("/v1/screenshot?{query}")), None)
                .and_then(|s| write_screenshot(&s, file.as_deref()))
        }),
        Some("snapshot") => {
            page_request("GET", &on_tab("/v1/snapshot"), None).map(|s| println!("{s}"))
        }
        // `cu inspect REF` / `cu inspect --selector CSS`: how to find an
        // element again and which component and source file render it.
        Some("inspect") => target_query(&args[1..], "usage: cu inspect REF | --selector CSS")
            .and_then(|(query, _)| {
                page_request("GET", &on_tab(&format!("/v1/inspect?{query}")), None)
            })
            .map(|s| println!("{s}")),
        // `cu mark REF "what is wrong" [--severity S]`: a QA note pinned to
        // an element, collected by `cu marks`.
        Some("mark") => mark(&args[1..], &on_tab),
        Some("marks") => match args.get(1).map(String::as_str) {
            None => page_request("GET", &on_tab("/v1/marks"), None).map(|s| println!("{s}")),
            Some("--md") => {
                page_request("GET", &on_tab("/v1/marks?format=md"), None).map(|s| print!("{s}"))
            }
            Some("clear") => {
                page_request("DELETE", &on_tab("/v1/marks"), Some("{}")).map(|s| println!("{s}"))
            }
            Some(other) => Err(format!(
                "unknown marks command {other}; usage: cu marks [--md | clear]"
            )),
        },
        // `cu console [--level L] [--grep S] [--limit N] [--since N] [--clear] [--json]`
        Some("console") => console_cmd(&args[1..], &on_tab),
        Some("net") => net_cmd(&args[1..], &on_tab),
        Some("wait") => wait_cmd(&args[1..], &on_tab),
        // `cu dialog [accept [TEXT] | dismiss | policy [SPEC]]`: JavaScript
        // dialogs on the tab -- the one waiting for an answer, the log, the
        // policy that answers them.
        Some("dialog") => dialog_cmd(&args[1..], &on_tab),
        Some("inject") => inject_cmd(&args[1..]),
        Some("grant") => grant_cmd(&args[1..]),
        Some("text") => page_request("GET", &on_tab("/v1/text"), None).map(|s| println!("{s}")),
        Some("downloads") => request("GET", "/v1/downloads", None).map(|s| println!("{s}")),
        Some("tabs") => match args.get(1).map(String::as_str) {
            // With the session named, each tab says whether it is `yours`.
            None => request_x_lines("GET", "/v1/tabs", None, session_headers(false))
                .map(|(_, body)| println!("{body}")),
            Some("close") => match args.get(2) {
                Some(id) => request("DELETE", &format!("/v1/tabs/{id}"), Some("{}"))
                    .map(|s| println!("{s}")),
                None => Err("usage: cu tabs close ID".into()),
            },
            // How many tabs are open, held by live sessions, idle or frozen,
            // and what a collection would close now.
            Some("--stats") => request("GET", "/v1/tabs/gc", None).map(|s| println!("{s}")),
            // Collect now: exited and idle sessions' tabs, unheld tabs idle
            // past CU_TAB_TTL (or --idle SECONDS), then down to CU_TAB_MAX.
            // A live session's tab is never closed.
            Some("--gc") => match args.iter().position(|a| a == "--idle") {
                Some(i) => args
                    .get(i + 1)
                    .and_then(|v| server::parse_span(v))
                    .map(|span| format!("{{\"idle_s\":{}}}", span.as_secs()))
                    .ok_or_else(|| "usage: cu tabs --gc [--idle SECONDS]".to_string()),
                None => Ok("{}".to_string()),
            }
            .and_then(|body| request("POST", "/v1/tabs/gc", Some(&body)))
            .map(|s| println!("{s}")),
            Some(other) => Err(format!(
                "unknown tabs command {other}; usage: cu tabs [close ID | --stats | --gc [--idle S]]"
            )),
        },
        // cu viewport W H [--mobile|--desktop] [--dpr F] [--portrait|--landscape]
        // or cu viewport off: a viewport the tab keeps through every
        // command (navigate, click, type, act, shot) until it is turned off.
        Some("viewport") => viewport_cmd(&args[1..], &on_tab),
        Some("click") => match args.get(1) {
            Some(r) => page_request(
                "POST",
                &on_tab("/v1/click"),
                Some(&format!("{{\"ref\":{}}}", server::json_string(r))),
            )
            .map(|s| println!("{s}")),
            None => Err("usage: cu click REF".into()),
        },
        Some("type") => match (args.get(1), args.get(2)) {
            (Some(r), Some(text)) => page_request(
                "POST",
                &on_tab("/v1/type"),
                Some(&format!(
                    "{{\"ref\":{},\"text\":{},\"submit\":{}}}",
                    server::json_string(r),
                    server::json_string(text),
                    args.iter().any(|a| a == "--submit")
                )),
            )
            .map(|s| println!("{s}")),
            _ => Err("usage: cu type REF TEXT [--submit]".into()),
        },
        // `cu upload [REF | --selector CSS] FILE...`: REF (or the element
        // the CSS selector finds) is the file input or the control that
        // opens the picker; without either, the page's only file input.
        // Paths are made absolute here, against the caller's directory.
        Some("upload") => {
            let (reference, selector, files) = match args.get(1).map(String::as_str) {
                Some("--selector") => (None, args.get(2).cloned(), args.get(3..).unwrap_or(&[])),
                Some(r) if cu::actions::valid_ref(r) => (Some(r.to_string()), None, &args[2..]),
                _ => (None, None, &args[1..]),
            };
            if files.is_empty()
                || matches!(args.get(1).map(String::as_str), Some("--selector"))
                    && selector.is_none()
            {
                Err("usage: cu upload [REF | --selector CSS] FILE...".into())
            } else {
                let files = files
                    .iter()
                    .map(|f| {
                        fs::canonicalize(f)
                            .map(|p| server::json_string(&p.to_string_lossy()))
                            .map_err(|e| format!("{f}: {e}"))
                    })
                    .collect::<Result<Vec<_>, _>>();
                files.and_then(|files| {
                    let reference = reference
                        .map(|r| format!("\"ref\":{},", server::json_string(&r)))
                        .or_else(|| {
                            selector.map(|s| format!("\"selector\":{},", server::json_string(&s)))
                        })
                        .unwrap_or_default();
                    page_request(
                        "POST",
                        &on_tab("/v1/upload"),
                        Some(&format!("{{{reference}\"files\":[{}]}}", files.join(","))),
                    )
                    .map(|s| println!("{s}"))
                })
            }
        }
        // `cu act '[{"do":"click","ref":"e3"}, ...]'`, or the JSON on stdin.
        Some("act") => {
            let actions = match args.get(1) {
                Some(a) if a != "-" => Ok(a.clone()),
                _ => {
                    let mut input = String::new();
                    std::io::stdin()
                        .read_to_string(&mut input)
                        .map(|_| input)
                        .map_err(|e| e.to_string())
                }
            };
            actions.and_then(|actions| {
                page_request(
                    "POST",
                    &on_tab("/v1/act"),
                    Some(&format!("{{\"actions\":{}}}", actions.trim())),
                )
                .map(|s| println!("{s}"))
            })
        }
        // The escape hatch: run JavaScript in the page. One eval action, so
        // the daemon's own gate (live viewer, challenge, origin budget) still
        // applies as it does to every other page command.
        Some("eval") => {
            let read_stdin = || -> Result<String, String> {
                let mut input = String::new();
                std::io::stdin()
                    .read_to_string(&mut input)
                    .map(|_| input)
                    .map_err(|e| e.to_string())
            };
            let js = match args.get(1) {
                Some(a) if a != "-" => Ok(a.clone()),
                _ => read_stdin(),
            };
            js.and_then(|js| {
                let actions = format!(
                    "[{{\"do\":\"eval\",\"js\":{}}}]",
                    server::json_string(js.trim())
                );
                page_request(
                    "POST",
                    &on_tab("/v1/act"),
                    Some(&format!("{{\"actions\":{actions},\"snapshot\":false}}")),
                )
                .map(|s| println!("{s}"))
            })
        }
        Some("login") => {
            println!(
                "Open {} in a browser. Passwords go directly to the server.",
                login_url()
            );
            Ok(())
        }
        Some("session") => session(&args[1..]),
        Some("daemon") => daemon(&args[1..]),
        Some("mcp") => mcp(&args[1..]),
        // SEO: page audits, a polite crawl, locations per context and
        // location-aware search result pages (see `cu::seo`).
        Some("seo") => seo_cli::seo(&args[1..]),
        Some("serp") => seo_cli::serp(&args[1..]),
        // The global `--tab` lifter has already taken a `--tab ID` out of
        // the arguments; the vault session save wants it.
        Some("vault") => vault(&args[1..], tab.clone()),
        Some("otp") => otp(&args[1..], tab.clone()),
        _ => {
            print_help();
            Ok(())
        }
    };
    if let Err(error) = result {
        eprintln!("cu: {error}");
        std::process::exit(1);
    }
}
/// `cu handoff wait [--timeout S]`: ask the daemon to watch the tab until the
/// hand-off resolves, and print one clear answer.
///
/// The daemon does the waiting (bounded, with its own backoff and a ceiling),
/// so this is a single request rather than a client-side poll loop: the
/// command cannot spin, and one wait costs one daemon thread instead of one
/// request per second. A wait that ends with the person still needed exits
/// non-zero, so a script or an agent can tell "still waiting" from "carry
/// on" without parsing the JSON.
fn wait_for_handoff(args: &[String], on_tab: &dyn Fn(&str) -> String) -> Result<(), String> {
    let mut timeout = 120.0f64;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--timeout" => {
                i += 1;
                timeout = args
                    .get(i)
                    .ok_or("--timeout needs seconds")?
                    .parse()
                    .map_err(|_| "--timeout takes seconds")?;
            }
            flag => return Err(format!("unknown option {flag}")),
        }
        i += 1;
    }
    let body = request(
        "GET",
        &on_tab(&format!("/v1/challenge?wait={timeout}")),
        None,
    )?;
    println!("{body}");
    match server::json_string_value(&body, "timed_out").as_deref() {
        Some("true") => Err(format!(
            "still waiting for a person after {timeout:.0}s; the tab is not usable yet"
        )),
        _ => Ok(()),
    }
}

fn print_help() {
    println!(
        "cu — persistent browser for AI agents\n\n  cu start [--port N] [--data DIR] [--mode fast|compat] [--webgl] [--public-url URL]\n  cu status [--detail]\n  cu diagnostics\n  cu targets\n  cu challenge [release|wait [--timeout S]]\n  cu handoff [wait [--timeout S]]\n  cu navigate URL\n  cu shot [FILE] [--png] [--width N] [--height N] [--scale F]\n          [--ref REF | --selector CSS] [--padding N]\n          [--annotate REFS|all] [--marks]\n  cu snapshot\n  cu inspect REF | --selector CSS\n  cu mark REF|--selector CSS NOTE [--severity blocker|major|minor|nit]\n  cu marks [--md | clear]\n  cu console [--level L] [--grep S] [--limit N] [--since N] [--clear] [--json]\n          levels: debug|verbose log info trace warn error exception csp network dialog, all, LEVEL+\n  cu net [--grep S] [--failed] [--since N] [--limit N] [--json]   the fetch/XHR requests the page made\n  cu wait (--text TEXT | --selector CSS | --url PART) [--gone] [--timeout S]   until the page is ready, instead of sleep\n  cu dialog [accept [TEXT] | dismiss | policy [SPEC]]   JavaScript dialogs (CU_DIALOGS sets the daemon's policy)\n  cu inject add NAME --match GLOB (--file F | --js CODE) [--retry-ms N] [--keep-open URL] | list | rm NAME | run NAME\n  cu grant add NAME --origin ORIGIN --permission P[,P] | list | rm NAME\n  cu text\n  cu downloads\n  cu tabs [close ID | --stats | --gc [--idle S]]   idle sessions' tabs are collected (CU_TAB_TTL, CU_TAB_MAX, CU_TAB_FREEZE)\n  cu viewport W H [--mobile|--desktop] [--dpr F] [--portrait|--landscape] | off   kept through every command\n  cu click REF\n  cu type REF TEXT [--submit]\n  cu upload [REF | --selector CSS] FILE...\n  cu act JSON_ACTIONS   (or JSON on stdin)\n  cu login\n  cu session save|load NAME [--context CTX]\n  cu daemon [--port N] [--cdp-port N] [--data DIR]  always-on multi-agent daemon\n  cu mcp   the daemon's tools as an MCP server on stdio (pi, Claude Code, Codex, Cursor)\n  cu seo audit URL [--keywords \"k1,k2\"] [--context C] [--geo LOC] [--md]\n  cu seo crawl URL [--max-pages N] [--depth N] [--delay-ms MS] [--keywords K] [--out FILE.jsonl]\n  cu seo geo CONTEXT \"Town,Region,Country\" [--proxy URL] [--lat N --lon N] [--lang L] [--tz Z]\n  cu seo geo CONTEXT            what a page in CONTEXT sees (language, zone, position)\n  cu seo robots URL\n  cu serp QUERY [--geo LOC | --context C] [--engine google|bing|duckduckgo] [--num N]\n          [--target DOMAIN] [--proxy URL] [--md]\n  cu serp compare QUERY --geo LOC1 --geo LOC2 [...] [--engine E] [--md]\n          LOC: \"ES\", \"Sevilla,ES\", \"Getxo,Bizkaia,ES\" (town, region, country)\n  cu vault status|sessions|session save [--tab ID] [DOMAIN]|session forget DOMAIN\n  cu vault creds [QUERY]|cred get ID|cred rm ID|cred add DOMAIN LABEL|passwd\n  cu vault request DOMAIN [--reason TEXT] [--from NAME] [--wait] [--timeout S]\n  cu vault requests [STATUS]\n  cu otp request DOMAIN [--reason TEXT] [--from NAME] [--kind code|setup]\n          [--wait] [--timeout S]\n  cu otp wait ID [--timeout S] | cancel ID | list\n  cu otp capture --tab T [--domain D] [--request ID] [--credential ID] [--replace]\n  cu otp code DOMAIN | --credential ID\n\nPage commands take --tab ID to run in another tab (see `cu tabs`),\nor --new-tab to work in a page of their own instead of the session's."
    );
}

/// CDP port requested through the environment, if it parses.
fn cdp_port_from_env() -> Option<u16> {
    env::var("CU_CDP_PORT").ok().and_then(|p| p.parse().ok())
}

/// HTTP port requested through the environment (`CU_PORT`), if it parses: a
/// second cu (another browser, another data dir) next to the user's own one
/// without a `--port` on every start.
fn port_from_env() -> Option<u16> {
    env::var("CU_PORT").ok().and_then(|p| p.parse().ok())
}

fn start(args: &[String]) -> Result<(), String> {
    let mut port = port_from_env().unwrap_or(DEFAULT_PORT);
    let mut mode = BrowserMode::from_env()?;
    let mut data = PathBuf::from(env::var_os("CU_DATA_DIR").unwrap_or_else(|| ".cu".into()));
    let mut webgl = false;
    let mut public_url = env::var("CU_PUBLIC_URL")
        .ok()
        .filter(|u| !u.trim().is_empty());
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--port" => {
                i += 1;
                port = args
                    .get(i)
                    .ok_or("--port needs a value")?
                    .parse()
                    .map_err(|_| "invalid port")?;
            }
            "--data" => {
                i += 1;
                data = PathBuf::from(args.get(i).ok_or("--data needs a value")?);
            }
            "--mode" => {
                i += 1;
                mode = BrowserMode::parse(args.get(i).ok_or("--mode needs fast or compat")?)?;
            }
            "--compat" => mode = BrowserMode::Compatibility,
            "--webgl" => webgl = true,
            "--public-url" => {
                i += 1;
                public_url = Some(args.get(i).ok_or("--public-url needs a URL")?.clone());
            }
            flag => return Err(format!("unknown option {flag}")),
        }
        i += 1;
    }
    // Decided before anything is written, so a compatibility start that has
    // no full browser to run fails here instead of after the daemon is up.
    let mut policy = BrowserPolicy::resolve(mode)?;
    policy.webgl |= webgl;
    let public = public_url
        .as_deref()
        .map(server::parse_public_url)
        .transpose()?;
    cu::scheduler::configure(cu::scheduler::Budget::for_mode(mode));
    cu::minbrowser::set_active(policy.min);
    fs::create_dir_all(server::profile_dir(&data)).map_err(|e| e.to_string())?;
    fs::create_dir_all(data.join("sessions")).map_err(|e| e.to_string())?;
    fs::create_dir_all(data.join("downloads")).map_err(|e| e.to_string())?;
    // Chromium refuses a relative download directory, so the path handed to
    // the browser must be absolute whatever way `cu` was started.
    let data = fs::canonicalize(&data).unwrap_or(data);
    let cdp_port = cdp_port_from_env().unwrap_or(DEFAULT_CDP_PORT);
    // One daemon per profile: a second one would clear the first one's
    // browser locks and overwrite its server.json.
    // Already served by a live daemon (e.g. the CLI auto-started one before
    // systemd got to it)? Then this invocation is done: exit cleanly so a
    // `Restart=on-failure` unit does not fight the running process.
    if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
        let _ = stream
            .write_all(b"GET /v1/status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        let mut reply = String::new();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        if stream.read_to_string(&mut reply).is_ok() && reply.contains("running") {
            eprintln!("cu: a daemon already answers on {port}; nothing to do");
            return Ok(());
        }
    }
    cu::session::claim_owner(&data, port, cdp_port)?;
    let listener = TcpListener::bind(("127.0.0.1", port))
        .map_err(|e| format!("port {port}: {e} (is another cu instance on it?)"))?;
    let token = server::random_token();
    fs::write(
        data.join("server.json"),
        match &public {
            Some((url, _)) => format!(
                "{{\"port\":{port},\"token\":\"{token}\",\"public_url\":\"{}\"}}\n",
                server::json_escape(url)
            ),
            None => format!("{{\"port\":{port},\"token\":\"{token}\"}}\n"),
        },
    )
    .map_err(|e| e.to_string())?;
    // Listen and publish the token before the browser is up: `cu start` then
    // returns in single-digit milliseconds instead of blocking ~0.5 s on
    // Chromium, and the browser warms up while the agent reads its first tool
    // result. Actions that need the browser wait on the readiness signal.
    server::exit_on_signal(cdp_port);
    let browser = server::BrowserState::new();
    server::spawn_browser_thread(data.clone(), cdp_port, Arc::clone(&browser), policy);
    eprintln!("cu listening on http://127.0.0.1:{port}; browser DevTools on 127.0.0.1:{cdp_port}");
    if let Some((url, _)) = &public {
        eprintln!("cu login page published at {url}/login");
    }
    let state = Arc::new(AppState {
        data_dir: data,
        token,
        cdp_port,
        browser,
        public_host: public.map(|(_, host)| host),
        vault_host: env::var("CU_VAULT_HOST")
            .ok()
            .filter(|h| !h.trim().is_empty()),
        daemon: false,
    });
    server::serve(state, listener);
    Ok(())
}
/// Where a person opens the login form: the running daemon's public URL, else
/// `CU_PUBLIC_URL`, else the daemon's loopback port.
fn login_url() -> String {
    // The daemon that answers is the one whose config is read: the
    // per-instance one (CU_DATA_DIR), the canonical daemon, or a legacy
    // `.cu` in this directory. Reading the wrong one printed a port nobody
    // listens on.
    let mut sources: Vec<PathBuf> = Vec::new();
    if let Some(data) = env::var_os("CU_DATA_DIR") {
        sources.push(PathBuf::from(data));
    } else {
        sources.push(daemon_dir());
        sources.push(PathBuf::from(".cu"));
    }
    let config = sources
        .iter()
        .filter_map(|dir| fs::read_to_string(dir.join("server.json")).ok())
        .find(|config| server::json_value(config, "port").is_some())
        .unwrap_or_default();
    let public = server::json_value(&config, "public_url")
        .or_else(|| env::var("CU_PUBLIC_URL").ok())
        .and_then(|u| server::parse_public_url(&u).ok());
    if let Some((url, _)) = public {
        return format!("{url}/login");
    }
    let port = server::json_value(&config, "port")
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(DEFAULT_PORT);
    format!("http://127.0.0.1:{port}/login")
}
/// One CLI request. Resolution order: a server started with `CU_DATA_DIR`
/// (the legacy per-instance mode other agents' services use), the canonical
/// daemon (`~/.cu/daemon`), a legacy `./.cu` in this directory — and if
/// nothing answers, the daemon is started transparently and the request is
/// retried, so a plain `cu ...` works on a fresh boot without anyone having
/// run `cu daemon` by hand.
pub(crate) fn request(method: &str, path: &str, body: Option<&str>) -> Result<String, String> {
    request_x(method, path, body, None)
}

/// `request` plus one extra header line (see `request_config_x`).
fn request_x(
    method: &str,
    path: &str,
    body: Option<&str>,
    header: Option<(&str, &str)>,
) -> Result<String, String> {
    request_x_lines(
        method,
        path,
        body,
        header
            .map(|(name, value)| (name, value.to_string()))
            .into_iter()
            .collect(),
    )
    .map(|(_, body)| body)
}

/// `request_x` with a list of header lines, answering with the reply's head
/// as well as its body (the daemon names the tab it used there).
fn request_x_lines(
    method: &str,
    path: &str,
    body: Option<&str>,
    headers: Vec<(&str, String)>,
) -> Result<(String, String), String> {
    if let Some(data) = env::var_os("CU_DATA_DIR") {
        let config = fs::read_to_string(PathBuf::from(&data).join("server.json"))
            .map_err(|_| "server not running (start it with `cu start`)")?;
        return request_config_x(&config, method, path, body, &headers);
    }
    let daemon_config = daemon_dir().join("server.json");
    let legacy_config = PathBuf::from(".cu").join("server.json");
    for source in [&daemon_config, &legacy_config] {
        if let Ok(config) = fs::read_to_string(source)
            && let Some((port, _)) = endpoint(&config)
            && TcpStream::connect(("127.0.0.1", port)).is_ok()
        {
            return request_config_x(&config, method, path, body, &headers);
        }
    }
    ensure_daemon()?;
    // The freshly started daemon rewrites server.json (new token) as it
    // binds; a config read racing that write would auth against a dead
    // token, so re-read and retry once.
    for _ in 0..2 {
        let config = fs::read_to_string(&daemon_config)
            .map_err(|_| "the daemon did not come up (see ~/.cu/daemon/daemon.log)")?;
        match request_config_x(&config, method, path, body, &headers) {
            Ok(reply) => return Ok(reply),
            Err(_) => thread::sleep(Duration::from_millis(300)),
        }
    }
    Err("the daemon is up but refused the request (see ~/.cu/daemon/daemon.log)".into())
}

/// The `(port, token)` a `server.json` describes, if it parses.
fn endpoint(config: &str) -> Option<(u16, String)> {
    let port = server::json_value(config, "port")?.parse().ok()?;
    let token = server::json_value(config, "token")?;
    Some((port, token))
}

/// One request against a server described by its `server.json` contents.
/// One daemon request with an optional extra header line (the OTP collect
/// token, which must not travel in the URL query).
fn request_config_x(
    config: &str,
    method: &str,
    path: &str,
    body: Option<&str>,
    headers: &[(&str, String)],
) -> Result<(String, String), String> {
    let port = server::json_value(config, "port").ok_or("invalid server state")?;
    let token = server::json_value(config, "token").ok_or("invalid server state")?;
    let mut stream = TcpStream::connect((
        "127.0.0.1",
        port.parse::<u16>().map_err(|_| "invalid port")?,
    ))
    .map_err(|e| e.to_string())?;
    let body = body.unwrap_or("");
    let mut extra = String::new();
    for (name, value) in headers {
        extra.push_str(&format!("{name}: {value}\r\n"));
    }
    write!(stream, "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\n\r\n{body}", body.len()).map_err(|e| e.to_string())?;
    let (head, body) = read_reply_head(&mut stream)?;
    let ok = head.starts_with("HTTP/1.1 2");
    if ok { Ok((head, body)) } else { Err(body) }
}

/// Read one HTTP reply: the head, then as many bytes as the head says.
///
/// The daemon frames its replies with a `Content-Length`, so the body is
/// read as it is. Reading to the end of the connection instead waited for
/// the close the daemon sends after the reply -- a round trip of its own on
/// every action.
/// Read one HTTP reply: the head and the body.
fn read_reply_head(stream: &mut TcpStream) -> Result<(String, String), String> {
    let mut response = Vec::new();
    // A screenshot's reply is a few hundred kilobytes: read them in one go.
    let mut chunk = [0u8; 64 * 1024];
    let head_end = loop {
        if let Some(end) = response.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
        let read = stream.read(&mut chunk).map_err(|e| e.to_string())?;
        if read == 0 {
            let whole = String::from_utf8_lossy(&response).into_owned();
            let body = whole.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
            return Ok((whole, body));
        }
        response.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&response[..head_end]).into_owned();
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    while response.len() < head_end + length {
        let read = stream.read(&mut chunk).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        response.extend_from_slice(&chunk[..read]);
    }
    let whole = String::from_utf8_lossy(&response).into_owned();
    let body = whole.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    Ok((head, body))
}

/// A header of a reply, by name.
fn head_value(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_string())
    })
}

/// The canonical daemon's data directory.
fn daemon_dir() -> PathBuf {
    if let Some(dir) = env::var_os("CU_DAEMON_DIR") {
        return PathBuf::from(dir);
    }
    let home = env::var_os("HOME").unwrap_or_else(|| ".".into());
    PathBuf::from(home).join(".cu").join("daemon")
}

/// The `(port, token)` of the canonical daemon, when one is configured and
/// this is not a legacy `CU_DATA_DIR` invocation.
fn daemon_config() -> Option<(u16, String)> {
    if env::var_os("CU_DATA_DIR").is_some() {
        return None;
    }
    let config = fs::read_to_string(daemon_dir().join("server.json")).ok()?;
    if server::json_value(&config, "daemon").as_deref() != Some("true") {
        return None;
    }
    let port = server::json_value(&config, "port")?.parse().ok()?;
    let token = server::json_value(&config, "token")?;
    Some((port, token))
}

/// A page command without `--tab`, talking to the daemon: work in the tab
/// this session already has, opening one only the first time (with
/// `--new-tab`, or when the session has none). `cu navigate` and the
/// `cu snapshot` an agent runs after it are two invocations of one session, so
/// the second reads the page the first opened; two sessions are two processes
/// and never share a page.
fn invocation_tab(path: &str, _new_tab: bool) -> String {
    // The daemon resolves this session's tab, in the same request: asking for
    // it in a round trip of its own (and having the daemon check it is still
    // open in another) cost about as much as the action itself.
    path.to_string()
}

/// The header lines that tell the daemon which session this is.
///
/// The daemon answers with the tab it used (`X-Cu-Tab`), so the CLI can say
/// which page the session is in without asking for it.
fn session_headers(new_tab: bool) -> Vec<(&'static str, String)> {
    if daemon_config().is_none() {
        // The legacy per-instance mode has no session tabs: the daemon's
        // default page is the page.
        return Vec::new();
    }
    let owner = session_pid().to_string();
    let mut headers = vec![("X-Cu-Session", owner)];
    // The pid means something to the daemon only in the same pid namespace:
    // it says which one, so a session in a sandbox or container is not taken
    // for a dead (or an unrelated) process.
    if let Some(ns) = server::pid_ns_of("self") {
        headers.push(("X-Cu-Session-Ns", ns.to_string()));
    }
    if new_tab {
        headers.push(("X-Cu-Session-Fresh", "1".to_string()));
    }
    headers
}

/// A page command: the daemon resolves this session's tab, in the same
/// request.
fn page_request(method: &str, path: &str, body: Option<&str>) -> Result<String, String> {
    let headers = if path.contains("?tab=") {
        Vec::new()
    } else {
        session_headers(new_tab())
    };
    let (head, body) = request_x_lines(method, path, body, headers)?;
    if let Some(tab) = head_value(&head, "X-Cu-Tab") {
        if head_value(&head, "X-Cu-Tab-New").is_some() {
            eprintln!("cu: working in a fresh tab ({tab}); it is collected when the session exits");
        } else {
            eprintln!(
                "cu: working in tab ({tab}), the page this session already had; it is collected when the session exits"
            );
        }
    }
    Ok(body)
}

/// Whether this invocation asked for a tab of its own (`--new-tab`).
static NEW_TAB: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn new_tab() -> bool {
    NEW_TAB.load(std::sync::atomic::Ordering::Relaxed)
}

/// Remember whether this invocation asked for a tab of its own.
fn set_new_tab(fresh: bool) {
    NEW_TAB.store(fresh, std::sync::atomic::Ordering::Relaxed)
}

/// The process this CLI call belongs to: the nearest ancestor that is not a
/// one-shot shell (`sh -c ...`, the wrapper an agent runs one command in) nor
/// another `cu`. Consecutive commands of one agent share it, so they share a
/// page; a different agent is a different process and gets its own.
fn session_pid() -> u32 {
    let mut pid = std::process::id();
    for _ in 0..8 {
        let Some(parent) = parent_of(pid) else { break };
        if parent <= 1 {
            break;
        }
        if !is_transient_shell(parent) && !is_subshell(parent) {
            return parent;
        }
        pid = parent;
    }
    std::os::unix::process::parent_id()
}

/// The parent pid in `/proc/<pid>/stat`, read the way the kernel writes it
/// (`comm` may hold spaces and parentheses, so the fields start after the last
/// `)`).
fn parent_of(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields = stat.rsplit_once(')')?.1;
    fields.split_whitespace().nth(1)?.parse().ok()
}

/// A shell running one command (`bash -c 'cu ...'`) or a wrapper around one:
/// these are per-invocation processes, so the session is above them.
fn is_transient_shell(pid: u32) -> bool {
    let comm = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    let comm = comm.trim();
    match SHELLS.contains(&comm) {
        true => fs::read_to_string(format!("/proc/{pid}/cmdline"))
            .map(|line| {
                line.split('\0').any(|arg| {
                    arg.starts_with('-')
                        && !arg.starts_with("--")
                        && arg[1..].chars().any(|c| c == 'c')
                        && arg.len() <= 4
                })
            })
            .unwrap_or(false),
        false => WRAPPERS.contains(&comm),
    }
}

/// A forked copy of a shell: the subshell a script runs a `$(cu ...)`, a
/// pipeline or a `( ... )` in. It has its parent's name and command line
/// and lives for one command, so the session is the shell it was forked
/// from. Taking it for the session gave every `ref=$(cu snapshot | grep ..)`
/// of a script a session -- and a fresh tab -- of its own: a loop polling a
/// page that way opened one tab per iteration.
fn is_subshell(pid: u32) -> bool {
    let comm = |pid: u32| fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    let cmdline = |pid: u32| fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let own = comm(pid);
    if !SHELLS.contains(&own.trim()) {
        return false;
    }
    let Some(parent) = parent_of(pid) else {
        return false;
    };
    parent > 1 && comm(parent) == own && cmdline(parent) == cmdline(pid)
}

/// Shells and one-shot wrappers an agent (or a person) runs a command through.
const SHELLS: [&str; 8] = ["sh", "bash", "dash", "zsh", "ash", "ksh", "fish", "busybox"];
const WRAPPERS: [&str; 6] = ["timeout", "env", "nohup", "setsid", "nice", "stdbuf"];

/// Spawn the daemon detached (own process group, output into its data
/// directory) and wait for it to answer. `cu daemon` itself runs under
/// systemd in normal operation; this is the fallback for a bare CLI call.
fn ensure_daemon() -> Result<(), String> {
    let dir = daemon_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // On a host with the `cu.service` unit installed, systemd is the owner:
    // starting it there survives reboots and logouts, so prefer it and fall
    // back to a detached spawn only where systemctl is not usable.
    // The unit runs the canonical daemon: a `CU_DAEMON_DIR` one is not it.
    if env::var_os("CU_DAEMON_DIR").is_none()
        && std::path::Path::new("/etc/systemd/system/cu.service").exists()
    {
        let _ = Command::new("sudo")
            .args(["-n", "systemctl", "start", "cu"])
            .status();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(config) = fs::read_to_string(dir.join("server.json"))
                && let Some((port, _)) = endpoint(&config)
                && TcpStream::connect(("127.0.0.1", port)).is_ok()
            {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(200));
        }
        eprintln!("cu: systemd did not bring the daemon up; spawning it directly");
    }
    let exe = env::current_exe().map_err(|e| e.to_string())?;
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("daemon.log"))
        .map_err(|e| e.to_string())?;
    let log_err = log.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    // No stdin: under `cu mcp` this process's stdin is the client's protocol
    // pipe, and the daemon outlives the client.
    cmd.arg("daemon")
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(log_err);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not spawn the daemon: {e}"))?;
    // Reaped on a thread, like the hand-off notifier. A CLI exits and init
    // adopts the daemon, but `cu mcp` lives as long as its client: a daemon
    // that dies under it (stopped, crashed, started again by the next call)
    // would stay a zombie child until the client went.
    thread::spawn(move || {
        let _ = child.wait();
    });
    eprintln!(
        "cu: the daemon was not running; starting it ({})...",
        dir.display()
    );
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        if let Ok(config) = fs::read_to_string(dir.join("server.json"))
            && server::json_value(&config, "port").is_some()
            && TcpStream::connect((
                "127.0.0.1",
                server::json_value(&config, "port")
                    .and_then(|p| p.parse::<u16>().ok())
                    .unwrap_or(0),
            ))
            .is_ok()
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(200));
    }
    Err("the daemon did not answer within 90 s (see ~/.cu/daemon/daemon.log)".into())
}

/// `cu shot [FILE] [--png] [--quality N] [--width N] [--height N] [--scale F]
/// [--ref REF | --selector CSS] [--padding N]` as a `/v1/screenshot` query and
/// the file to write. A FILE ending in `.png` asks for PNG.
fn shot_query(args: &[String]) -> Result<(String, Option<String>), String> {
    const USAGE: &str = "usage: cu shot [FILE] [--png] [--quality N] [--width N] [--height N] [--scale F] [--ref REF | --selector CSS] [--padding N] [--annotate REFS|all] [--marks]";
    let mut file = None;
    let mut png = false;
    let mut pairs: Vec<(&str, String)> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let key = match args[i].as_str() {
            "--png" => {
                png = true;
                i += 1;
                continue;
            }
            "--quality" => "quality",
            "--width" => "width",
            "--height" => "height",
            "--scale" => "scale",
            "--ref" => "ref",
            "--selector" => "selector",
            "--padding" => "padding",
            "--annotate" => "annotate",
            "--marks" => {
                pairs.push(("marks", "1".into()));
                i += 1;
                continue;
            }
            flag if flag.starts_with("--") => {
                return Err(format!("unknown option {flag}; {USAGE}"));
            }
            path if file.is_none() => {
                file = Some(path.to_string());
                i += 1;
                continue;
            }
            _ => return Err(USAGE.into()),
        };
        let value = args
            .get(i + 1)
            .ok_or_else(|| format!("{} needs a value; {USAGE}", args[i]))?;
        pairs.push((key, url_encode(value)));
        i += 2;
    }
    png |= file
        .as_deref()
        .is_some_and(|f| f.to_ascii_lowercase().ends_with(".png"));
    let mut query = format!("format={}", if png { "png" } else { "jpeg" });
    for (key, value) in pairs {
        query.push_str(&format!("&{key}={value}"));
    }
    Ok((query, file))
}

/// `REF` or `--selector CSS` at the head of `args`, as a `ref=`/`selector=`
/// query, and the arguments after it.
fn target_query<'a>(args: &'a [String], usage: &str) -> Result<(String, &'a [String]), String> {
    match args.first().map(String::as_str) {
        Some("--selector") => match args.get(1) {
            Some(css) => Ok((format!("selector={}", url_encode(css)), &args[2..])),
            None => Err(usage.into()),
        },
        Some(r) if cu::actions::valid_ref(r) => Ok((format!("ref={r}"), &args[1..])),
        _ => Err(usage.into()),
    }
}

fn mark(args: &[String], on_tab: &dyn Fn(&str) -> String) -> Result<(), String> {
    const USAGE: &str =
        "usage: cu mark REF|--selector CSS NOTE [--severity blocker|major|minor|nit]";
    let (target, rest) = target_query(args, USAGE)?;
    let mut note = None;
    let mut severity = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--severity" => {
                severity = Some(rest.get(i + 1).ok_or(USAGE)?.clone());
                i += 2;
            }
            text if note.is_none() => {
                note = Some(text.to_string());
                i += 1;
            }
            _ => return Err(USAGE.into()),
        }
    }
    let note = note.ok_or(USAGE)?;
    let (key, value) = target.split_once('=').unwrap_or_default();
    let value = server::url_decode(value);
    let severity = severity
        .map(|s| format!(",\"severity\":{}", server::json_string(&s)))
        .unwrap_or_default();
    page_request(
        "POST",
        &on_tab("/v1/marks"),
        Some(&format!(
            "{{\"{key}\":{},\"note\":{}{severity}}}",
            server::json_string(&value),
            server::json_string(&note)
        )),
    )
    .map(|s| println!("{s}"))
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
fn write_screenshot(response: &str, path: Option<&str>) -> Result<(), String> {
    // The format is chosen by the server, so the client just saves what came
    // back under the name that matches it.
    let (field, default_path) = if response.contains("\"format\":\"png\"") {
        ("png_base64", "screenshot.png")
    } else {
        ("jpeg_base64", "screenshot.jpg")
    };
    // A failed capture comes back as an error object; show the server's
    // words instead of a generic "no image" that hides why.
    let image = server::json_value(response, field).ok_or_else(|| {
        server::json_value(response, "error")
            .unwrap_or_else(|| "server did not return an image".into())
    })?;
    fs::write(path.unwrap_or(default_path), server::decode_base64(&image)?)
        .map_err(|e| e.to_string())
}
fn session(args: &[String]) -> Result<(), String> {
    let action = args
        .first()
        .map(String::as_str)
        .ok_or("usage: cu session save|load NAME")?;
    if !matches!(action, "save" | "load") {
        return Err("usage: cu session save|load NAME".into());
    }
    let name = args
        .get(1)
        .ok_or("usage: cu session save|load NAME [--context CTX]")?;
    let mut path = if action == "save" {
        format!("/v1/session/{name}")
    } else {
        format!("/v1/session/{name}/load")
    };
    // `--context CTX`: the cookie jar of a named context (`?context=CTX`)
    // instead of the persistent profile.
    if let Some(i) = args.iter().position(|a| a == "--context") {
        let context = args.get(i + 1).ok_or("--context needs a context name")?;
        path.push_str(&format!("?context={context}"));
    }
    request("POST", &path, Some("{}")).map(|s| println!("{s}"))
}

/// Canonical always-on daemon: one process, one persistent headless Chrome,
/// one tab per CLI invocation. The port defaults to 8810 and walks upward
/// while something else holds it; the DevTools port is picked free the same
/// way, so two daemons (this one and any legacy instance) never collide.
fn daemon(args: &[String]) -> Result<(), String> {
    let mut port = port_from_env().unwrap_or(DAEMON_PORT);
    let mut cdp_port = cdp_port_from_env();
    let mut data = daemon_dir();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--port" => {
                i += 1;
                port = args
                    .get(i)
                    .ok_or("--port needs a value")?
                    .parse()
                    .map_err(|_| "invalid port")?;
            }
            "--cdp-port" => {
                i += 1;
                cdp_port = Some(
                    args.get(i)
                        .ok_or("--cdp-port needs a value")?
                        .parse()
                        .map_err(|_| "invalid port")?,
                );
            }
            "--data" => {
                i += 1;
                data = PathBuf::from(args.get(i).ok_or("--data needs a value")?);
            }
            flag => return Err(format!("unknown option {flag}")),
        }
        i += 1;
    }
    let mode = BrowserMode::from_env()?;
    // Headless is the point of the daemon: no display is looked for, no
    // window is opened, whatever the host has (`CU_HEADLESS` said it too).
    let mut policy = BrowserPolicy::resolve(mode)?;
    // `CU_HEADLESS=0` opts the daemon into a windowed browser on a virtual
    // display (`CU_DISPLAY`): closer to a real browser, fewer bot checks.
    // Min (Electron) has no headless mode at all: for it a window is not an
    // optimisation but a requirement, so it is always windowed.
    let windowed = policy.min
        || std::env::var("CU_HEADLESS")
            .map(|v| v.trim() == "0")
            .unwrap_or(false);
    if policy.min && !(policy.display.is_some() && !policy.headless) {
        return Err(
            "Min needs a display for the daemon: set CU_DISPLAY or DISPLAY, \
             or install Xvfb so one can be started"
                .into(),
        );
    }
    if !(windowed && policy.display.is_some() && !policy.headless) {
        policy.headless = true;
        policy.display = None;
    }
    cu::scheduler::configure(cu::scheduler::Budget::for_mode(mode));
    cu::minbrowser::set_active(policy.min);
    fs::create_dir_all(server::profile_dir(&data)).map_err(|e| e.to_string())?;
    fs::create_dir_all(data.join("sessions")).map_err(|e| e.to_string())?;
    fs::create_dir_all(data.join("downloads")).map_err(|e| e.to_string())?;
    // The vault must open (key file writable, schema sound) before anything
    // listens: a daemon that cannot keep its vault honest should not start.
    cu::vault::Vault::open(&data).map_err(|e| format!("vault: {e}"))?;
    let data = fs::canonicalize(&data).unwrap_or(data);
    let port = free_port_from(port);
    let cdp_port = match cdp_port {
        Some(port) => port,
        None => free_port_from(DAEMON_CDP_BASE),
    };
    // Already served by a live daemon (e.g. the CLI auto-started one before
    // systemd got to it)? Then this invocation is done: exit cleanly so a
    // `Restart=on-failure` unit does not fight the running process.
    if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
        let _ = stream
            .write_all(b"GET /v1/status HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        let mut reply = String::new();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        if stream.read_to_string(&mut reply).is_ok() && reply.contains("running") {
            eprintln!("cu: a daemon already answers on {port}; nothing to do");
            return Ok(());
        }
    }
    cu::session::claim_owner(&data, port, cdp_port)?;
    let listener = TcpListener::bind(("127.0.0.1", port))
        .map_err(|e| format!("port {port}: {e} (is another cu instance on it?)"))?;
    let token = server::random_token();
    fs::write(
        data.join("server.json"),
        format!("{{\"port\":{port},\"token\":\"{token}\",\"daemon\":\"true\"}}\n"),
    )
    .map_err(|e| e.to_string())?;
    server::exit_on_signal(cdp_port);
    let browser = server::BrowserState::new();
    server::spawn_browser_thread(data.clone(), cdp_port, Arc::clone(&browser), policy);
    server::spawn_tab_gc(cdp_port);
    cu::park::spawn(cdp_port);
    cu::inject::spawn(&data, cdp_port);
    let vault_host = env::var("CU_VAULT_HOST")
        .ok()
        .filter(|h| !h.trim().is_empty());
    eprintln!(
        "cu daemon on http://127.0.0.1:{port}; browser DevTools on 127.0.0.1:{cdp_port}; vault at {}{}",
        data.join("vault.db").display(),
        vault_host
            .as_deref()
            .map(|h| format!("; vault host {h}"))
            .unwrap_or_default()
    );
    let state = Arc::new(server::AppState {
        data_dir: data,
        token,
        cdp_port,
        browser,
        public_host: None,
        vault_host,
        daemon: true,
    });
    server::serve(state, listener);
    Ok(())
}

/// `cu mcp`: serve the daemon's tools to an MCP client over stdio (see
/// `cu::mcp`). The client launches this process and talks JSON-RPC on its
/// stdin and stdout; every tool is one daemon request, made the way the CLI
/// makes it, and this process is the session whose tab page tools work in.
fn mcp(args: &[String]) -> Result<(), String> {
    if let Some(flag) = args.first() {
        return Err(format!("unknown option {flag}; usage: cu mcp"));
    }
    struct Daemon {
        /// Whether the daemon was brought up for the first page call.
        warmed: std::sync::atomic::AtomicBool,
    }
    impl cu::mcp::Host for Daemon {
        fn request(&self, call: &cu::mcp::Call) -> Result<(String, String), String> {
            use std::sync::atomic::Ordering;
            // The session header goes only to the canonical daemon, as with
            // the CLI. On a fresh boot nothing answers yet: bring the daemon
            // up before the first page call, or that call would land in the
            // default tab and the next one in this session's own.
            if call.session
                && daemon_config().is_none()
                && env::var_os("CU_DATA_DIR").is_none()
                && !self.warmed.swap(true, Ordering::Relaxed)
            {
                request("GET", "/v1/status", None)?;
            }
            let mut headers = Vec::new();
            if call.session && daemon_config().is_some() {
                // This process is the session: one MCP connection, one page.
                headers.push(("X-Cu-Session", std::process::id().to_string()));
                if let Some(ns) = server::pid_ns_of("self") {
                    headers.push(("X-Cu-Session-Ns", ns.to_string()));
                }
                if call.fresh {
                    headers.push(("X-Cu-Session-Fresh", "1".to_string()));
                }
            }
            request_x_lines(call.method, &call.path, call.body.as_deref(), headers)
        }
        fn login_url(&self) -> String {
            login_url()
        }
    }
    eprintln!(
        "cu mcp {}: serving the daemon's tools on stdio",
        env!("CARGO_PKG_VERSION")
    );
    let host = Arc::new(Daemon {
        warmed: std::sync::atomic::AtomicBool::new(false),
    });
    cu::mcp::serve(std::io::stdin().lock(), std::io::stdout(), host)
}

/// The first free port at or after `from` (25 candidates, then give up with
/// the original, whose bind will produce the honest error).
fn free_port_from(from: u16) -> u16 {
    for candidate in from..from.saturating_add(25) {
        if TcpListener::bind(("127.0.0.1", candidate)).is_ok() {
            return candidate;
        }
    }
    from
}

/// `cu otp`: one-time codes — hand-offs a person answers from the phone,
/// setup-QR capture, and codes minted from a stored seed.
fn otp(args: &[String], tab: Option<String>) -> Result<(), String> {
    let usage = "usage: cu otp request DOMAIN [--reason TEXT] [--from NAME] [--kind code|setup] [--wait] [--timeout S] | wait ID [--timeout S] | cancel ID | list | capture --tab T [--domain D] [--request ID] [--credential ID] [--replace] | code DOMAIN | code --credential ID";
    let action = args.first().ok_or(usage)?;
    match action.as_str() {
        "request" => {
            let domain = args
                .get(1)
                .filter(|a| !a.starts_with("--"))
                .ok_or("usage: cu otp request DOMAIN [--reason TEXT] [--from NAME] [--kind code|setup] [--wait] [--timeout S]")?;
            let mut reason = String::new();
            let mut from = String::new();
            let mut kind = "code".to_string();
            let mut wait = false;
            let mut timeout = 600.0f64;
            let mut rest = &args[2..];
            while let [flag, value, tail @ ..] = rest {
                match flag.as_str() {
                    "--reason" => {
                        reason = value.clone();
                        rest = tail;
                    }
                    "--from" => {
                        from = value.clone();
                        rest = tail;
                    }
                    "--kind" => {
                        kind = value.clone();
                        rest = tail;
                    }
                    "--timeout" => {
                        timeout = value.parse().map_err(|_| "--timeout takes seconds")?;
                        rest = tail;
                    }
                    _ => break,
                }
            }
            if rest.first().map(String::as_str) == Some("--wait") {
                wait = true;
            }
            let created = request(
                "POST",
                "/v1/vault/otp/requests",
                Some(&format!(
                    "{{\"domain\":{},\"reason\":{},\"kind\":{},\"requested_by\":{}}}",
                    server::json_string(domain),
                    server::json_string(&reason),
                    server::json_string(&kind),
                    server::json_string(&from),
                )),
            )?;
            println!("{created}");
            if wait {
                let id = server::json_string_value(&created, "id")
                    .or_else(|| server::json_number(&created, "id").map(|n| (n as i64).to_string()))
                    .ok_or("no id in reply")?;
                otp_wait(&id, timeout)?;
            }
            Ok(())
        }
        "wait" => {
            let id = args
                .get(1)
                .filter(|a| !a.starts_with("--"))
                .ok_or("usage: cu otp wait ID [--timeout S]")?;
            let mut timeout = 600.0f64;
            let mut rest = &args[2..];
            while let [flag, value, tail @ ..] = rest {
                if flag.as_str() == "--timeout" {
                    timeout = value.parse().map_err(|_| "--timeout takes seconds")?;
                    rest = tail;
                } else {
                    break;
                }
            }
            otp_wait(id, timeout)
        }
        "cancel" => {
            let id = args.get(1).ok_or("usage: cu otp cancel ID")?;
            request(
                "DELETE",
                &format!("/v1/vault/otp/requests/{id}"),
                Some("{}"),
            )
            .map(|s| println!("{s}"))
        }
        "list" => request("GET", "/v1/vault/otp/requests", None).map(|s| println!("{s}")),
        "capture" => {
            // Replacing a credential's live TOTP seed needs this explicit
            // flag - the operator's confirmation, never an inference.
            let force = args.iter().any(|a| a == "--replace");
            let cleaned: Vec<String> = args[1..]
                .iter()
                .filter(|a| a.as_str() != "--replace")
                .cloned()
                .collect();
            let mut domain = String::new();
            let mut request_id = String::new();
            let mut credential_id = String::new();
            let mut rest = &cleaned[..];
            while let [flag, value, tail @ ..] = rest {
                match flag.as_str() {
                    "--domain" => {
                        domain = value.clone();
                        rest = tail;
                    }
                    "--request" => {
                        request_id = value.clone();
                        rest = tail;
                    }
                    "--credential" => {
                        credential_id = value.clone();
                        rest = tail;
                    }
                    _ => return Err(format!("unknown option {flag}")),
                }
            }
            if request_id.is_empty() && domain.is_empty() {
                return Err("cu otp capture needs --domain D or --request ID".into());
            }
            if tab.is_none() {
                return Err(
                    "cu otp capture needs --tab T naming the tab on the service's setup page"
                        .into(),
                );
            }
            let path = if request_id.is_empty() {
                "/v1/vault/otp/capture".to_string()
            } else {
                format!("/v1/vault/otp/requests/{request_id}/capture")
            };
            let path = match &tab {
                Some(id) => format!("{path}?tab={id}"),
                None => path,
            };
            let mut fields = Vec::new();
            if force {
                fields.push("\"force\":true".to_string());
            }
            if !domain.is_empty() {
                fields.push(format!("\"domain\":{}", server::json_string(&domain)));
            }
            if !credential_id.is_empty() {
                fields.push(format!(
                    "\"credential_id\":{}",
                    server::json_string(&credential_id)
                ));
            }
            let body = format!("{{{}}}", fields.join(","));
            // The reply names the issuer and account the seed was stored
            // for; the seed itself never leaves the vault.
            request("POST", &path, Some(&body)).map(|s| println!("{s}"))
        }
        "code" => {
            let domain = args.get(1).filter(|a| !a.starts_with("--"));
            let mut credential_id = String::new();
            let mut rest = if domain.is_some() {
                &args[2..]
            } else {
                &args[1..]
            };
            while let [flag, value, tail @ ..] = rest {
                if flag.as_str() == "--credential" {
                    credential_id = value.clone();
                    rest = tail;
                } else {
                    return Err(format!("unknown option {flag}"));
                }
            }
            let body = if !credential_id.is_empty() {
                format!(
                    "{{\"credential_id\":{}}}",
                    server::json_string(&credential_id)
                )
            } else if let Some(domain) = domain {
                format!("{{\"domain\":{}}}", server::json_string(domain))
            } else {
                return Err("usage: cu otp code DOMAIN | code --credential ID".into());
            };
            request("POST", "/v1/vault/otp/code", Some(&body)).map(|s| println!("{s}"))
        }
        _ => Err(usage.into()),
    }
}

/// Park on a hand-off until the person answers, it expires or the local
/// budget runs out; the server-side wait caps each poll, so loop it.
///
/// Collection survives this process: the collect token comes from the OS
/// CSPRNG and lives - with the retrieved code, once it lands - in a 0600
/// file next to the daemon's data until the ACK is confirmed or the
/// hand-off ends. A crashed or killed wait is resumed by running
/// `cu otp wait ID` again: same token, same code, never a second owner.
/// The code is printed only after the vault confirmed the ACK (the ACK is
/// idempotent, so a lost ACK reply is just retried). The five-minute
/// collection window is the vault's delivery retention, NOT the code's
/// validity - a TOTP code lives about 30 seconds, so the answer is
/// collected and used immediately.
fn otp_wait(id: &str, timeout: f64) -> Result<(), String> {
    // The id builds a file path: mirror the server's i64 check before it
    // ever touches the filesystem.
    if id.parse::<i64>().is_err() {
        return Err("request id must be a number".into());
    }
    let deadline = Instant::now() + Duration::from_secs_f64(timeout);
    let (collect_token, mut cached_response) = match otp_collect_load(id) {
        Some((token, response)) => (token, response),
        None => {
            let token = otp_collect_token()?;
            otp_collect_save(id, &token, None)?;
            (token, None)
        }
    };
    let header = ("X-Cu-Otp-Collect-Token", collect_token.as_str());
    // The daemon answers a definitive refusal as a JSON error body (a 400);
    // a transport cut surfaces as an OS error string. Only the latter is
    // worth retrying - a refusal is terminal for this collection.
    let terminal = |e: &str| e.starts_with("{\"error\"");
    let ack = |token: &str| {
        request(
            "POST",
            &format!("/v1/vault/otp/requests/{id}/ack"),
            Some(&format!(
                "{{\"collect_token\":{}}}",
                server::json_string(token)
            )),
        )
    };
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(match &cached_response {
                Some(_) => format!(
                    "the code was retrieved but its ACK never confirmed before the local budget \
                     ran out; it stays saved at {} - rerun `cu otp wait {id}` to confirm and print it",
                    otp_collect_file(id).display(),
                ),
                None => format!("no answer after {timeout:.0}s; giving up"),
            });
        }
        // Holding the code already? Confirm the ACK and only then print.
        if let Some(response) = &cached_response {
            match ack(&collect_token) {
                Ok(_) => {
                    println!(
                        "{{\"id\":{},\"status\":\"collected\",\"response\":{}}}",
                        server::json_string(id),
                        server::json_string(response),
                    );
                    otp_collect_drop(id);
                    return Ok(());
                }
                Err(e) if terminal(&e) => {
                    return Err(format!(
                        "the vault refused the ACK (the delivery window has closed): \
                         the retrieved code was NOT confirmed and stays unprinted; \
                         its state file is {} - open a new hand-off for a fresh code",
                        otp_collect_file(id).display(),
                    ));
                }
                Err(_) => {
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
            }
        }
        // Transport errors (the claim reply lost on the wire included)
        // never kill the process: the token survives in the state file and
        // in memory, so every failure here is a bounded retry, not `?`.
        let body = match request_x(
            "GET",
            &format!("/v1/vault/otp/requests/{id}?wait={}", left.as_secs().max(1)),
            None,
            Some(header),
        ) {
            Ok(body) => body,
            Err(_) => {
                thread::sleep(Duration::from_millis(500));
                continue;
            }
        };
        match server::json_string_value(&body, "status").as_deref() {
            Some("pending") => continue,
            Some("collecting") => match server::json_string_value(&body, "response") {
                Some(response) => {
                    // Persist BEFORE the first ACK attempt: whatever happens
                    // to this process now, the code stays recoverable until
                    // the vault's delivery window closes.
                    otp_collect_save(id, &collect_token, Some(&response))?;
                    cached_response = Some(response);
                }
                None => {
                    return Err(
                        "this hand-off is being collected elsewhere (or its delivery window \
                         closed); if an earlier run of yours was collecting it, its state file \
                         is gone - wait for the vault's window to close and open a new hand-off"
                            .into(),
                    );
                }
            },
            Some("collected") => {
                // Our ACK may have landed while its reply was lost: confirm
                // idempotently; only a token match prints the cached code.
                if cached_response.is_some() {
                    match ack(&collect_token) {
                        Ok(_) => {
                            let response = cached_response.unwrap_or_default();
                            println!(
                                "{{\"id\":{},\"status\":\"collected\",\"response\":{}}}",
                                server::json_string(id),
                                server::json_string(&response),
                            );
                            otp_collect_drop(id);
                            return Ok(());
                        }
                        Err(e) if terminal(&e) => {
                            return Err(
                                "the hand-off closed and the vault refuses this collect token; \
                                 the cached code stays unprinted - open a new hand-off"
                                    .into(),
                            );
                        }
                        Err(_) => {
                            thread::sleep(Duration::from_millis(500));
                            continue;
                        }
                    }
                }
                otp_collect_drop(id);
                return Ok(());
            }
            Some(other) => {
                otp_collect_drop(id);
                return Err(format!("hand-off ended as {other}"));
            }
            None => return Err("unexpected reply from the daemon".into()),
        }
    }
}

/// The 0600 state file an in-flight collection resumes from, one per
/// hand-off, in a 0700 directory next to the daemon's data.
fn otp_collect_file(id: &str) -> PathBuf {
    let base = env::var_os("CU_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(daemon_dir);
    base.join("otp-collect").join(format!("{id}.json"))
}

/// A stale state file is never resumed: past the vault's delivery window
/// (plus margin) the code is dead anyway, so the file is deleted instead
/// of keeping a secret on disk indefinitely.
const OTP_COLLECT_STATE_TTL_SECS: u64 = 10 * 60;

/// Confined housekeeping of the collect directory: hand-off state past the
/// TTL and orphaned temp files from interrupted saves are removed. This
/// runs when a wait touches the directory - it is best-effort hygiene on
/// use, NOT a guarantee that nothing outlives the delivery window: a
/// crashed wait nobody reruns leaves its 0600 file (an expired token, a
/// dead code) until the next `cu otp` invocation.
fn otp_collect_sweep(dir: &std::path::Path) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".json") {
            let stale = fs::read_to_string(entry.path())
                .ok()
                .and_then(|body| server::json_number(&body, "saved_at"))
                .map(|at| now - at as i64 > OTP_COLLECT_STATE_TTL_SECS as i64)
                .unwrap_or(false);
            if stale {
                let _ = fs::remove_file(entry.path());
            }
        } else if name.starts_with('.') && name.contains(".tmp-") {
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| now - d.as_secs() as i64 > OTP_COLLECT_STATE_TTL_SECS as i64)
                .unwrap_or(false);
            if stale {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

fn otp_collect_load(id: &str) -> Option<(String, Option<String>)> {
    let path = otp_collect_file(id);
    if let Some(dir) = path.parent() {
        otp_collect_sweep(dir);
    }
    let body = fs::read_to_string(&path).ok()?;
    let saved_at = server::json_number(&body, "saved_at").unwrap_or(0.0) as i64;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    if now - saved_at > OTP_COLLECT_STATE_TTL_SECS as i64 {
        let _ = fs::remove_file(&path);
        return None;
    }
    let token = server::json_string_value(&body, "collect_token")?;
    let response = server::json_string_value(&body, "response");
    Some((token, response))
}

fn otp_collect_save(id: &str, token: &str, response: Option<&str>) -> Result<(), String> {
    let path = otp_collect_file(id);
    let dir = path.parent().ok_or("no collect directory")?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let response_field = match response {
        Some(r) => format!("\"response\":{}", server::json_string(r)),
        None => "\"response\":null".into(),
    };
    let body = format!(
        "{{\"collect_token\":{},\"saved_at\":{now},{response_field}}}",
        server::json_string(token)
    );
    // Atomic and symlink-safe: a fresh 0600 temp file (create_new, so an
    // existing one is never followed or truncated) renamed over the target
    // - the rename replaces whatever was there, symlink included, and the
    // final file always carries the creation-mode permissions.
    let tmp = dir.join(format!(".{id}.tmp-{}-{}", std::process::id(), now,));
    let written = (|| -> Result<(), String> {
        let mut opts = fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp).map_err(|e| e.to_string())?;
        file.write_all(body.as_bytes()).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        Ok(())
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

fn otp_collect_drop(id: &str) {
    let _ = fs::remove_file(otp_collect_file(id));
}

/// A collect token from the OS CSPRNG - never time- or pid-derived.
/// (`fs::read` on /dev/urandom would read an infinite device forever;
/// open it and read exactly the bytes needed.)
fn otp_collect_token() -> Result<String, String> {
    let mut bytes = [0u8; 24];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("CSPRNG unavailable: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// `cu vault`: the credential and session store, from the CLI.
fn vault(args: &[String], tab: Option<String>) -> Result<(), String> {
    let usage = "usage: cu vault status | sessions | session save [--tab ID] [DOMAIN] | session forget DOMAIN | creds [QUERY] | cred get ID | cred rm ID | cred add DOMAIN LABEL (fields JSON on stdin) | passwd | request DOMAIN [--reason TEXT] [--from NAME] [--wait] [--timeout S] | requests [STATUS]";
    let action = args.first().ok_or(usage)?;
    match action.as_str() {
        "status" => request("GET", "/v1/vault/status", None).map(|s| println!("{s}")),
        "sessions" => request("GET", "/v1/vault/sessions", None).map(|s| println!("{s}")),
        "session" => match args.get(1).map(String::as_str) {
            Some("save") => {
                let mut domain = None;
                for arg in args[2..].iter() {
                    if arg.as_str() != "--tab" {
                        domain = Some(arg.to_string());
                    }
                }
                let mut path = "/v1/vault/sessions/save".to_string();
                if let Some(tab) = tab {
                    path.push_str(&format!("?tab={}", url_encode(&tab)));
                }
                if let Some(domain) = domain {
                    path.push_str(&if path.contains('?') { "&" } else { "?" });
                    path.push_str(&format!("domain={}", url_encode(&domain)));
                }
                request("POST", &path, Some("{}")).map(|s| println!("{s}"))
            }
            Some("forget") => {
                let domain = args.get(2).ok_or("usage: cu vault session forget DOMAIN")?;
                request(
                    "DELETE",
                    &format!("/v1/vault/sessions/{}", url_encode(domain)),
                    Some("{}"),
                )
                .map(|s| println!("{s}"))
            }
            _ => Err(
                "usage: cu vault session save [--tab ID] [DOMAIN] | session forget DOMAIN".into(),
            ),
        },
        "creds" => {
            let query = args
                .get(1)
                .map(|q| format!("?query={}", url_encode(q)))
                .unwrap_or_default();
            request("GET", &format!("/v1/vault/credentials{query}"), None).map(|s| println!("{s}"))
        }
        "cred" => match args.get(1).map(String::as_str) {
            Some("get") => {
                let id = args.get(2).ok_or("usage: cu vault cred get ID")?;
                request("GET", &format!("/v1/vault/credentials/{id}"), None)
                    .map(|s| println!("{s}"))
            }
            Some("rm") => {
                let id = args.get(2).ok_or("usage: cu vault cred rm ID")?;
                request("DELETE", &format!("/v1/vault/credentials/{id}"), Some("{}"))
                    .map(|s| println!("{s}"))
            }
            Some("add") => {
                let domain = args.get(2).ok_or("usage: cu vault cred add DOMAIN LABEL")?;
                let label = args.get(3).ok_or("usage: cu vault cred add DOMAIN LABEL")?;
                let mut fields = String::new();
                std::io::stdin()
                    .read_to_string(&mut fields)
                    .map_err(|e| e.to_string())?;
                let fields = fields.trim();
                if !fields.starts_with('[') {
                    return Err("fields must be a JSON array on stdin".into());
                }
                request(
                    "POST",
                    "/v1/vault/credentials",
                    Some(&format!(
                        "{{\"domain\":{},\"label\":{},\"fields\":{fields}}}",
                        server::json_string(domain),
                        server::json_string(label)
                    )),
                )
                .map(|s| println!("{s}"))
            }
            _ => Err("usage: cu vault cred get ID | rm ID | add DOMAIN LABEL".into()),
        },
        "requests" => {
            let status = args.get(1).map(|s| format!("?status={}", url_encode(s)));
            let path = match status {
                Some(q) => format!("/v1/vault/requests{q}"),
                None => "/v1/vault/requests".to_string(),
            };
            request("GET", &path, None).map(|s| println!("{s}"))
        }
        "request" => {
            let domain = args
                .get(1)
                .filter(|a| !a.starts_with("--"))
                .ok_or("usage: cu vault request DOMAIN [--reason TEXT] [--from NAME] [--wait] [--timeout S]")?;
            let mut reason = String::new();
            let mut from = String::new();
            let mut wait = false;
            let mut timeout = 600.0f64;
            let mut rest = &args[2..];
            while let [flag, value, tail @ ..] = rest {
                match flag.as_str() {
                    "--reason" => {
                        reason = value.clone();
                        rest = tail;
                    }
                    "--from" => {
                        from = value.clone();
                        rest = tail;
                    }
                    "--timeout" => {
                        timeout = value.parse().map_err(|_| "--timeout takes seconds")?;
                        rest = tail;
                    }
                    _ => break,
                }
            }
            if rest.first().map(String::as_str) == Some("--wait") {
                wait = true;
            }
            let created = request(
                "POST",
                "/v1/vault/requests",
                Some(&format!(
                    "{{\"domain\":{},\"reason\":{},\"requested_by\":{}}}",
                    server::json_string(domain),
                    server::json_string(&reason),
                    server::json_string(&from)
                )),
            )?;
            let id = server::json_value(&created, "id")
                .and_then(|v| v.parse::<i64>().ok())
                .ok_or("daemon did not return a request id")?;
            println!("{created}");
            if !wait {
                return Ok(());
            }
            // Poll until a person decides (or the request expires): what
            // comes back on approval is the credential with its values —
            // the only path a secret ever takes to an agent.
            let deadline = std::time::Instant::now() + Duration::from_secs_f64(timeout);
            loop {
                if std::time::Instant::now() > deadline {
                    return Err(format!("request {id} is still pending after {timeout:.0}s"));
                }
                thread::sleep(Duration::from_secs(2));
                let body = request("GET", &format!("/v1/vault/requests/{id}"), None)?;
                match server::json_string_value(&body, "status")
                    .unwrap_or_default()
                    .as_str()
                {
                    "approved" => {
                        println!("{body}");
                        return Ok(());
                    }
                    "denied" | "expired" => {
                        println!("{body}");
                        let status = server::json_string_value(&body, "status").unwrap_or_default();
                        return Err(format!("request {id} was {status}"));
                    }
                    _ => continue,
                }
            }
        }
        "passwd" => {
            eprint!("new master password: ");
            let mut new = String::new();
            std::io::stdin()
                .read_line(&mut new)
                .map_err(|e| e.to_string())?;
            let new = new.trim().to_string();
            if new.len() < 8 {
                return Err("the master password must be at least 8 characters".into());
            }
            eprint!("old master password (empty on first run): ");
            let mut old = String::new();
            std::io::stdin()
                .read_line(&mut old)
                .map_err(|e| e.to_string())?;
            request(
                "POST",
                "/v1/vault/passwd",
                Some(&format!(
                    "{{\"old\":{},\"new\":{}}}",
                    server::json_string(old.trim()),
                    server::json_string(&new)
                )),
            )
            .map(|s| println!("{s}"))
        }
        _ => Err(usage.into()),
    }
}

#[cfg(test)]
mod tests {
    use cu::server::*;

    #[test]
    fn json_values_are_extracted() {
        assert_eq!(
            json_value(r#"{"url":"https://example.test"}"#, "url").as_deref(),
            Some("https://example.test")
        );
    }
    #[test]
    fn login_page_has_password_input_but_no_value() {
        assert!(login_page().contains("type=password"));
        assert!(!login_page().contains("password="));
    }
    #[test]
    fn base64_decodes_png_prefix() {
        assert_eq!(decode_base64("iVBORw0KGgo=").unwrap(), b"\x89PNG\r\n\x1a\n");
    }
    #[test]
    fn names_cannot_escape_profile_directory() {
        assert!(!valid_name("../secrets"));
        assert!(valid_name("work_1"));
    }
}

/// `cu console`: the page's console output, filtered by level.
/// `cu dialog`: the tab's JavaScript dialogs. Without arguments, the one
/// waiting for an answer (if any), the policy and the log; `accept [TEXT]`
/// and `dismiss` answer a dialog the policy left open (`manual`); `policy
/// SPEC` sets the tab's own policy (`confirm=manual`, `all=accept`,
/// `default` for the daemon's).
fn dialog_cmd(args: &[String], on_tab: &dyn Fn(&str) -> String) -> Result<(), String> {
    const USAGE: &str = "usage: cu dialog [accept [TEXT] | dismiss | policy [KIND=accept|dismiss|manual,... | default]]";
    let reply = match args.first().map(String::as_str) {
        None => page_request("GET", &on_tab("/v1/dialog"), None)?,
        Some("accept") => {
            let body = match args.get(1) {
                Some(text) => format!("{{\"text\":{}}}", server::json_string(text)),
                None => "{}".to_string(),
            };
            page_request("POST", &on_tab("/v1/dialog/accept"), Some(&body))?
        }
        Some("dismiss") => page_request("POST", &on_tab("/v1/dialog/dismiss"), Some("{}"))?,
        Some("policy") => match args.get(1) {
            None => page_request("GET", &on_tab("/v1/dialog"), None)?,
            Some(spec) => page_request(
                "POST",
                &on_tab("/v1/dialog/policy"),
                Some(&format!("{{\"policy\":{}}}", server::json_string(spec))),
            )?,
        },
        Some(other) => return Err(format!("unknown dialog command {other}; {USAGE}")),
    };
    println!("{reply}");
    Ok(())
}

/// `cu wait (--text T | --selector CSS | --url PART) [--gone] [--timeout S]`,
/// or `cu wait MS`: one `wait` action (see `cu act`), so the reply is an
/// action's reply -- the snapshot of the page as it is once the wait is over.
fn wait_cmd(args: &[String], on_tab: &dyn Fn(&str) -> String) -> Result<(), String> {
    wait_cmd_inner(args, on_tab)
}

/// cu viewport W H [--mobile|--desktop] [--dpr F] [--portrait|--landscape],
/// cu viewport off: an emulate step of its own. The tab's keeper holds the
/// viewport, so it stays through navigations, clicks, typing and captures
/// until it is turned off (see the daemon's emulation module).
fn viewport_cmd(args: &[String], on_tab: &dyn Fn(&str) -> String) -> Result<(), String> {
    let usage = "usage: cu viewport W H [--mobile|--desktop] [--dpr F] [--portrait|--landscape]  |  cu viewport off";
    let step = if matches!(args.first().map(String::as_str), Some("off" | "desktop")) {
        "{\"do\":\"emulate\",\"mode\":\"desktop\"}".to_string()
    } else {
        let side = |i: usize| -> Result<u32, String> {
            args.get(i)
                .and_then(|v| v.parse::<u32>().ok())
                .ok_or_else(|| usage.to_string())
        };
        let (width, height) = (side(0)?, side(1)?);
        let mut fields = vec![
            "\"do\":\"emulate\"".to_string(),
            "\"mode\":\"custom\"".to_string(),
            format!("\"width\":{width}"),
            format!("\"height\":{height}"),
        ];
        let mut it = args[2..].iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--mobile" => fields.push("\"mobile\":true".into()),
                "--desktop" => fields.push("\"mobile\":false".into()),
                "--portrait" | "--landscape" => {
                    fields.push(format!("\"orientation\":\"{}\"", &a[2..]))
                }
                "--dpr" => {
                    let dpr = it
                        .next()
                        .and_then(|v| v.parse::<f64>().ok())
                        .ok_or_else(|| usage.to_string())?;
                    fields.push(format!("\"scale\":{dpr}"));
                }
                _ => return Err(usage.into()),
            }
        }
        format!("{{{}}}", fields.join(","))
    };
    page_request(
        "POST",
        &on_tab("/v1/act"),
        Some(&format!("{{\"actions\":[{step}],\"snapshot\":false}}")),
    )
    .map(|s| println!("{s}"))
}

fn wait_cmd_inner(args: &[String], on_tab: &dyn Fn(&str) -> String) -> Result<(), String> {
    let usage = "usage: cu wait (--text TEXT | --selector CSS | --url PART) [--gone] [--timeout S]  |  cu wait MS";
    let mut fields: Vec<String> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--text" | "--selector" | "--url" => fields.push(format!(
                "{}:{}",
                server::json_string(&a[2..]),
                server::json_string(it.next().ok_or(usage)?)
            )),
            "--gone" => fields.push("\"gone\":true".into()),
            "--timeout" => {
                let seconds: f64 = it
                    .next()
                    .and_then(|s| s.parse().ok())
                    .ok_or("--timeout takes seconds")?;
                fields.push(format!("\"timeout\":{seconds}"));
            }
            ms if ms.parse::<u64>().is_ok() => fields.push(format!("\"ms\":{ms}")),
            other => return Err(format!("unknown option {other}; {usage}")),
        }
    }
    if fields.is_empty() {
        return Err(usage.into());
    }
    page_request(
        "POST",
        &on_tab("/v1/act"),
        Some(&format!(
            "{{\"actions\":[{{\"do\":\"wait\",{}}}]}}",
            fields.join(",")
        )),
    )
    .map(|s| println!("{s}"))
}

/// `cu net [--grep TEXT] [--failed] [--since N] [--limit N] [--json]`: the
/// fetch and XHR requests the page made.
fn net_cmd(args: &[String], on_tab: &dyn Fn(&str) -> String) -> Result<(), String> {
    let usage = "usage: cu net [--grep TEXT] [--failed] [--since N] [--limit N] [--json]";
    let (mut grep, mut limit, mut since) = (String::new(), String::new(), String::new());
    let (mut failed, mut json) = (false, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--grep" | "-g" => grep = it.next().ok_or(usage)?.clone(),
            "--limit" | "-n" => limit = it.next().ok_or(usage)?.clone(),
            "--since" => since = it.next().ok_or(usage)?.clone(),
            "--failed" => failed = true,
            "--json" => json = true,
            other => return Err(format!("unknown option {other}; {usage}")),
        }
    }
    let enc = |s: &str| {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    };
    let mut q = format!(
        "grep={}&limit={}&since={}",
        enc(&grep),
        enc(&limit),
        enc(&since)
    );
    if failed {
        q.push_str("&failed=1");
    }
    if !json {
        q.push_str("&format=text");
    }
    page_request("GET", &on_tab(&format!("/v1/net?{q}")), None)
        .map(|s| println!("{}", s.trim_end()))
}

fn console_cmd(args: &[String], on_tab: &dyn Fn(&str) -> String) -> Result<(), String> {
    let usage = "usage: cu console [--level L[,L]|warn+|all] [--grep TEXT] [--limit N] [--since N] [--clear] [--json]";
    let (mut level, mut grep, mut limit, mut since) =
        (String::new(), String::new(), String::new(), String::new());
    let (mut clear, mut json) = (false, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--level" | "-l" => level = it.next().ok_or(usage)?.clone(),
            "--grep" | "-g" => grep = it.next().ok_or(usage)?.clone(),
            "--limit" | "-n" => limit = it.next().ok_or(usage)?.clone(),
            "--since" => since = it.next().ok_or(usage)?.clone(),
            "--clear" => clear = true,
            "--json" => json = true,
            other => return Err(format!("unknown option {other}; {usage}")),
        }
    }
    let enc = |s: &str| {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b',' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    };
    let mut q = format!(
        "level={}&grep={}&limit={}&since={}",
        enc(&level),
        enc(&grep),
        enc(&limit),
        enc(&since)
    );
    if clear {
        q.push_str("&clear=1");
    }
    if !json {
        q.push_str("&format=text");
    }
    page_request("GET", &on_tab(&format!("/v1/console?{q}")), None)
        .map(|s| println!("{}", s.trim_end()))
}

/// `cu inject add NAME --match GLOB (--file F | --js CODE) [--retry-ms N]
/// [--keep-open URL]`, `list`, `rm NAME`, `run NAME`: scripts the daemon
/// keeps injected into every matching tab (see `cu::inject`).
fn inject_cmd(args: &[String]) -> Result<(), String> {
    const USAGE: &str = "usage: cu inject add NAME --match GLOB (--file F | --js CODE) [--retry-ms N] [--keep-open URL] | list | rm NAME | run NAME";
    let name = || args.get(1).cloned().ok_or(USAGE.to_string());
    let body = |name: &str| format!("{{\"name\":{}}}", server::json_string(name));
    let reply = match args.first().map(String::as_str) {
        None | Some("list") => request("GET", "/v1/inject", None)?,
        Some("rm") => request("POST", "/v1/inject/rm", Some(&body(&name()?)))?,
        Some("run") => request("POST", "/v1/inject/run", Some(&body(&name()?)))?,
        Some("add") => {
            let name = name()?;
            let (mut matcher, mut js, mut retry, mut keep) =
                (String::new(), String::new(), 0u64, String::new());
            let mut it = args[2..].iter();
            while let Some(flag) = it.next() {
                let value = it.next().ok_or(USAGE)?;
                match flag.as_str() {
                    "--match" => matcher = value.clone(),
                    "--js" => js = value.clone(),
                    "--file" => {
                        js = fs::read_to_string(value).map_err(|e| format!("{value}: {e}"))?
                    }
                    "--retry-ms" => retry = value.parse().map_err(|_| USAGE)?,
                    "--keep-open" => keep = value.clone(),
                    _ => return Err(USAGE.into()),
                }
            }
            if matcher.is_empty() || js.is_empty() {
                return Err(USAGE.into());
            }
            let body = format!(
                "{{\"name\":{},\"match\":{},\"js\":{},\"retry_ms\":{retry},\"keep_open\":{}}}",
                server::json_string(&name),
                server::json_string(&matcher),
                server::json_string(&js),
                server::json_string(&keep)
            );
            request("POST", "/v1/inject", Some(&body))?
        }
        Some(_) => return Err(USAGE.into()),
    };
    println!("{reply}");
    Ok(())
}

/// `cu grant add NAME --origin O --permission P[,P]`, `list`, `rm NAME`:
/// permissions the daemon keeps granted (see `cu::grant`).
fn grant_cmd(args: &[String]) -> Result<(), String> {
    const USAGE: &str =
        "usage: cu grant add NAME --origin ORIGIN --permission P[,P] | list | rm NAME";
    let name = || args.get(1).cloned().ok_or(USAGE.to_string());
    let reply = match args.first().map(String::as_str) {
        None | Some("list") => request("GET", "/v1/grant", None)?,
        Some("rm") => request(
            "POST",
            "/v1/grant/rm",
            Some(&format!("{{\"name\":{}}}", server::json_string(&name()?))),
        )?,
        Some("add") => {
            let name = name()?;
            let (mut origin, mut perms) = (String::new(), String::new());
            let mut it = args[2..].iter();
            while let Some(flag) = it.next() {
                let value = it.next().ok_or(USAGE)?;
                match flag.as_str() {
                    "--origin" => origin = value.clone(),
                    "--permission" | "--permissions" => perms = value.clone(),
                    _ => return Err(USAGE.into()),
                }
            }
            let body = format!(
                "{{\"name\":{},\"origin\":{},\"permissions\":{}}}",
                server::json_string(&name),
                server::json_string(&origin),
                server::json_string(&perms)
            );
            request("POST", "/v1/grant", Some(&body))?
        }
        Some(_) => return Err(USAGE.into()),
    };
    println!("{reply}");
    Ok(())
}
