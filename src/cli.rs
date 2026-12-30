//! Human commands. Every read and the one write go through the socket.
//! A missing or refused socket starts `keel serve` once; it does not open SQLite.

use std::env;
use std::fs::{self, File};
use std::io::{self, IsTerminal, Read};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::{self, Config};
use crate::daemon::{self, ITEM_STATES};
use crate::db::{self, Error, Result};
use crate::http;

pub fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("-h" | "--help" | "help") => {
            println!("{}", usage());
            return Ok(());
        }
        Some("-V" | "--version" | "version") => {
            print_version();
            return Ok(());
        }
        _ => {}
    }
    let config = config::load()?;
    dispatch(&config, &args)
}

fn print_version() {
    let sha = option_env!("KEEL_GIT_SHA").unwrap_or("");
    let sha = if sha.is_empty() {
        String::new()
    } else {
        format!(" ({sha})")
    };
    println!(
        "keel {}{sha} (wire v{}, schema v{})",
        env!("CARGO_PKG_VERSION"),
        keel_wire::VERSION,
        db::USER_VERSION
    );
}

pub(crate) fn dispatch(config: &Config, args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        None => {
            eprintln!("{}", usage());
            Err(Error::Invalid("missing command".into()))
        }
        Some("-h" | "--help" | "help") => {
            println!("{}", usage());
            Ok(())
        }
        Some("-V" | "--version" | "version") => {
            print_version();
            Ok(())
        }
        Some("serve") => {
            if args.len() != 1 {
                return Err(Error::Invalid("serve takes no arguments".into()));
            }
            let stop = std::sync::atomic::AtomicBool::new(false);
            daemon::serve(config, &stop)
        }
        Some("add") => add(config, &args[1..]),
        Some("inbox") => {
            no_args("inbox", args)?;
            list(config, Some("inbox"))
        }
        Some("list") => list(config, parse_state(&args[1..])?),
        Some("show") => {
            let id = one_id("show", args)?;
            let item = get_item(config, id)?;
            print!("{}", render_show(&item));
            Ok(())
        }
        Some("url") => {
            if wants_board("url", args)? {
                println!("{}", config.board_url());
                return Ok(());
            }
            let id = one_id("url", args)?;
            let item = get_item(config, id)?;
            println!("{}", item["card_url"].as_str().unwrap_or(""));
            Ok(())
        }
        Some("open") => {
            if wants_board("open", args)? {
                return launch(&config.board_url());
            }
            let id = one_id("open", args)?;
            let item = get_item(config, id)?;
            let url = item["card_url"].as_str().unwrap_or("").to_string();
            launch(&url)
        }
        Some("status") => {
            no_args("status", args)?;
            let status = daemon_json(config, "GET", "/v1/status", None)?;
            print!("{}", render_status(&status));
            Ok(())
        }
        Some("doctor") => {
            no_args("doctor", args)?;
            // Status uses 5s. Doctor also walks a bounded first-parent history
            // and the artifact root, so this request gets a budget that covers
            // that walk instead of sharing the short one.
            let body =
                daemon_json_timeout(config, "GET", "/v1/doctor", None, Duration::from_secs(30))?;
            if let Some(lines) = body.get("lines").and_then(Value::as_array) {
                for line in lines {
                    println!("{}", line.as_str().unwrap_or(""));
                }
            }
            Ok(())
        }
        Some("restore") => restore_cmd(config, &args[1..]),
        Some("tui") => {
            let options = tui_options(config, &args[1..])?;
            crate::tui::run(config, options)
        }
        Some("cal") => cal_cmd(config, &args[1..]),
        Some("artifact") => artifact_cmd(config, &args[1..]),
        Some("claim") => claim_cmd(config, &args[1..]),
        Some("run") => run_cmd(config, &args[1..]),
        Some("permit") => permit_cmd(config, &args[1..]),
        Some("answer") => answer_cmd(config, &args[1..]),
        Some("ask-hook") => ask_hook_cmd(config, &args[1..]),
        Some("heartbeat") => heartbeat_cmd(config, &args[1..]),
        Some("release") => release_cmd(config, &args[1..]),
        Some("note") => note_cmd(config, &args[1..]),
        Some("waive") => waive_cmd(config, &args[1..]),
        Some("submit") => submit_cmd(config, &args[1..]),
        Some("approve") => approve_cmd(config, &args[1..]),
        Some("drop") => drop_cmd(config, &args[1..]),
        Some("reopen") => reopen_cmd(config, &args[1..]),
        Some("plan") => plan_cmd(config, &args[1..]),
        Some("pr") => pr_cmd(config, &args[1..]),
        Some("project") => project_cmd(config, &args[1..]),
        Some("accept") => accept_cmd(config, &args[1..]),
        Some("reject") => reject_cmd(config, &args[1..]),
        Some("retry") => retry_cmd(config, &args[1..]),
        Some("retry-needs") => retry_needs_cmd(config, &args[1..]),
        Some("pair") => pair_cmd(config, &args[1..]),
        Some("merge") => merge_cmd(config, &args[1..]),
        Some("message") => message_cmd(config, &args[1..]),
        Some("send") => send_cmd(config, &args[1..]),
        Some("discard") => discard_cmd(config, &args[1..]),
        Some("mcp") => {
            let orchestrator = match args.len() {
                1 => false,
                3 if args[1] == "--mode" && args[2] == "orchestrator" => true,
                _ => {
                    return Err(Error::Invalid(
                        "usage: keel mcp [--mode orchestrator]".into(),
                    ));
                }
            };
            crate::mcp::serve(config, orchestrator)
        }
        Some(other) => {
            eprintln!("{}", usage());
            Err(Error::Invalid(format!("unknown command {other}")))
        }
    }
}

fn usage() -> &'static str {
    "\
usage:
  keel serve
  keel --version
  keel status
  keel doctor
  keel restore [--from PATH] --yes
  keel tui [--wire tls://HOST:PORT] [--token TOKEN] [--token-file PATH] [--local]
  keel add [--repo PATH] [--branch NAME] [--body TEXT] [--adapter grok|claude] [--source NAME] [--external-id ID] [--kind code|ops] [--drop TEXT] [--link URL] [--reply-to JSON] [--project NAME] TITLE
  keel cal add [--date YYYY-MM-DD] [--kind task|release|event|milestone|other] [--time HH:MM] [--end HH:MM] [--body TEXT] [--meta JSON] [--done] TITLE
  keel cal list [--from YYYY-MM-DD] [--to YYYY-MM-DD] [--json]
  keel cal show ID
  keel cal done ID [--undo]
  keel cal rm ID
  keel cal link ENTRY_ID ITEM_ID
  keel cal unlink ENTRY_ID ITEM_ID
  keel artifact put SLUG PATH|- [--title T] [--entry FILE] [--item ID] [--sandbox strict|interactive] [--note TEXT]
  keel artifact list [--item ID] [--json]
  keel artifact show ID_OR_SLUG
  keel artifact url ID_OR_SLUG [--rev N]
  keel artifact open ID_OR_SLUG
  keel artifact link ID_OR_SLUG ITEM_ID
  keel artifact unlink ID_OR_SLUG ITEM_ID
  keel artifact rm ID_OR_SLUG
  keel artifact import DIR [--sandbox strict|interactive] [--skip NAME]... [--prefix P]
  keel inbox
  keel list [--state STATE]
  keel show ID
  keel url ID
  keel url --board
  keel open ID
  keel open --board
  keel claim ID --role plan|revise|implement|review|prepare|apply
  keel run ID --role plan|revise|implement|review|prepare|apply [--adapter fake|grok|claude]
  keel permit ID [--once|--deny|--always]
  keel answer ID [--option LABEL]... [--notes TEXT]
  keel ask-hook --id ID | --session NAME
  keel heartbeat ID --token TOKEN
  keel release ID [--force]
  keel note ID TEXT
  keel waive ID POINT
  keel submit ID --token TOKEN [--file PATH]
  keel approve ID --base SHA
  keel drop ID [--force]
  keel reopen ID
  keel plan ID
  keel pr ID URL
  keel project list|check
  keel project show NAME [--json]
  keel project set ID NAME|--clear
  keel accept ID
  keel reject ID TEXT
  keel retry ID
  keel retry-needs ID
  keel pair [--json] [--rotate]
  keel merge ID [--continue|--abort]
  keel message ID --text TEXT [--to JSON] [--mention ID:NAME]... [--mention-id ID --mention-name NAME]
  keel send MSG
  keel discard MSG
  keel mcp [--mode orchestrator]"
}

fn no_args(cmd: &str, args: &[String]) -> Result<()> {
    if args.len() != 1 {
        return Err(Error::Invalid(format!("{cmd} takes no arguments")));
    }
    Ok(())
}

fn wants_board(cmd: &str, args: &[String]) -> Result<bool> {
    if !args.iter().any(|arg| arg == "--board") {
        return Ok(false);
    }
    if args.len() != 2 {
        return Err(Error::Invalid(format!(
            "{cmd} --board does not take an item id"
        )));
    }
    Ok(true)
}

fn launch(url: &str) -> Result<()> {
    println!("{url}");
    launch_url(url)
}

fn one_id<'a>(cmd: &str, args: &'a [String]) -> Result<&'a str> {
    if args.len() != 2 {
        return Err(Error::Invalid(format!("{cmd} takes an item id")));
    }
    Ok(&args[1])
}

fn parse_state(args: &[String]) -> Result<Option<&str>> {
    if args.is_empty() {
        return Ok(None);
    }
    if args.len() == 2 && args[0] == "--state" {
        return Ok(Some(args[1].as_str()));
    }
    if args.len() == 1 {
        if let Some(value) = args[0].strip_prefix("--state=") {
            if value.is_empty() {
                return Err(Error::Invalid("missing state".into()));
            }
            return Ok(Some(value));
        }
    }
    Err(Error::Invalid("usage: keel list [--state STATE]".into()))
}

fn add(config: &Config, args: &[String]) -> Result<()> {
    let mut repo = None;
    let mut branch = None;
    let mut body = None;
    let mut adapter = None;
    let mut source = None;
    let mut external_id = None;
    let mut kind = None;
    let mut drop_reason = None;
    let mut link = None;
    let mut reply_to = None;
    let mut project = None;
    let mut project_set = false;
    let mut title = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--repo" | "--branch" | "--body" | "--adapter" | "--source" | "--external-id"
            | "--kind" | "--drop" | "--link" | "--reply-to" | "--project" => {
                let flag = arg.as_str();
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| Error::Invalid(format!("missing value for {flag}")))?;
                match flag {
                    "--repo" => repo = Some(value.clone()),
                    "--branch" => branch = Some(value.clone()),
                    "--adapter" => adapter = Some(value.clone()),
                    "--source" => source = Some(value.clone()),
                    "--external-id" => external_id = Some(value.clone()),
                    "--kind" => kind = Some(value.clone()),
                    "--drop" => drop_reason = Some(value.clone()),
                    "--link" => link = Some(value.clone()),
                    "--reply-to" => reply_to = Some(value.clone()),
                    "--project" => {
                        project_set = true;
                        project = Some(value.clone());
                    }
                    _ => body = Some(value.clone()),
                }
            }
            s if s.starts_with("--repo=") => repo = Some(s["--repo=".len()..].to_string()),
            s if s.starts_with("--branch=") => branch = Some(s["--branch=".len()..].to_string()),
            s if s.starts_with("--body=") => body = Some(s["--body=".len()..].to_string()),
            s if s.starts_with("--adapter=") => adapter = Some(s["--adapter=".len()..].to_string()),
            s if s.starts_with("--source=") => source = Some(s["--source=".len()..].to_string()),
            s if s.starts_with("--external-id=") => {
                external_id = Some(s["--external-id=".len()..].to_string())
            }
            s if s.starts_with("--kind=") => kind = Some(s["--kind=".len()..].to_string()),
            s if s.starts_with("--drop=") => drop_reason = Some(s["--drop=".len()..].to_string()),
            s if s.starts_with("--link=") => link = Some(s["--link=".len()..].to_string()),
            s if s.starts_with("--reply-to=") => {
                reply_to = Some(s["--reply-to=".len()..].to_string())
            }
            s if s.starts_with("--project=") => {
                project_set = true;
                project = Some(s["--project=".len()..].to_string());
            }
            s if s.starts_with('-') => {
                return Err(Error::Invalid(format!("unknown flag {s}")));
            }
            s => {
                if title.is_some() {
                    return Err(Error::Invalid("unexpected extra argument".into()));
                }
                title = Some(s.to_string());
            }
        }
        i += 1;
    }
    let title = title.ok_or_else(|| Error::Invalid("missing title".into()))?;
    let body = match body {
        Some(body) => body,
        None if io::stdin().is_terminal() => String::new(),
        None => read_stdin_body()?,
    };
    let reply_to = match reply_to {
        None => serde_json::Value::Null,
        Some(text) => serde_json::from_str(&text)
            .map_err(|err| Error::Invalid(format!("reply-to is not JSON: {err}")))?,
    };
    let mut payload = json!({
        "source": source.unwrap_or_else(|| "cli".into()),
        "external_id": external_id,
        "title": title,
        "body": body,
        "repo": repo,
        "target_branch": branch,
        "adapter": adapter,
        "kind": kind.unwrap_or_else(|| "code".into()),
        "drop_reason": drop_reason,
        "link": link,
        "reply_to": reply_to,
    });
    if project_set {
        payload["project"] = json!(project.unwrap_or_default());
    }
    let created = daemon_json(
        config,
        "POST",
        "/v1/items",
        Some(payload.to_string().into_bytes()),
    )?;
    println!("{}", created["id"].as_str().unwrap_or(""));
    println!("{}", created["card_url"].as_str().unwrap_or(""));
    if let Some(warning) = created["warning"].as_str() {
        eprintln!("warning: {warning}");
    }
    Ok(())
}

fn read_stdin_body() -> Result<String> {
    let mut buf = Vec::new();
    let mut stdin = io::stdin();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stdin.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        if buf.len() + n > 32 * 1024 {
            return Err(Error::Invalid("body exceeds 32 KiB".into()));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    String::from_utf8(buf).map_err(|_| Error::Invalid("body is not utf-8".into()))
}

fn claim_cmd(config: &Config, args: &[String]) -> Result<()> {
    let (id, role, adapter, worker) = parse_role_flags(args)?;
    let role = crate::claim::parse_role(&role)?;
    let resolved = resolve(config, &id)?;
    let kind = resolved["kind"].as_str().unwrap_or("");
    let full_id = resolved["id"].as_str().unwrap_or("");
    let path = claim_path(role, kind, full_id)?;
    let mut payload = json!({
        "role": role.as_str(),
        "adapter": adapter.unwrap_or_else(|| "cli".into()),
    });
    if let Some(worker) = worker {
        payload["worker_id"] = json!(worker);
    }
    let claimed = daemon_json(
        config,
        "POST",
        &path,
        Some(payload.to_string().into_bytes()),
    )?;
    println!("{}", claimed["id"].as_str().unwrap_or(full_id));
    println!("{}", claimed["claim_token"].as_str().unwrap_or(""));
    println!("{}", claimed["prompt_path"].as_str().unwrap_or(""));
    Ok(())
}

fn cal_cmd(config: &Config, args: &[String]) -> Result<()> {
    let Some(command) = args.first().map(String::as_str) else {
        return Err(Error::Invalid(
            "usage: keel cal add|list|show|done|rm|link|unlink".into(),
        ));
    };
    match command {
        "add" => cal_add(config, &args[1..]),
        "list" => cal_list(config, &args[1..]),
        "show" => cal_show(config, &args[1..]),
        "done" => cal_done(config, &args[1..]),
        "rm" => cal_rm(config, &args[1..]),
        "link" => cal_link(config, &args[1..], true),
        "unlink" => cal_link(config, &args[1..], false),
        other => Err(Error::Invalid(format!("unknown cal command {other}"))),
    }
}

fn cal_value(args: &[String], index: &mut usize, flag: &str) -> Result<String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| Error::Invalid(format!("missing value for {flag}")))
}

fn cal_minutes(text: &str) -> Result<u16> {
    let (hour, minute) = text
        .split_once(':')
        .ok_or_else(|| Error::Invalid("time must be HH:MM".into()))?;
    let hour = hour
        .parse::<u16>()
        .map_err(|_| Error::Invalid("time must be HH:MM".into()))?;
    let minute = minute
        .parse::<u16>()
        .map_err(|_| Error::Invalid("time must be HH:MM".into()))?;
    if hour > 23 || minute > 59 {
        return Err(Error::Invalid("time must be HH:MM".into()));
    }
    Ok(hour * 60 + minute)
}

fn cal_add(config: &Config, args: &[String]) -> Result<()> {
    let mut date = crate::calendar::today().to_string();
    let mut kind = "task".to_string();
    let mut start_min = None;
    let mut end_min = None;
    let mut body = String::new();
    let mut meta = "{}".to_string();
    let mut done = false;
    let mut title = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--date" => date = cal_value(args, &mut index, "--date")?,
            "--kind" => kind = cal_value(args, &mut index, "--kind")?,
            "--time" => start_min = Some(cal_minutes(&cal_value(args, &mut index, "--time")?)?),
            "--end" => end_min = Some(cal_minutes(&cal_value(args, &mut index, "--end")?)?),
            "--body" => body = cal_value(args, &mut index, "--body")?,
            "--meta" => meta = cal_value(args, &mut index, "--meta")?,
            "--done" => done = true,
            flag if flag.starts_with('-') => {
                return Err(Error::Invalid(format!("unknown flag {flag}")));
            }
            value => {
                if title.is_some() {
                    return Err(Error::Invalid("title is one argument".into()));
                }
                title = Some(value.to_string());
            }
        }
        index += 1;
    }
    let title = title.ok_or_else(|| Error::Invalid("title is required".into()))?;
    let draft = json!({
        "kind": kind,
        "title": title,
        "body": body,
        "date": date,
        "start_min": start_min,
        "end_min": end_min,
        "done": done,
        "meta": meta,
    });
    let created = daemon_json(
        config,
        "POST",
        "/v1/calendar",
        Some(draft.to_string().into_bytes()),
    )?;
    println!("{}", created["id"].as_str().unwrap_or(""));
    Ok(())
}

fn cal_range(args: &[String]) -> Result<(String, String, bool)> {
    let today = crate::calendar::today();
    let mut from = format!("{:04}-{:02}-01", today.year, today.month);
    let mut to = format!(
        "{:04}-{:02}-{:02}",
        today.year,
        today.month,
        crate::calendar::days_in_month(today.year, today.month)
    );
    let mut json = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--from" => from = cal_value(args, &mut index, "--from")?,
            "--to" => to = cal_value(args, &mut index, "--to")?,
            "--json" => json = true,
            flag => return Err(Error::Invalid(format!("unknown flag {flag}"))),
        }
        index += 1;
    }
    Ok((from, to, json))
}

fn cal_list(config: &Config, args: &[String]) -> Result<()> {
    let (from, to, json) = cal_range(args)?;
    let path = format!(
        "/v1/calendar?from={}&to={}",
        url_encode(&from),
        url_encode(&to)
    );
    let entries = daemon_json(config, "GET", &path, None)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&entries).unwrap_or_default());
        return Ok(());
    }
    let Some(rows) = entries.as_array() else {
        return Ok(());
    };
    if rows.is_empty() {
        println!("no entries");
        return Ok(());
    }
    for entry in rows {
        let date = entry["date"].as_str().unwrap_or("");
        let kind = entry["kind"].as_str().unwrap_or("");
        let title = entry["title"].as_str().unwrap_or("");
        let id = entry["id"].as_str().unwrap_or("");
        let done = entry["done"].as_bool().unwrap_or(false);
        let time = entry["start_min"]
            .as_u64()
            .map(|minutes| format!("{:02}:{:02}", minutes / 60, minutes % 60))
            .unwrap_or_default();
        println!(
            "{date}  {time:>5}  [{}] {kind:<9} {title}  {id}",
            if done { "x" } else { " " }
        );
        if let Some(links) = entry["links"].as_array() {
            for link in links {
                println!(
                    "    -> {} {} ({})",
                    link["item_id"].as_str().unwrap_or(""),
                    link["title"].as_str().unwrap_or(""),
                    link["state"].as_str().unwrap_or("")
                );
            }
        }
    }
    Ok(())
}

fn cal_show(config: &Config, args: &[String]) -> Result<()> {
    if args.len() != 1 {
        return Err(Error::Invalid("usage: keel cal show ID".into()));
    }
    let entry = daemon_json(
        config,
        "GET",
        &format!("/v1/calendar/{}", url_encode(&args[0])),
        None,
    )?;
    println!("{}", serde_json::to_string_pretty(&entry).unwrap_or_default());
    Ok(())
}

fn cal_done(config: &Config, args: &[String]) -> Result<()> {
    let mut id = None;
    let mut done = true;
    for arg in args {
        if arg == "--undo" {
            done = false;
        } else if id.is_some() {
            return Err(Error::Invalid("usage: keel cal done ID [--undo]".into()));
        } else {
            id = Some(arg.clone());
        }
    }
    let id = id.ok_or_else(|| Error::Invalid("usage: keel cal done ID [--undo]".into()))?;
    let path = format!("/v1/calendar/{}/done", url_encode(&id));
    daemon_json(
        config,
        "POST",
        &path,
        Some(json!({ "done": done }).to_string().into_bytes()),
    )?;
    println!("{id}");
    Ok(())
}

fn cal_rm(config: &Config, args: &[String]) -> Result<()> {
    if args.len() != 1 {
        return Err(Error::Invalid("usage: keel cal rm ID".into()));
    }
    let path = format!("/v1/calendar/{}", url_encode(&args[0]));
    daemon_json(config, "DELETE", &path, None)?;
    println!("{}", args[0]);
    Ok(())
}

fn cal_link(config: &Config, args: &[String], link: bool) -> Result<()> {
    if args.len() != 2 {
        return Err(Error::Invalid(if link {
            "usage: keel cal link ENTRY_ID ITEM_ID".into()
        } else {
            "usage: keel cal unlink ENTRY_ID ITEM_ID".into()
        }));
    }
    let path = format!(
        "/v1/calendar/{}/{}",
        url_encode(&args[0]),
        if link { "link" } else { "unlink" }
    );
    daemon_json(
        config,
        "POST",
        &path,
        Some(json!({ "item_id": args[1] }).to_string().into_bytes()),
    )?;
    println!("{}", args[0]);
    Ok(())
}

fn artifact_cmd(config: &Config, args: &[String]) -> Result<()> {
    let Some(command) = args.first().map(String::as_str) else {
        return Err(Error::Invalid(
            "usage: keel artifact put|list|show|url|open|link|unlink|rm|import".into(),
        ));
    };
    match command {
        "put" => artifact_put(config, &args[1..]),
        "list" => artifact_list(config, &args[1..]),
        "show" => artifact_show(config, &args[1..]),
        "url" => artifact_url(config, &args[1..]),
        "open" => artifact_open(config, &args[1..]),
        "link" => artifact_link(config, &args[1..], true),
        "unlink" => artifact_link(config, &args[1..], false),
        "rm" => artifact_rm(config, &args[1..]),
        "import" => artifact_import(config, &args[1..]),
        other => Err(Error::Invalid(format!("unknown artifact command {other}"))),
    }
}

fn artifact_value(args: &[String], index: &mut usize, flag: &str) -> Result<String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| Error::Invalid(format!("missing value for {flag}")))
}

fn artifact_put(config: &Config, args: &[String]) -> Result<()> {
    let mut positional = Vec::new();
    let mut title = None;
    let mut entry = None;
    let mut sandbox = None;
    let mut note = None;
    let mut filename = None;
    let mut items = Vec::new();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--title" => title = Some(artifact_value(args, &mut index, "--title")?),
            "--entry" => entry = Some(artifact_value(args, &mut index, "--entry")?),
            "--sandbox" => sandbox = Some(artifact_value(args, &mut index, "--sandbox")?),
            "--note" => note = Some(artifact_value(args, &mut index, "--note")?),
            "--filename" => filename = Some(artifact_value(args, &mut index, "--filename")?),
            "--item" => items.push(artifact_value(args, &mut index, "--item")?),
            flag if flag.starts_with('-') && flag != "-" => {
                return Err(Error::Invalid(format!("unknown flag {flag}")));
            }
            value => positional.push(value.to_string()),
        }
        index += 1;
    }
    if positional.len() != 2 {
        return Err(Error::Invalid(
            "usage: keel artifact put SLUG PATH|- [--title T] [--entry FILE] [--item ID] [--sandbox strict|interactive]".into(),
        ));
    }
    let slug = positional[0].clone();
    let source = positional[1].clone();
    let mut body = json!({ "slug": slug });
    if let Some(value) = title { body["title"] = json!(value); }
    if let Some(value) = entry { body["entry"] = json!(value); }
    if let Some(value) = sandbox { body["sandbox"] = json!(value); }
    if let Some(value) = note { body["note"] = json!(value); }
    if !items.is_empty() { body["items"] = json!(items); }
    let mut temp: Option<std::path::PathBuf> = None;
    if source == "-" {
        let mut bytes = Vec::new();
        io::stdin().read_to_end(&mut bytes)?;
        let inline = bytes.len() <= 200 * 1024 && std::str::from_utf8(&bytes).is_ok();
        if inline {
            body["content"] = json!(String::from_utf8(bytes).unwrap_or_default());
            body["filename"] = json!(filename.unwrap_or_else(|| "index.html".into()));
        } else {
            fs::create_dir_all(&config.runtime_dir)?;
            let path = config.runtime_dir.join(format!(
                "artifact-upload-{}-{}.tmp",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            fs::write(&path, &bytes)?;
            body["source_path"] = json!(path.to_string_lossy());
            body["filename"] = json!(filename.unwrap_or_else(|| "index.html".into()));
            temp = Some(path);
        }
    } else {
        let path = fs::canonicalize(&source)
            .map_err(|err| Error::Invalid(format!("artifact source {source}: {err}")))?;
        body["source_path"] = json!(path.to_string_lossy());
    }
    let result = daemon_json_timeout(
        config,
        "POST",
        "/v1/artifacts",
        Some(body.to_string().into_bytes()),
        Duration::from_secs(120),
    );
    if let Some(path) = temp {
        let _ = fs::remove_file(path);
    }
    let value = result?;
    println!(
        "{} r{} {}",
        value["slug"].as_str().unwrap_or(&slug),
        value["rev"].as_i64().unwrap_or(1),
        value["url"].as_str().unwrap_or("")
    );
    Ok(())
}

fn artifact_list(config: &Config, args: &[String]) -> Result<()> {
    let mut item = None;
    let mut json_out = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--item" => item = Some(artifact_value(args, &mut index, "--item")?),
            "--json" => json_out = true,
            flag => return Err(Error::Invalid(format!("unknown flag {flag}"))),
        }
        index += 1;
    }
    let path = match item {
        Some(item) => format!("/v1/artifacts?item_id={}", url_encode(&item)),
        None => "/v1/artifacts".into(),
    };
    let body = daemon_json(config, "GET", &path, None)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&body).unwrap_or_default());
        return Ok(());
    }
    let items = body["artifacts"].as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        println!("no artifacts");
        return Ok(());
    }
    for art in items {
        println!(
            "{}  r{}  {:>10}  {}  {}",
            art["slug"].as_str().unwrap_or(""),
            art["rev"].as_i64().unwrap_or(0),
            art["size_bytes"].as_u64().unwrap_or(0),
            art["title"].as_str().unwrap_or(""),
            art["url"].as_str().unwrap_or(""),
        );
    }
    Ok(())
}

fn artifact_show(config: &Config, args: &[String]) -> Result<()> {
    if args.len() != 1 {
        return Err(Error::Invalid("usage: keel artifact show ID_OR_SLUG".into()));
    }
    let path = format!("/v1/artifacts/{}", url_encode(&args[0]));
    let body = daemon_json(config, "GET", &path, None)?;
    println!("{}", serde_json::to_string_pretty(&body).unwrap_or_default());
    Ok(())
}

fn artifact_url_for(config: &Config, value: &Value, rev: Option<i64>) -> String {
    if let Some(rev) = rev {
        let current = value["rev"].as_i64().unwrap_or(1);
        if rev != current {
            let base = config
                .artifacts
                .public_base
                .clone()
                .unwrap_or_else(|| format!("http://127.0.0.1:{}", config.port));
            let slug = value["slug"].as_str().unwrap_or("");
            return format!(
                "{}/artifacts/{}/v/{}/",
                base.trim_end_matches('/'),
                slug,
                rev
            );
        }
    }
    value["url"].as_str().unwrap_or("").to_string()
}

fn artifact_url(config: &Config, args: &[String]) -> Result<()> {
    let mut key = None;
    let mut rev = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--rev" => {
                let value = artifact_value(args, &mut index, "--rev")?;
                let n: i64 = value
                    .parse()
                    .map_err(|_| Error::Invalid("--rev must be a number".into()))?;
                if n < 1 {
                    return Err(Error::Invalid("--rev must be at least 1".into()));
                }
                rev = Some(n);
            }
            flag if flag.starts_with('-') => return Err(Error::Invalid(format!("unknown flag {flag}"))),
            value => {
                if key.is_some() {
                    return Err(Error::Invalid("usage: keel artifact url ID_OR_SLUG [--rev N]".into()));
                }
                key = Some(value.to_string());
            }
        }
        index += 1;
    }
    let key = key.ok_or_else(|| Error::Invalid("usage: keel artifact url ID_OR_SLUG [--rev N]".into()))?;
    let value = daemon_json(
        config,
        "GET",
        &format!("/v1/artifacts/{}", url_encode(&key)),
        None,
    )?;
    println!("{}", artifact_url_for(config, &value, rev));
    Ok(())
}

fn artifact_open(config: &Config, args: &[String]) -> Result<()> {
    if args.len() != 1 {
        return Err(Error::Invalid("usage: keel artifact open ID_OR_SLUG".into()));
    }
    let value = daemon_json(
        config,
        "GET",
        &format!("/v1/artifacts/{}", url_encode(&args[0])),
        None,
    )?;
    let url = artifact_url_for(config, &value, None);
    launch(&url)
}

fn artifact_link(config: &Config, args: &[String], link: bool) -> Result<()> {
    if args.len() != 2 {
        return Err(Error::Invalid(if link {
            "usage: keel artifact link ID_OR_SLUG ITEM_ID".into()
        } else {
            "usage: keel artifact unlink ID_OR_SLUG ITEM_ID".into()
        }));
    }
    let path = format!(
        "/v1/artifacts/{}/{}",
        url_encode(&args[0]),
        if link { "link" } else { "unlink" }
    );
    daemon_json(
        config,
        "POST",
        &path,
        Some(json!({"item_id": args[1]}).to_string().into_bytes()),
    )?;
    println!("{}", args[0]);
    Ok(())
}

fn artifact_rm(config: &Config, args: &[String]) -> Result<()> {
    if args.len() != 1 {
        return Err(Error::Invalid("usage: keel artifact rm ID_OR_SLUG".into()));
    }
    let path = format!("/v1/artifacts/{}", url_encode(&args[0]));
    daemon_json(config, "DELETE", &path, None)?;
    println!("{}", args[0]);
    Ok(())
}

fn artifact_import(config: &Config, args: &[String]) -> Result<()> {
    let mut dir = None;
    let mut sandbox = "interactive".to_string();
    let mut skip = std::collections::BTreeSet::new();
    let mut prefix = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--sandbox" => sandbox = artifact_value(args, &mut index, "--sandbox")?,
            "--skip" => {
                skip.insert(artifact_value(args, &mut index, "--skip")?);
            }
            "--prefix" => prefix = Some(artifact_value(args, &mut index, "--prefix")?),
            flag if flag.starts_with('-') => {
                return Err(Error::Invalid(format!("unknown flag {flag}")))
            }
            value => {
                if dir.is_some() {
                    return Err(Error::Invalid("usage: keel artifact import DIR [--sandbox strict|interactive] [--skip NAME]... [--prefix P]".into()));
                }
                dir = Some(value.to_string());
            }
        }
        index += 1;
    }
    let dir = dir.ok_or_else(|| {
        Error::Invalid(
            "usage: keel artifact import DIR [--sandbox strict|interactive] [--skip NAME]... [--prefix P]"
                .into(),
        )
    })?;
    if sandbox != "strict" && sandbox != "interactive" {
        return Err(Error::Invalid("--sandbox must be strict or interactive".into()));
    }
    let root = fs::canonicalize(&dir)
        .map_err(|err| Error::Invalid(format!("artifact import dir {dir}: {err}")))?;
    if !root.is_dir() {
        return Err(Error::Invalid(format!("{} is not a directory", root.display())));
    }
    let mut entries = fs::read_dir(&root)?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    let mut imported = 0usize;
    let mut failed = 0usize;
    for entry in entries {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || skip.contains(&name) {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let slug = match &prefix {
            Some(prefix) => format!("{prefix}-{name}"),
            None => name.clone(),
        };
        if !crate::artifacts::valid_slug(&slug) {
            eprintln!("skip {name}: not a valid artifact slug");
            continue;
        }
        if !path.is_dir() {
            continue;
        }
        let has_files = fs::read_dir(&path).map(|entries| {
            entries.flatten().any(|entry| {
                let p = entry.path();
                p.is_file() || (p.is_dir() && fs::read_dir(&p).map(|mut d| d.next().is_some()).unwrap_or(false))
            })
        }).unwrap_or(false);
        if !has_files {
            println!("skip {name}: empty directory");
            continue;
        }
        let body = json!({
            "slug": slug,
            "sandbox": sandbox,
            "source_path": path.to_string_lossy(),
        });
        match daemon_json_timeout(
            config,
            "POST",
            "/v1/artifacts",
            Some(body.to_string().into_bytes()),
            Duration::from_secs(120),
        ) {
            Ok(value) => {
                imported += 1;
                println!(
                    "{} r{} {}",
                    value["slug"].as_str().unwrap_or(&slug),
                    value["rev"].as_i64().unwrap_or(1),
                    value["url"].as_str().unwrap_or("")
                );
            }
            Err(err) => {
                failed += 1;
                eprintln!("failed {name}: {err}");
            }
        }
    }
    println!("imported {imported}, failed {failed}");
    if failed > 0 {
        return Err(Error::Invalid(format!("{failed} artifact directories failed to import")));
    }
    Ok(())
}

fn run_cmd(config: &Config, args: &[String]) -> Result<()> {
    let (id, role, adapter, worker) = parse_role_flags(args)?;
    // An omitted flag is the card's worker. `fake` is only the test child,
    // and only when the flag says so.
    let adapter = match adapter {
        Some(adapter) => adapter,
        None => worker_for(config, &id, &role)?,
    };
    if adapter == "grok" {
        return run_grok(config, id, role, worker);
    }
    if adapter == "claude" {
        return run_claude(config, id, role, worker);
    }
    // The fake adapter asks the daemon to spawn a test child in its own
    // process group, then heartbeats once. It is not a model.
    if adapter != "fake" {
        return Err(Error::Invalid(
            "adapter must be fake, grok, or claude".into(),
        ));
    }
    let role = crate::claim::parse_role(&role)?;
    let resolved = resolve(config, &id)?;
    let kind = resolved["kind"].as_str().unwrap_or("");
    let full_id = resolved["id"].as_str().unwrap_or("");
    let path = claim_path(role, kind, full_id)?;
    let mut payload = json!({
        "role": role.as_str(),
        "adapter": adapter,
        "spawn": true,
    });
    if let Some(worker) = worker {
        payload["worker_id"] = json!(worker);
    }
    let claimed = daemon_json(
        config,
        "POST",
        &path,
        Some(payload.to_string().into_bytes()),
    )?;
    let token = claimed["claim_token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| Error::Invalid("claim_token is missing".into()))?;
    let claimed_id = claimed["id"].as_str().unwrap_or(full_id);
    let until = crate::claim::fake_heartbeat(&config.socket_path, role, claimed_id, token)?;
    println!("{claimed_id}");
    println!("{token}");
    println!("{}", claimed["worktree"].as_str().unwrap_or("-"));
    println!("{}", claimed["prompt_path"].as_str().unwrap_or(""));
    println!("{}", claimed["snapshot"]["head"].as_str().unwrap_or("-"));
    println!("{until}");
    Ok(())
}

/// The adapter the daemon would start for this id and role.
fn worker_for(config: &Config, id: &str, role: &str) -> Result<String> {
    let resolved = resolve(config, id)?;
    let full_id = resolved["id"].as_str().unwrap_or(id);
    let value = daemon_json(
        config,
        "GET",
        &format!(
            "/v1/worker?id={}&role={}",
            url_encode(full_id),
            url_encode(role)
        ),
        None,
    )?;
    value["adapter"]
        .as_str()
        .filter(|adapter| matches!(*adapter, "grok" | "claude"))
        .map(str::to_string)
        .ok_or_else(|| Error::Invalid("worker is missing".into()))
}

fn run_grok(config: &Config, id: String, role: String, worker: Option<String>) -> Result<()> {
    // Probe before the claim so a missing binary does not take a lease.
    crate::adapters::grok::ensure_grok_on_path()?;
    let role = crate::claim::parse_role(&role)?;
    let resolved = resolve(config, &id)?;
    let kind = resolved["kind"].as_str().unwrap_or("");
    let full_id = resolved["id"].as_str().unwrap_or("");
    let path = claim_path(role, kind, full_id)?;
    let mut payload = json!({
        "role": role.as_str(),
        "adapter": "grok",
    });
    if let Some(worker) = worker {
        payload["worker_id"] = json!(worker);
    }
    let claimed = daemon_json(
        config,
        "POST",
        &path,
        Some(payload.to_string().into_bytes()),
    )?;
    let token = claimed["claim_token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| Error::Invalid("claim_token is missing".into()))?;
    let claimed_id = claimed["id"].as_str().unwrap_or(full_id).to_string();
    let until = crate::claim::fake_heartbeat(&config.socket_path, role, &claimed_id, token)?;
    println!("{claimed_id}");
    println!("{token}");
    println!("{}", claimed["worktree"].as_str().unwrap_or("-"));
    println!("{}", claimed["prompt_path"].as_str().unwrap_or(""));
    println!("{}", claimed["snapshot"]["head"].as_str().unwrap_or("-"));
    println!("{until}");
    if io::stdin().is_terminal() {
        // This process is the permit prompt. It does not return while the
        // claim is held, so a permission cannot sit unanswered on a tty.
        permit_until_idle(config, &claimed_id)?;
    } else {
        eprintln!("no tty; if a tool asks, run `keel permit {claimed_id}`");
    }
    Ok(())
}

fn run_claude(config: &Config, id: String, role: String, worker: Option<String>) -> Result<()> {
    // Probe before the claim so a missing binary does not take a lease.
    crate::adapters::claude::ensure_claude_on_path()?;
    let role = crate::claim::parse_role(&role)?;
    let resolved = resolve(config, &id)?;
    let kind = resolved["kind"].as_str().unwrap_or("");
    let full_id = resolved["id"].as_str().unwrap_or("");
    let path = claim_path(role, kind, full_id)?;
    let mut payload = json!({
        "role": role.as_str(),
        "adapter": "claude",
    });
    if let Some(worker) = worker {
        payload["worker_id"] = json!(worker);
    }
    let claimed = daemon_json(
        config,
        "POST",
        &path,
        Some(payload.to_string().into_bytes()),
    )?;
    let token = claimed["claim_token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| Error::Invalid("claim_token is missing".into()))?;
    let claimed_id = claimed["id"].as_str().unwrap_or(full_id);
    // The adapter heartbeats while the child is alive. A CLI heartbeat here
    // races a short claude that has already submitted and cleared the token.
    println!("{claimed_id}");
    println!("{token}");
    println!("{}", claimed["worktree"].as_str().unwrap_or("-"));
    println!("{}", claimed["prompt_path"].as_str().unwrap_or(""));
    println!("{}", claimed["snapshot"]["head"].as_str().unwrap_or("-"));
    println!("{}", claimed["lease_until"].as_str().unwrap_or(""));
    Ok(())
}

fn answer_cmd(config: &Config, args: &[String]) -> Result<()> {
    let (id, options, notes) = parse_answer(args)?;
    let resolved = resolve(config, &id)?;
    let full_id = resolved["id"].as_str().unwrap_or("");
    let kind = resolved["kind"].as_str().unwrap_or("");
    let answer = crate::ask::answer_from_flags(&options, &notes)?;
    let path = match kind {
        "item" => format!("/v1/items/{full_id}/answer"),
        "job" => format!("/v1/jobs/{full_id}/answer"),
        other => return Err(Error::Invalid(format!("unknown kind {other}"))),
    };
    let body = json!({
        "picks": answer.picks,
        "others": answer.others,
        "notes": answer.notes,
    });
    daemon_json_timeout(
        config,
        "POST",
        &path,
        Some(body.to_string().into_bytes()),
        Duration::from_secs(45),
    )?;
    println!("answered");
    Ok(())
}

fn parse_answer(args: &[String]) -> Result<(String, Vec<String>, String)> {
    let mut id = None;
    let mut options = Vec::new();
    let mut notes = None;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--option" {
            let value = args
                .get(index + 1)
                .filter(|value| !value.starts_with('-'))
                .ok_or_else(|| Error::Invalid("missing option label".into()))?;
            options.push(value.clone());
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--option=") {
            if value.is_empty() {
                return Err(Error::Invalid("missing option label".into()));
            }
            options.push(value.to_string());
            index += 1;
            continue;
        }
        if arg == "--notes" {
            let value = args
                .get(index + 1)
                .filter(|value| !value.starts_with('-'))
                .ok_or_else(|| Error::Invalid("missing notes".into()))?;
            if notes.is_some() {
                return Err(Error::Invalid("one notes value".into()));
            }
            notes = Some(value.clone());
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--notes=") {
            if notes.is_some() {
                return Err(Error::Invalid("one notes value".into()));
            }
            notes = Some(value.to_string());
            index += 1;
            continue;
        }
        if arg.starts_with('-') {
            return Err(Error::Invalid(format!("unknown flag {arg}")));
        }
        if id.is_some() {
            return Err(Error::Invalid("unexpected extra argument".into()));
        }
        id = Some(arg.clone());
        index += 1;
    }
    let id = id.ok_or_else(|| Error::Invalid("missing id".into()))?;
    Ok((id, options, notes.unwrap_or_default()))
}

enum HookRef {
    /// A session started before the hook named the session. The id may be a
    /// claim that has already ended.
    Id(String),
    Session(String),
}

/// Claude PreToolUse hook. Deny immediately, then store the question on the
/// claim that is actually running.
fn ask_hook_cmd(config: &Config, args: &[String]) -> Result<()> {
    let hook = parse_ask_hook(args)?;
    let mut raw = String::new();
    io::stdin().read_to_string(&mut raw)?;
    if let Some(question) = crate::ask::normalize_hook(&raw) {
        match hook_claim_id(config, &hook) {
            Ok(id) => {
                if let Err(err) = store_hook_question(config, &id, &question) {
                    eprintln!("ask-hook: {err}");
                }
            }
            Err(err) => eprintln!("ask-hook: {err}"),
        }
    }
    print!("{}", crate::ask::deny_stdout());
    Ok(())
}

fn hook_claim_id(config: &Config, hook: &HookRef) -> Result<String> {
    match hook {
        HookRef::Id(id) => Ok(id.clone()),
        HookRef::Session(agent) => crate::ask::read_session_claim(&config.data_dir, agent),
    }
}

fn store_hook_question(config: &Config, id: &str, question: &Value) -> Result<()> {
    let resolved = resolve(config, id)?;
    let full_id = resolved["id"].as_str().unwrap_or("");
    let kind = resolved["kind"].as_str().unwrap_or("");
    match post_ask(config, kind, full_id, question) {
        Ok(()) => Ok(()),
        Err(err) if err.to_string().contains("no live claim") => {
            // The command still names the job that started the session. File
            // the question on this card's only live claim. Do not guess when
            // there are none or several.
            let target = daemon_json(
                config,
                "GET",
                &format!("/v1/ask-target?id={}", url_encode(full_id)),
                None,
            )?;
            let target_id = target["id"].as_str().unwrap_or("");
            let target_kind = target["kind"].as_str().unwrap_or("");
            if target_id.is_empty() {
                return Err(err);
            }
            post_ask(config, target_kind, target_id, question)
        }
        Err(err) => Err(err),
    }
}

fn post_ask(config: &Config, kind: &str, id: &str, question: &Value) -> Result<()> {
    let path = match kind {
        "item" => format!("/v1/items/{id}/ask"),
        "job" => format!("/v1/jobs/{id}/ask"),
        other => return Err(Error::Invalid(format!("unknown kind {other}"))),
    };
    daemon_json(
        config,
        "POST",
        &path,
        Some(json!({ "question": question }).to_string().into_bytes()),
    )?;
    Ok(())
}

fn parse_ask_hook(args: &[String]) -> Result<HookRef> {
    let (flag, value) = if args.len() == 2 && (args[0] == "--id" || args[0] == "--session") {
        (args[0].as_str(), args[1].as_str())
    } else if args.len() == 1 {
        if let Some(value) = args[0].strip_prefix("--id=") {
            ("--id", value)
        } else if let Some(value) = args[0].strip_prefix("--session=") {
            ("--session", value)
        } else {
            return Err(Error::Invalid(
                "usage: keel ask-hook --id ID | --session NAME".into(),
            ));
        }
    } else {
        return Err(Error::Invalid(
            "usage: keel ask-hook --id ID | --session NAME".into(),
        ));
    };
    if !crate::render::safe_id(value) {
        return Err(Error::Invalid(
            "usage: keel ask-hook --id ID | --session NAME".into(),
        ));
    }
    match flag {
        "--id" => Ok(HookRef::Id(value.to_string())),
        "--session" => Ok(HookRef::Session(value.to_string())),
        _ => Err(Error::Invalid(
            "usage: keel ask-hook --id ID | --session NAME".into(),
        )),
    }
}

fn permit_cmd(config: &Config, args: &[String]) -> Result<()> {
    let (id, choice) = parse_permit(args)?;
    let resolved = resolve(config, &id)?;
    let full_id = resolved["id"].as_str().unwrap_or("");
    let kind = resolved["kind"].as_str().unwrap_or("");
    let lease = daemon_json(
        config,
        "GET",
        &format!("/v1/lease/{}", url_encode(full_id)),
        None,
    )?;
    if let Some(pending) = lease.get("pending_permit") {
        if !pending.is_null() {
            eprint_permit(pending);
        }
    }
    let choice = match choice {
        Some(choice) => choice,
        None if io::stdin().is_terminal() => read_choice()?,
        None => {
            return Err(Error::Invalid(
                "no tty; pass --once, --deny, or --always".into(),
            ));
        }
    };
    let path = match kind {
        "item" => format!("/v1/items/{full_id}/permit"),
        "job" => format!("/v1/jobs/{full_id}/permit"),
        other => return Err(Error::Invalid(format!("unknown kind {}", other))),
    };
    let answered = daemon_json(
        config,
        "POST",
        &path,
        Some(json!({ "choice": choice }).to_string().into_bytes()),
    )?;
    println!("{}", answered["result"]);
    Ok(())
}

fn permit_until_idle(config: &Config, id: &str) -> Result<()> {
    let mut answered = String::new();
    loop {
        let lease = match daemon_json(
            config,
            "GET",
            &format!("/v1/lease/{}", url_encode(id)),
            None,
        ) {
            Ok(lease) => lease,
            Err(err) => {
                // A blip must not drop the prompt while the ACP task is blocked.
                eprintln!("permit: {err}");
                thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        if !lease
            .get("claimed")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Ok(());
        }
        let waiting = lease
            .get("pending_permit")
            .filter(|pending| pending.get("phase").and_then(Value::as_str) == Some("waiting"));
        let Some(pending) = waiting else {
            answered.clear();
            thread::sleep(Duration::from_millis(200));
            continue;
        };
        let key = pending
            .get("request_id")
            .map(|value| value.to_string())
            .unwrap_or_default();
        if answered == key {
            thread::sleep(Duration::from_millis(200));
            continue;
        }
        eprint_permit(pending);
        let choice = match read_choice() {
            Ok(choice) => choice,
            Err(err) => {
                eprintln!("permit: {err}");
                thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        let kind = lease.get("kind").and_then(Value::as_str).unwrap_or("job");
        let path = match kind {
            "item" => format!("/v1/items/{id}/permit"),
            _ => format!("/v1/jobs/{id}/permit"),
        };
        match daemon_json(
            config,
            "POST",
            &path,
            Some(json!({ "choice": choice }).to_string().into_bytes()),
        ) {
            Ok(_) => answered = key,
            Err(err) => {
                // Still waiting. Print the error and ask again on the next pass.
                eprintln!("permit: {err}");
            }
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn parse_permit(args: &[String]) -> Result<(String, Option<String>)> {
    let mut id = None;
    let mut choice = None;
    for arg in args {
        match arg.as_str() {
            "--once" | "--deny" | "--always" => {
                if choice.is_some() {
                    return Err(Error::Invalid("one permit choice".into()));
                }
                choice = Some(arg.clone());
            }
            s if s.starts_with('-') => {
                return Err(Error::Invalid(format!("unknown flag {s}")));
            }
            s => {
                if id.is_some() {
                    return Err(Error::Invalid("unexpected extra argument".into()));
                }
                id = Some(s.to_string());
            }
        }
    }
    let id = id.ok_or_else(|| Error::Invalid("missing id".into()))?;
    Ok((id, choice))
}

fn read_choice() -> Result<String> {
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let choice = line.trim().to_string();
    if choice.is_empty() {
        return Err(Error::Invalid("missing permit choice".into()));
    }
    Ok(choice)
}

fn eprint_permit(pending: &Value) {
    let kind = pending
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("permission");
    let tool = pending
        .get("tool")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    eprintln!("permit {kind}: {tool}");
    if let Some(question) = pending.get("question").and_then(Value::as_str) {
        if !question.is_empty() {
            eprintln!("{question}");
        }
    }
    if let Some(options) = pending.get("options").and_then(Value::as_array) {
        for (index, opt) in options.iter().enumerate() {
            let name = opt
                .get("name")
                .or_else(|| opt.get("label"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if kind == "question" {
                eprintln!("  {}. {name}", index + 1);
            } else {
                let id = opt.get("optionId").and_then(Value::as_str).unwrap_or("");
                let opt_kind = opt.get("kind").and_then(Value::as_str).unwrap_or("");
                eprintln!("  {id}  {name}  [{opt_kind}]");
            }
        }
    }
    if kind == "question" {
        eprintln!("digit or n:");
    } else {
        eprintln!("y / n / A:");
    }
}

fn parse_role_flags(args: &[String]) -> Result<(String, String, Option<String>, Option<String>)> {
    let mut id = None;
    let mut role = None;
    let mut adapter = None;
    let mut worker = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--role" | "--adapter" | "--worker" => {
                let flag = arg;
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| Error::Invalid(format!("missing value for {flag}")))?;
                match flag {
                    "--role" => role = Some(value.clone()),
                    "--adapter" => adapter = Some(value.clone()),
                    _ => worker = Some(value.clone()),
                }
            }
            s if s.starts_with("--role=") => role = Some(s["--role=".len()..].to_string()),
            s if s.starts_with("--adapter=") => adapter = Some(s["--adapter=".len()..].to_string()),
            s if s.starts_with("--worker=") => worker = Some(s["--worker=".len()..].to_string()),
            s if s.starts_with('-') => {
                return Err(Error::Invalid(format!("unknown flag {s}")));
            }
            s => {
                if id.is_some() {
                    return Err(Error::Invalid("unexpected extra argument".into()));
                }
                id = Some(s.to_string());
            }
        }
        i += 1;
    }
    let id = id.ok_or_else(|| Error::Invalid("missing id".into()))?;
    let role = role.ok_or_else(|| Error::Invalid("missing --role".into()))?;
    Ok((id, role, adapter, worker))
}

fn claim_path(role: crate::state::Role, kind: &str, full_id: &str) -> Result<String> {
    let matches_kind = matches!(
        (role, kind),
        (
            crate::state::Role::Plan
                | crate::state::Role::Revise
                | crate::state::Role::Resolve
                | crate::state::Role::ResolveReview
                | crate::state::Role::Prepare
                | crate::state::Role::Apply,
            "item"
        ) | (
            crate::state::Role::Implement | crate::state::Role::Review,
            "job"
        )
    );
    if !matches_kind || full_id.is_empty() {
        return Err(Error::Invalid(format!(
            "role {} does not match {kind} {full_id}",
            role.as_str()
        )));
    }
    match kind {
        "item" => Ok(format!("/v1/items/{full_id}/claim")),
        "job" => Ok(format!("/v1/jobs/{full_id}/claim")),
        _ => Err(Error::Invalid(format!("unknown kind {kind}"))),
    }
}

fn heartbeat_cmd(config: &Config, args: &[String]) -> Result<()> {
    let mut id = None;
    let mut token = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--token" => {
                i += 1;
                token = Some(
                    args.get(i)
                        .ok_or_else(|| Error::Invalid("missing value for --token".into()))?
                        .clone(),
                );
            }
            s if s.starts_with("--token=") => token = Some(s["--token=".len()..].to_string()),
            s if s.starts_with('-') => {
                return Err(Error::Invalid(format!("unknown flag {s}")));
            }
            s => {
                if id.is_some() {
                    return Err(Error::Invalid("unexpected extra argument".into()));
                }
                id = Some(s.to_string());
            }
        }
        i += 1;
    }
    let id = id.ok_or_else(|| Error::Invalid("missing id".into()))?;
    let token = token.ok_or_else(|| Error::Invalid("missing --token".into()))?;
    if token.is_empty() {
        return Err(Error::Invalid("claim_token is empty".into()));
    }
    let resolved = resolve(config, &id)?;
    let full_id = resolved["id"].as_str().unwrap_or("");
    let path = match resolved["kind"].as_str() {
        Some("item") => format!("/v1/items/{full_id}/heartbeat"),
        Some("job") => format!("/v1/jobs/{full_id}/heartbeat"),
        other => {
            return Err(Error::Invalid(format!(
                "unknown kind {}",
                other.unwrap_or("")
            )))
        }
    };
    let body = json!({ "claim_token": token });
    let beat = daemon_json(config, "POST", &path, Some(body.to_string().into_bytes()))?;
    println!("{}", beat["lease_until"].as_str().unwrap_or(""));
    Ok(())
}

fn release_cmd(config: &Config, args: &[String]) -> Result<()> {
    let mut id = None;
    let mut force = false;
    for arg in args {
        match arg.as_str() {
            "--force" => force = true,
            s if s.starts_with('-') => {
                return Err(Error::Invalid(format!("unknown flag {s}")));
            }
            s => {
                if id.is_some() {
                    return Err(Error::Invalid("unexpected extra argument".into()));
                }
                id = Some(s.to_string());
            }
        }
    }
    let id = id.ok_or_else(|| Error::Invalid("missing id".into()))?;
    let resolved = resolve(config, &id)?;
    let full_id = resolved["id"].as_str().unwrap_or("");
    let path = match resolved["kind"].as_str() {
        Some("item") => format!("/v1/items/{full_id}/release"),
        Some("job") => format!("/v1/jobs/{full_id}/release"),
        other => {
            return Err(Error::Invalid(format!(
                "unknown kind {}",
                other.unwrap_or("")
            )))
        }
    };
    // The CLI omits the token. The socket still records a human cause, not expiry.
    let body = json!({ "force": force });
    let released = daemon_json(config, "POST", &path, Some(body.to_string().into_bytes()))?;
    println!(
        "{} {}",
        released["id"].as_str().unwrap_or(full_id),
        released["state"].as_str().unwrap_or("")
    );
    Ok(())
}

fn message_cmd(config: &Config, args: &[String]) -> Result<()> {
    let mut id = None;
    let mut text = None;
    let mut to = None;
    let mut mention_id = None;
    let mut mention_name = None;
    let mut mention_flags = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--text" | "--to" | "--mention" | "--mention-id" | "--mention-name" => {
                let flag = arg;
                let Some(value) = args.get(i + 1).filter(|value| !value.starts_with("--")) else {
                    return Err(Error::Invalid(format!("missing value for {flag}")));
                };
                match flag {
                    "--text" => text = Some(value.clone()),
                    "--to" => to = Some(value.clone()),
                    "--mention" => mention_flags.push(value.clone()),
                    "--mention-id" => mention_id = Some(value.clone()),
                    "--mention-name" => mention_name = Some(value.clone()),
                    _ => {}
                }
                i += 2;
            }
            s if s.starts_with('-') => {
                return Err(Error::Invalid(format!("unknown flag {s}")));
            }
            s => {
                if id.is_some() {
                    return Err(Error::Invalid("usage: keel message ID --text TEXT".into()));
                }
                id = Some(s.to_string());
                i += 1;
            }
        }
    }
    let id = id.ok_or_else(|| Error::Invalid("usage: keel message ID --text TEXT".into()))?;
    let text = text.ok_or_else(|| Error::Invalid("usage: keel message ID --text TEXT".into()))?;
    if !mention_flags.is_empty() && (mention_id.is_some() || mention_name.is_some()) {
        return Err(Error::Invalid(
            "use --mention, or --mention-id and --mention-name, not both".into(),
        ));
    }
    if mention_id.is_some() != mention_name.is_some() {
        return Err(Error::Invalid(
            "mention needs --mention-id and --mention-name".into(),
        ));
    }
    let mut mentions = Vec::new();
    for flag in &mention_flags {
        let (mention_id, mention_name) = crate::teams::parse_mention_flag(flag)?;
        crate::teams::push_mention(&mut mentions, mention_id, mention_name)?;
    }
    let target = match to.as_deref() {
        None => serde_json::Value::Null,
        Some(raw) => serde_json::from_str(raw)
            .map_err(|_| Error::Invalid("message --to is not JSON".into()))?,
    };
    let path = item_action_path(config, &id, "message")?;
    let body = if mentions.is_empty() {
        json!({
            "text": text,
            "to": target,
            "mention_id": mention_id,
            "mention_name": mention_name,
        })
    } else {
        json!({
            "text": text,
            "to": target,
            "mentions": mentions
                .iter()
                .map(|(id, name)| json!({ "id": id, "name": name }))
                .collect::<Vec<_>>(),
        })
    };
    let created = daemon_json(config, "POST", &path, Some(body.to_string().into_bytes()))?;
    println!("{}", created["id"].as_str().unwrap_or(""));
    println!("{}", created["state"].as_str().unwrap_or(""));
    Ok(())
}

fn send_cmd(config: &Config, args: &[String]) -> Result<()> {
    if args.len() != 1 {
        return Err(Error::Invalid("usage: keel send MSG".into()));
    }
    let id = args[0].as_str();
    if !crate::render::safe_id(id) {
        return Err(Error::NotFound(id.to_string()));
    }
    let sent = daemon_json(
        config,
        "POST",
        &format!("/v1/messages/{id}/send"),
        Some(b"{}".to_vec()),
    )?;
    println!(
        "{} {}",
        sent["id"].as_str().unwrap_or(id),
        sent["state"].as_str().unwrap_or("")
    );
    Ok(())
}

fn discard_cmd(config: &Config, args: &[String]) -> Result<()> {
    if args.len() != 1 {
        return Err(Error::Invalid("usage: keel discard MSG".into()));
    }
    let id = args[0].as_str();
    if !crate::render::safe_id(id) {
        return Err(Error::NotFound(id.to_string()));
    }
    let discarded = daemon_json(
        config,
        "POST",
        &format!("/v1/messages/{id}/discard"),
        Some(b"{}".to_vec()),
    )?;
    println!(
        "{} {}",
        discarded["id"].as_str().unwrap_or(id),
        discarded["state"].as_str().unwrap_or("")
    );
    Ok(())
}

fn note_cmd(config: &Config, args: &[String]) -> Result<()> {
    if args.len() != 2 {
        return Err(Error::Invalid("usage: keel note ID TEXT".into()));
    }
    let path = item_action_path(config, &args[0], "note")?;
    let body = json!({ "text": args[1] });
    let noted = daemon_json(config, "POST", &path, Some(body.to_string().into_bytes()))?;
    println!("{}", noted["point_id"].as_str().unwrap_or(""));
    println!("{}", noted["state"].as_str().unwrap_or(""));
    warn(&noted);
    Ok(())
}

fn waive_cmd(config: &Config, args: &[String]) -> Result<()> {
    if args.len() != 2 {
        return Err(Error::Invalid("usage: keel waive ID POINT".into()));
    }
    let path = item_action_path(config, &args[0], "waive")?;
    let body = json!({ "point_id": args[1] });
    let waived = daemon_json(config, "POST", &path, Some(body.to_string().into_bytes()))?;
    println!(
        "{} {}",
        waived["id"].as_str().unwrap_or(""),
        waived["state"].as_str().unwrap_or("")
    );
    warn(&waived);
    Ok(())
}

fn submit_cmd(config: &Config, args: &[String]) -> Result<()> {
    let mut id = None;
    let mut token = None;
    let mut file = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--token" | "--file" => {
                let flag = arg;
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| Error::Invalid(format!("missing value for {flag}")))?;
                match flag {
                    "--token" => token = Some(value.clone()),
                    _ => file = Some(value.clone()),
                }
            }
            s if s.starts_with("--token=") => token = Some(s["--token=".len()..].to_string()),
            s if s.starts_with("--file=") => file = Some(s["--file=".len()..].to_string()),
            s if s.starts_with('-') => {
                return Err(Error::Invalid(format!("unknown flag {s}")));
            }
            s => {
                if id.is_some() {
                    return Err(Error::Invalid("unexpected extra argument".into()));
                }
                id = Some(s.to_string());
            }
        }
        i += 1;
    }
    let id = id.ok_or_else(|| Error::Invalid("missing id".into()))?;
    let token = token.ok_or_else(|| Error::Invalid("missing --token".into()))?;
    if token.is_empty() {
        return Err(Error::Invalid("claim_token is empty".into()));
    }
    let document = read_document(file.as_deref())?;
    let path = item_action_path(config, &id, "submit")?;
    let body = json!({ "claim_token": token, "document": document });
    let submitted = daemon_json(config, "POST", &path, Some(body.to_string().into_bytes()))?;
    println!(
        "{} {}",
        submitted["id"].as_str().unwrap_or(""),
        submitted["state"].as_str().unwrap_or("")
    );
    println!("{}", submitted["plan_url"].as_str().unwrap_or(""));
    warn(&submitted);
    Ok(())
}

fn approve_cmd(config: &Config, args: &[String]) -> Result<()> {
    let mut id = None;
    let mut base = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--base" => {
                i += 1;
                base = Some(
                    args.get(i)
                        .ok_or_else(|| Error::Invalid("missing value for --base".into()))?
                        .clone(),
                );
            }
            s if s.starts_with("--base=") => base = Some(s["--base=".len()..].to_string()),
            s if s.starts_with('-') => {
                return Err(Error::Invalid(format!("unknown flag {s}")));
            }
            s => {
                if id.is_some() {
                    return Err(Error::Invalid("unexpected extra argument".into()));
                }
                id = Some(s.to_string());
            }
        }
        i += 1;
    }
    let id = id.ok_or_else(|| Error::Invalid("missing id".into()))?;
    let base = base.ok_or_else(|| Error::Invalid("missing --base".into()))?;
    if base.is_empty() {
        return Err(Error::Invalid("base_sha is empty".into()));
    }
    let path = item_action_path(config, &id, "approve")?;
    let body = json!({ "base_sha": base });
    let approved = daemon_json(config, "POST", &path, Some(body.to_string().into_bytes()))?;
    println!(
        "{} {} {}",
        approved["id"].as_str().unwrap_or(""),
        approved["state"].as_str().unwrap_or(""),
        approved["base_sha"].as_str().unwrap_or("")
    );
    if let Some(jobs) = approved.get("job_ids").and_then(Value::as_array) {
        for job in jobs {
            if let Some(job_id) = job.as_str() {
                println!("{job_id}");
            }
        }
    }
    warn(&approved);
    Ok(())
}

fn accept_cmd(config: &Config, args: &[String]) -> Result<()> {
    if args.len() != 1 {
        return Err(Error::Invalid("usage: keel accept ID".into()));
    }
    let path = job_action_path(config, &args[0], "accept")?;
    let accepted = daemon_json(config, "POST", &path, Some(b"{}".to_vec()))?;
    println!(
        "{} {} {}",
        accepted["id"].as_str().unwrap_or(""),
        accepted["state"].as_str().unwrap_or(""),
        accepted["item_state"].as_str().unwrap_or("")
    );
    Ok(())
}

fn reject_cmd(config: &Config, args: &[String]) -> Result<()> {
    if args.len() != 2 {
        return Err(Error::Invalid("usage: keel reject ID TEXT".into()));
    }
    let path = job_action_path(config, &args[0], "reject")?;
    let body = json!({ "text": args[1] });
    let rejected = daemon_json(config, "POST", &path, Some(body.to_string().into_bytes()))?;
    println!(
        "{} {} {}",
        rejected["id"].as_str().unwrap_or(""),
        rejected["state"].as_str().unwrap_or(""),
        rejected["item_state"].as_str().unwrap_or("")
    );
    Ok(())
}

fn tui_options(config: &Config, args: &[String]) -> Result<crate::tui::TuiOptions> {
    let mut wire: Option<String> = None;
    let mut token: Option<String> = None;
    let mut token_file: Option<std::path::PathBuf> = None;
    let mut local = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--wire" => {
                index += 1;
                wire = Some(
                    args.get(index)
                        .ok_or_else(|| Error::Invalid("missing value for --wire".into()))?
                        .clone(),
                );
            }
            "--token" => {
                index += 1;
                token = Some(
                    args.get(index)
                        .ok_or_else(|| Error::Invalid("missing value for --token".into()))?
                        .clone(),
                );
            }
            "--token-file" => {
                index += 1;
                token_file = Some(std::path::PathBuf::from(
                    args.get(index)
                        .ok_or_else(|| Error::Invalid("missing value for --token-file".into()))?,
                ));
            }
            "--local" => local = true,
            other => return Err(Error::Invalid(format!("unknown tui flag {other}"))),
        }
        index += 1;
    }
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let wire = wire
        .or_else(|| env("KEEL_REMOTE_WIRE"))
        .or_else(|| config.client.wire.clone());
    let token = token
        .or_else(|| env("KEEL_CLIENT_TOKEN"))
        .or_else(|| env("KEEL_REMOTE_TOKEN"))
        .or_else(|| config.client.token.clone());
    let token_file = token_file
        .or_else(|| env("KEEL_REMOTE_TOKEN_FILE").map(std::path::PathBuf::from))
        .or_else(|| config.client.token_file.clone());
    if local {
        return Ok(crate::tui::TuiOptions {
            wire: None,
            token: None,
            local: true,
        });
    }
    let mut resolved_token = token;
    if resolved_token.is_none() {
        if let Some(path) = token_file {
            resolved_token = crate::remote::read_token_file(&path)?;
            if resolved_token.is_none() {
                return Err(Error::Invalid(format!(
                    "token file {} is missing",
                    path.display()
                )));
            }
        }
    }
    let wire = match wire {
        Some(value) => {
            let value = value.trim().trim_end_matches('/').to_string();
            if !(value.starts_with("tls://") || value.starts_with("tcp://")) {
                return Err(Error::Invalid("--wire must start with tls:// or tcp://".into()));
            }
            let rest = value.split_once("://").map(|(_, r)| r).unwrap_or("");
            let valid = rest
                .rsplit_once(':')
                .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok());
            if !valid {
                return Err(Error::Invalid("--wire must be host:port".into()));
            }
            Some(value)
        }
        None => None,
    };
    if wire.is_some() && resolved_token.is_none() {
        return Err(Error::Invalid(
            "remote TUI requires --token, --token-file, [client] token, or KEEL_CLIENT_TOKEN".into(),
        ));
    }
    Ok(crate::tui::TuiOptions {
        wire,
        token: resolved_token,
        local: false,
    })
}

fn restore_cmd(config: &Config, args: &[String]) -> Result<()> {
    let mut from: Option<std::path::PathBuf> = None;
    let mut yes = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--from" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| Error::Invalid("missing value for --from".into()))?;
                if value == "--yes" || value.starts_with("--") {
                    return Err(Error::Invalid(format!(
                        "missing value for --from (got {value})"
                    )));
                }
                from = Some(std::path::PathBuf::from(value));
            }
            "--yes" => yes = true,
            other => return Err(Error::Invalid(format!("unknown flag {other}"))),
        }
        index += 1;
    }
    let source = from
        .clone()
        .unwrap_or_else(|| config.db_path.with_file_name("keel.db.bak"));
    if !yes {
        return Err(Error::Invalid(format!(
            "restore rewrites {} from {}; stop keel.service and rerun with --yes",
            config.db_path.display(),
            source.display()
        )));
    }
    let summary = crate::doctor::restore_from_backup(config, from.as_deref())?;
    println!("{summary}");
    Ok(())
}

fn retry_needs_cmd(config: &Config, args: &[String]) -> Result<()> {
    if args.len() != 1 {
        return Err(Error::Invalid("usage: keel retry-needs ID".into()));
    }
    let path = item_action_path(config, &args[0], "retry-needs")?;
    let retried = daemon_json(config, "POST", &path, Some(b"{}".to_vec()))?;
    println!(
        "{} {}",
        retried["id"].as_str().unwrap_or(""),
        retried["state"].as_str().unwrap_or("")
    );
    Ok(())
}

fn retry_cmd(config: &Config, args: &[String]) -> Result<()> {
    if args.len() != 1 {
        return Err(Error::Invalid("usage: keel retry ID".into()));
    }
    let path = job_action_path(config, &args[0], "retry")?;
    let retried = daemon_json(config, "POST", &path, Some(b"{}".to_vec()))?;
    println!(
        "{} {} {}",
        retried["id"].as_str().unwrap_or(""),
        retried["state"].as_str().unwrap_or(""),
        retried["item_state"].as_str().unwrap_or("")
    );
    Ok(())
}

fn merge_cmd(config: &Config, args: &[String]) -> Result<()> {
    let mut id = None;
    let mut cont = false;
    let mut abort = false;
    for arg in args {
        match arg.as_str() {
            "--continue" => cont = true,
            "--abort" => abort = true,
            s if s.starts_with('-') => {
                return Err(Error::Invalid(format!("unknown flag {s}")));
            }
            s => {
                if id.is_some() {
                    return Err(Error::Invalid("unexpected extra argument".into()));
                }
                id = Some(s.to_string());
            }
        }
    }
    if cont && abort {
        return Err(Error::Invalid("merge cannot continue and abort".into()));
    }
    let id =
        id.ok_or_else(|| Error::Invalid("usage: keel merge ID [--continue|--abort]".into()))?;
    let path = item_action_path(config, &id, "merge")?;
    let body = json!({ "continue": cont, "abort": abort });
    // Several git merges run inside one request. The usual status timeout is too short.
    let merged = daemon_json_timeout(
        config,
        "POST",
        &path,
        Some(body.to_string().into_bytes()),
        Duration::from_secs(30),
    )?;
    println!(
        "{} {}",
        merged["id"].as_str().unwrap_or(""),
        merged["state"].as_str().unwrap_or("")
    );
    if let Some(sha) = merged["merged_sha"].as_str() {
        if !sha.is_empty() {
            println!("{sha}");
        }
    }
    if merged["conflict_kind"].as_str().is_some() {
        if let Some(worktree) = merged["worktree"].as_str() {
            println!("{worktree}");
        }
    }
    Ok(())
}

fn job_action_path(config: &Config, id: &str, action: &str) -> Result<String> {
    let resolved = resolve(config, id)?;
    if resolved["kind"].as_str() != Some("job") {
        return Err(Error::Invalid(format!("{action} takes a job id")));
    }
    let full_id = resolved["id"].as_str().unwrap_or("");
    if full_id.is_empty() {
        return Err(Error::NotFound(id.to_string()));
    }
    Ok(format!("/v1/jobs/{full_id}/{action}"))
}

fn pair_cmd(config: &Config, args: &[String]) -> Result<()> {
    let mut json_only = false;
    let mut rotate = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json_only = true,
            "--rotate" => rotate = true,
            other => return Err(Error::Invalid(format!("unknown pair flag {other}"))),
        }
    }
    if rotate {
        let token = crate::remote::rotate_token(config)?;
        eprintln!(
            "wrote {}; restart keel serve to use the new token",
            crate::remote::token_path(config).display()
        );
        let _ = token;
    }
    let token = crate::remote::load_or_create_token(config)?;
    if !config.remote.enabled {
        eprintln!("warning: [remote] enabled is false; the phone cannot connect yet");
    }
    let payload = crate::remote::pairing_json(config, &token);
    let json = serde_json::to_string_pretty(&payload)
        .map_err(|err| Error::Invalid(err.to_string()))?;
    if json_only {
        println!("{json}");
    } else {
        println!("{}", crate::remote::pairing_qr(&payload)?);
        println!("{json}");
    }
    Ok(())
}

fn reopen_cmd(config: &Config, args: &[String]) -> Result<()> {
    if args.len() != 1 {
        return Err(Error::Invalid("usage: keel reopen ID".into()));
    }
    let path = item_action_path(config, &args[0], "reopen")?;
    let reopened = daemon_json(config, "POST", &path, Some(b"{}".to_vec()))?;
    println!(
        "{} {}",
        reopened["id"].as_str().unwrap_or(""),
        reopened["state"].as_str().unwrap_or("")
    );
    Ok(())
}

/// The daemon starts planning an inbox card with the card's worker, the same
/// run auto plan starts. `keel run ID --role plan` runs it here instead.
fn plan_cmd(config: &Config, args: &[String]) -> Result<()> {
    if args.len() != 1 {
        return Err(Error::Invalid("usage: keel plan ID".into()));
    }
    let path = item_action_path(config, &args[0], "plan")?;
    let started = daemon_json(config, "POST", &path, Some(b"{}".to_vec()))?;
    println!(
        "{} {}",
        started["id"].as_str().unwrap_or(""),
        started["state"].as_str().unwrap_or("")
    );
    Ok(())
}

/// Link a pull request opened by hand to a merged card. Keel checks its head
/// branch on GitHub, then tracks it like one Keel opened.
fn pr_cmd(config: &Config, args: &[String]) -> Result<()> {
    if args.len() != 2 {
        return Err(Error::Invalid("usage: keel pr ID URL".into()));
    }
    let path = item_action_path(config, &args[0], "pr")?;
    let body = json!({ "url": args[1] });
    let linked = crate::cli::daemon_json_timeout(
        config,
        "POST",
        &path,
        Some(body.to_string().into_bytes()),
        Duration::from_secs(30),
    )?;
    println!(
        "{} {} {}",
        linked["id"].as_str().unwrap_or(""),
        linked["state"].as_str().unwrap_or(""),
        args[1]
    );
    Ok(())
}

const PROJECT_USAGE: &str = "usage: keel project list | show NAME [--json] | check | set ID NAME|--clear";

/// Projects live in `<config>/projects/<name>.toml`. `check` reads the files
/// here; `list`, `show`, and `set` ask the daemon, which owns the cards.
fn project_cmd(config: &Config, args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("list") if args.len() == 1 => {
            let doc = daemon_json(config, "GET", "/v1/projects", None)?;
            for row in doc["projects"].as_array().into_iter().flatten() {
                let counts = &row["counts"];
                let mark = if row["file"].as_bool() == Some(true) { "" } else { " (no file)" };
                let mark = if row["builtin"].as_bool() == Some(true) { " (built in)" } else { mark };
                println!(
                    "{:<24} {:>3} open {:>3} pr {:>3} shipped  {}{}",
                    row["name"].as_str().unwrap_or(""),
                    counts["open"].as_u64().unwrap_or(0),
                    counts["pr_open"].as_u64().unwrap_or(0),
                    counts["shipped"].as_u64().unwrap_or(0),
                    row["title"].as_str().unwrap_or(""),
                    mark,
                );
            }
            for err in doc["errors"].as_array().into_iter().flatten() {
                eprintln!(
                    "skipped {}: {}",
                    err["file"].as_str().unwrap_or(""),
                    err["error"].as_str().unwrap_or("")
                );
            }
            Ok(())
        }
        Some("show") if (2..=3).contains(&args.len()) => {
            let json_out = match args.get(2).map(String::as_str) {
                None => false,
                Some("--json") => true,
                Some(other) => return Err(Error::Invalid(format!("unknown flag {other}"))),
            };
            let name = crate::state::normalize_project(&args[1])?
                .ok_or_else(|| Error::Invalid(PROJECT_USAGE.into()))?;
            let doc = daemon_json(config, "GET", &format!("/v1/projects/{name}"), None)?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&doc).unwrap_or_default());
                return Ok(());
            }
            print!("{}", project_text(&doc));
            Ok(())
        }
        Some("check") if args.len() == 1 => {
            let loaded = crate::project::load_all(&config.config_dir);
            let dir = crate::project::dir(&config.config_dir);
            if loaded.projects.is_empty() && loaded.errors.is_empty() {
                println!("no project files in {}", dir.display());
                return Ok(());
            }
            let mut bad = !loaded.errors.is_empty();
            for known in &loaded.projects {
                let problems = crate::project::check(known);
                if problems.is_empty() {
                    println!("ok    {} ({} components)", known.name, known.components.len());
                } else {
                    bad = true;
                    println!("warn  {}", known.name);
                    for problem in problems {
                        println!("      {problem}");
                    }
                }
            }
            for (path, err) in &loaded.errors {
                println!("error {}: {err}", path.display());
            }
            println!("components are not resolved yet: observability plugins come later");
            if bad {
                return Err(Error::Invalid("project files need attention".into()));
            }
            Ok(())
        }
        Some("set") if args.len() == 3 => {
            let tag = if args[2] == "--clear" { String::new() } else { args[2].clone() };
            crate::state::normalize_project(&tag)?;
            let path = item_action_path(config, &args[1], "project")?;
            let body = json!({ "project": tag });
            let done = daemon_json(config, "POST", &path, Some(body.to_string().into_bytes()))?;
            println!(
                "{} {}",
                done["id"].as_str().unwrap_or(""),
                done["detail"].as_str().unwrap_or("")
            );
            Ok(())
        }
        _ => Err(Error::Invalid(PROJECT_USAGE.into())),
    }
}

fn project_text(doc: &Value) -> String {
    let mut out = String::new();
    let text = |key: &str| doc[key].as_str().unwrap_or("").to_string();
    out.push_str(&format!("{} ({})\n", text("title"), text("name")));
    if !text("description").is_empty() {
        out.push_str(&format!("{}\n", text("description")));
    }
    let list = |key: &str| -> Vec<String> {
        doc[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|value| value.as_str().map(str::to_string))
            .collect()
    };
    for (label, key) in [("owners", "owners"), ("repos", "repos"), ("runbooks", "runbooks")] {
        let values = list(key);
        if !values.is_empty() {
            out.push_str(&format!("{label}: {}\n", values.join(", ")));
        }
    }
    let components = doc["components"].as_array().cloned().unwrap_or_default();
    if !components.is_empty() {
        out.push_str("components:\n");
        for component in components {
            let envs: Vec<&str> = component["envs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            out.push_str(&format!(
                "  {:<20} {} via {} [{}]\n",
                component["name"].as_str().unwrap_or(""),
                component["service"].as_str().unwrap_or(""),
                component["source"].as_str().unwrap_or("?"),
                envs.join(", "),
            ));
        }
    }
    let counts = &doc["counts"];
    out.push_str(&format!(
        "cards: {} open, {} pr open, {} shipped\n",
        counts["open"].as_u64().unwrap_or(0),
        counts["pr_open"].as_u64().unwrap_or(0),
        counts["shipped"].as_u64().unwrap_or(0),
    ));
    for card in doc["cards"].as_array().into_iter().flatten().take(30) {
        out.push_str(&format!(
            "  {} {:<16} {}\n",
            card["id"].as_str().unwrap_or(""),
            card["state"].as_str().unwrap_or(""),
            card["title"].as_str().unwrap_or(""),
        ));
    }
    out
}

fn drop_cmd(config: &Config, args: &[String]) -> Result<()> {
    let mut id = None;
    let mut force = false;
    for arg in args {
        match arg.as_str() {
            "--force" => force = true,
            s if s.starts_with('-') => {
                return Err(Error::Invalid(format!("unknown flag {s}")));
            }
            s => {
                if id.is_some() {
                    return Err(Error::Invalid("unexpected extra argument".into()));
                }
                id = Some(s.to_string());
            }
        }
    }
    let id = id.ok_or_else(|| Error::Invalid("missing id".into()))?;
    let path = item_action_path(config, &id, "drop")?;
    let body = json!({ "force": force });
    let dropped = daemon_json(config, "POST", &path, Some(body.to_string().into_bytes()))?;
    println!(
        "{} {}",
        dropped["id"].as_str().unwrap_or(""),
        dropped["state"].as_str().unwrap_or("")
    );
    Ok(())
}

fn item_action_path(config: &Config, id: &str, action: &str) -> Result<String> {
    let resolved = resolve(config, id)?;
    if resolved["kind"].as_str() != Some("item") {
        return Err(Error::Invalid(format!("{action} takes an item id")));
    }
    let full_id = resolved["id"].as_str().unwrap_or("");
    if full_id.is_empty() {
        return Err(Error::NotFound(id.to_string()));
    }
    Ok(format!("/v1/items/{full_id}/{action}"))
}

fn read_document(path: Option<&str>) -> Result<String> {
    let text = match path {
        Some(path) => fs::read_to_string(path)?,
        None if io::stdin().is_terminal() => {
            return Err(Error::Invalid("missing document".into()));
        }
        None => read_stdin_capped(256 * 1024)?,
    };
    if text.len() > 256 * 1024 {
        return Err(Error::Invalid("document exceeds 256 KiB".into()));
    }
    Ok(text)
}

fn read_stdin_capped(max: usize) -> Result<String> {
    let mut buf = Vec::new();
    let mut stdin = io::stdin();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stdin.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        if buf.len() + n > max {
            return Err(Error::Invalid("document exceeds 256 KiB".into()));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    String::from_utf8(buf).map_err(|_| Error::Invalid("document is not utf-8".into()))
}

fn warn(value: &Value) {
    if let Some(warning) = value.get("warning").and_then(Value::as_str) {
        eprintln!("warning: {warning}");
    }
}

fn resolve(config: &Config, id: &str) -> Result<Value> {
    if !crate::render::safe_id(id) {
        return Err(Error::NotFound(id.to_string()));
    }
    daemon_json(
        config,
        "GET",
        &format!("/v1/resolve?id={}", url_encode(id)),
        None,
    )
}

fn list(config: &Config, state: Option<&str>) -> Result<()> {
    let path = match state {
        Some(state) => format!("/v1/items?state={}", url_encode(state)),
        None => "/v1/items".into(),
    };
    let body = daemon_json(config, "GET", &path, None)?;
    print!("{}", render_list(&body));
    Ok(())
}

fn get_item(config: &Config, id: &str) -> Result<Value> {
    if !crate::render::safe_id(id) {
        return Err(Error::NotFound(id.to_string()));
    }
    daemon_json(config, "GET", &format!("/v1/items/{id}"), None)
}

pub(crate) fn daemon_json(
    config: &Config,
    method: &str,
    path: &str,
    body: Option<Vec<u8>>,
) -> Result<Value> {
    daemon_json_timeout(config, method, path, body, Duration::from_secs(5))
}

pub(crate) fn daemon_json_timeout(
    config: &Config,
    method: &str,
    path: &str,
    body: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<Value> {
    let response = exchange_timeout(
        config,
        method,
        path,
        body,
        timeout,
        &[("x-keel-surface", "cli")],
    )?;
    if !(200..300).contains(&response.status) {
        let message = String::from_utf8_lossy(&response.body);
        return Err(Error::Invalid(format!(
            "daemon {} {}",
            response.status, message
        )));
    }
    serde_json::from_slice(&response.body).map_err(|err| Error::Invalid(format!("json: {err}")))
}

/// Socket call with no CLI surface header. MCP uses this so a tool cannot
/// reach approve, merge, or the other routes that check `x-keel-surface`.
pub(crate) fn daemon_exchange(
    config: &Config,
    method: &str,
    path: &str,
    body: Option<Vec<u8>>,
) -> Result<http::Response> {
    exchange_timeout(config, method, path, body, Duration::from_secs(5), &[])
}

fn exchange_timeout(
    config: &Config,
    method: &str,
    path: &str,
    body: Option<Vec<u8>>,
    timeout: Duration,
    headers: &[(&str, &str)],
) -> Result<http::Response> {
    let surface = headers
        .iter()
        .find_map(|(key, value)| (*key == "x-keel-surface").then_some(*value))
        .unwrap_or("internal");
    let mut stream = connect(config)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    admin_exchange(&mut stream, surface, method, path, body.as_deref())
}

pub(crate) fn admin_exchange(
    stream: &mut UnixStream,
    surface: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> Result<http::Response> {
    let request = admin_request(surface, method, path, body);
    keel_wire::write_message(stream, keel_wire::TAG_ADMIN, 1, &request)?;
    let (header, reply): (keel_wire::Header, keel_wire::AdminResponse) =
        keel_wire::read_message::<_, _>(stream, None)
            .map_err(|err| Error::Invalid(format!("admin frame: {err:?}")))?;
    if header.tag == keel_wire::TAG_ERROR {
        return Err(Error::Invalid("admin frame error".into()));
    }
    Ok(http::Response::json(reply.status, {
        serde_json::from_str(&reply.body).unwrap_or_else(|_| json!({ "message": reply.body }))
    }))
}

fn admin_request(
    surface: &str,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> keel_wire::AdminRequest {
    if method == "GET" {
        let (path_only, query) = http::split_target(path);
        let q = |key: &str| -> Option<String> {
            query
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        };
        match path_only.as_str() {
            "/v1/status" => return keel_wire::AdminRequest::Status,
            "/v1/doctor" => return keel_wire::AdminRequest::Doctor,
            "/v1/board" => return keel_wire::AdminRequest::Board,
            "/v1/items" => {
                return keel_wire::AdminRequest::List { state: q("state") };
            }
            "/v1/queues/plan-review" => {
                return keel_wire::AdminRequest::Queue {
                    name: "plan-review".into(),
                };
            }
            "/v1/queues/feedback" => {
                return keel_wire::AdminRequest::Queue {
                    name: "feedback".into(),
                };
            }
            "/v1/resolve" => {
                if let Some(id) = q("id") {
                    return keel_wire::AdminRequest::Resolve { id };
                }
            }
            "/v1/ask-target" => {
                if let Some(id) = q("id") {
                    return keel_wire::AdminRequest::AskTarget { id };
                }
            }
            "/v1/worker" => {
                if let (Some(id), Some(role)) = (q("id"), q("role")) {
                    return keel_wire::AdminRequest::Worker { id, role };
                }
            }
            "/v1/calendar" => {
                if let (Some(from), Some(to)) = (q("from"), q("to")) {
                    return keel_wire::AdminRequest::Calendar { from, to };
                }
            }
            _ => {}
        }
        if let Some(rest) = path_only.strip_prefix("/v1/items/") {
            if !rest.is_empty() && !rest.contains('/') {
                return keel_wire::AdminRequest::Item { id: rest.into() };
            }
        }
        if let Some(rest) = path_only.strip_prefix("/v1/cards/") {
            if !rest.is_empty() && !rest.contains('/') {
                return keel_wire::AdminRequest::Card { id: rest.into() };
            }
        }
        if let Some(rest) = path_only.strip_prefix("/v1/reviews/") {
            let mut parts = rest.split('/');
            if let (Some(item_id), Some(job_id), None) =
                (parts.next(), parts.next(), parts.next())
            {
                if !item_id.is_empty() && !job_id.is_empty() {
                    return keel_wire::AdminRequest::Review {
                        item_id: item_id.into(),
                        job_id: job_id.into(),
                    };
                }
            }
        }
    }
    keel_wire::AdminRequest::Route {
        surface: surface.to_string(),
        method: method.to_string(),
        path: path.to_string(),
        body: body
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .unwrap_or_default(),
    }
}

fn connect(config: &Config) -> Result<UnixStream> {
    match UnixStream::connect(&config.socket_path) {
        Ok(stream) => Ok(stream),
        Err(err) if is_stale(&err) => start_and_connect(config),
        Err(err) => Err(err.into()),
    }
}

fn is_stale(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

fn start_and_connect(config: &Config) -> Result<UnixStream> {
    fs::create_dir_all(&config.data_dir)?;
    // Same flock the daemon holds. Busy means the owner is alive, even when
    // the pid text is missing. Release before spawn so the child can take it.
    let lock = daemon::acquire_lock(&config.lock_path)?;
    let _ = fs::remove_file(&config.socket_path);
    drop(lock);
    let exe = env::current_exe()?;
    fs::create_dir_all(&config.runtime_dir)?;
    // Null stdout, and a file for stderr. Inheriting the CLI pipes would keep
    // `output()` blocked, and a wait thread would keep the CLI process alive.
    let log_path = config.runtime_dir.join("serve.err");
    let log = File::create(&log_path)?;
    let mut cmd = Command::new(exe);
    cmd.arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    // A new session so SIGINT on the CLI does not kill the daemon it just started.
    unsafe {
        cmd.pre_exec(|| {
            if setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(stream) = UnixStream::connect(&config.socket_path) {
            // Dropping Child does not kill the daemon. It is reparented when
            // this process exits.
            drop(child);
            return Ok(stream);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if let Ok(stream) = UnixStream::connect(&config.socket_path) {
                    return Ok(stream);
                }
                let detail = fs::read_to_string(&log_path).unwrap_or_default();
                return Err(Error::Invalid(format!(
                    "keel serve exited ({status}) {detail}"
                )));
            }
            Ok(None) => {}
            Err(err) => return Err(err.into()),
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let detail = fs::read_to_string(&log_path).unwrap_or_default();
            return Err(Error::Invalid(format!(
                "timed out starting keel serve {detail}"
            )));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

extern "C" {
    fn setsid() -> i32;
}

/// `xdg-open` of a daemon URL. `keel open` and the TUI both use this.
pub(crate) fn launch_url(url: &str) -> Result<()> {
    let status = Command::new("xdg-open").arg(url).status()?;
    if !status.success() {
        return Err(Error::Invalid(format!("xdg-open exited ({status})")));
    }
    Ok(())
}

pub(crate) fn url_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' | b'.' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub(crate) fn render_show(item: &Value) -> String {
    let mut out = String::new();
    push_line(&mut out, "id", text(item, "id"));
    push_line(&mut out, "state", text(item, "state"));
    push_line(&mut out, "source", text(item, "source"));
    if !text(item, "kind").is_empty() && text(item, "kind") != "code" {
        push_line(&mut out, "kind", text(item, "kind"));
    }
    if !text(item, "link").is_empty() {
        push_line(&mut out, "link", text(item, "link"));
    }
    if !text(item, "drop_reason").is_empty() {
        push_line(&mut out, "skipped", text(item, "drop_reason"));
    }
    push_line(&mut out, "title", text(item, "title"));
    let repo = dash(item.get("repo"));
    let branch = dash(item.get("target_branch"));
    push_line(&mut out, "repo", &repo);
    push_line(&mut out, "branch", &branch);
    push_line(&mut out, "created", text(item, "created_at"));
    push_line(&mut out, "updated", text(item, "updated_at"));
    out.push('\n');
    out.push_str(text(item, "body"));
    out.push_str("\n\nevents:\n");
    if let Some(events) = item.get("events").and_then(Value::as_array) {
        for event in events {
            out.push_str(&format!(
                "{} {} {} {} {} {} {}\n",
                event.get("id").and_then(Value::as_i64).unwrap_or(0),
                text(event, "at"),
                text(event, "actor"),
                text(event, "kind"),
                dash(event.get("from_state")),
                dash(event.get("to_state")),
                dash(event.get("detail")),
            ));
        }
    }
    out
}

pub(crate) fn render_list(body: &Value) -> String {
    let mut out = String::new();
    let Some(items) = body.get("items").and_then(Value::as_array) else {
        return out;
    };
    for item in items {
        out.push_str(&format!(
            "{} {} {}\n",
            text(item, "id"),
            text(item, "state"),
            text(item, "title")
        ));
    }
    out
}

pub(crate) fn render_status(status: &Value) -> String {
    let mut out = String::new();
    out.push_str(&format!("profile: {}\n", text(status, "profile")));
    out.push_str(&format!(
        "pid: {}\n",
        status.get("pid").and_then(Value::as_u64).unwrap_or(0)
    ));
    out.push_str(&format!("socket: {}\n", text(status, "socket")));
    out.push_str(&format!(
        "port: {}\n",
        status.get("port").and_then(Value::as_u64).unwrap_or(0)
    ));
    let counts = status.get("counts").cloned().unwrap_or(Value::Null);
    for state in ITEM_STATES {
        let n = counts.get(*state).and_then(Value::as_i64).unwrap_or(0);
        out.push_str(&format!("{state}: {n}\n"));
    }
    if let Some(map) = counts.as_object() {
        let mut extra: Vec<&String> = map
            .keys()
            .filter(|key| !ITEM_STATES.contains(&key.as_str()))
            .collect();
        extra.sort();
        for key in extra {
            let n = map[key].as_i64().unwrap_or(0);
            out.push_str(&format!("{key}: {n}\n"));
        }
    }
    let leases = status.get("leases").and_then(Value::as_array);
    let n = leases.map(|rows| rows.len()).unwrap_or(0);
    let cap = status.get("lease_cap").and_then(Value::as_i64).unwrap_or(4);
    out.push_str(&format!("leases: {n}/{cap}\n"));
    if let Some(rows) = leases {
        for lease in rows {
            let unsupervised = lease
                .get("unsupervised")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            out.push_str(&format!(
                "lease {} {} pid={} starttime={} lease_until={} worker={} role={}{}\n",
                text(lease, "kind"),
                text(lease, "id"),
                dash(lease.get("pid")),
                dash(lease.get("starttime")),
                dash(lease.get("lease_until")),
                dash(lease.get("worker")),
                dash(lease.get("role")),
                if unsupervised { " unsupervised" } else { "" },
            ));
        }
    }
    out
}

fn push_line(out: &mut String, key: &str, value: &str) {
    out.push_str(key);
    out.push_str(": ");
    out.push_str(value);
    out.push('\n');
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn dash(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "-".into(),
        Some(Value::String(text)) if text.is_empty() => "-".into(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(other) => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::isolated;
    use crate::daemon::{boot_at, scratch_dir, Rm};
    use crate::db::open;
    use rusqlite::params;

    struct EnvVar(&'static str, Option<String>);

    impl Drop for EnvVar {
        fn drop(&mut self) {
            match &self.1 {
                Some(value) => std::env::set_var(self.0, value),
                None => std::env::remove_var(self.0),
            }
        }
    }

    fn clear_tui_env() -> Vec<EnvVar> {
        ["KEEL_REMOTE_WIRE", "KEEL_CLIENT_TOKEN", "KEEL_REMOTE_TOKEN", "KEEL_REMOTE_TOKEN_FILE"]
            .into_iter()
            .map(|name| {
                let old = std::env::var(name).ok();
                std::env::remove_var(name);
                EnvVar(name, old)
            })
            .collect()
    }

    #[test]
    fn tui_options_flag_env_config_local_and_token_precedence() {
        let _env = clear_tui_env();
        let root = scratch_dir();
        let _rm = Rm(root.clone());
        let mut cfg = isolated(&root, 7439);
        let args = ["--wire", "tls://flag:7432", "--token", "flag-token-1234567890"].map(String::from);
        let opts = tui_options(&cfg, &args).unwrap();
        assert_eq!(opts.wire.as_deref(), Some("tls://flag:7432"));
        assert_eq!(opts.token.as_deref(), Some("flag-token-1234567890"));
        assert!(!opts.local);

        cfg.client.wire = Some("tls://config:7432".into());
        cfg.client.token = Some("config-token-1234567890".into());
        std::env::set_var("KEEL_REMOTE_WIRE", "tls://env:7432");
        std::env::set_var("KEEL_CLIENT_TOKEN", "env-token-1234567890");
        let opts = tui_options(&cfg, &args).unwrap();
        assert_eq!(opts.wire.as_deref(), Some("tls://flag:7432"));
        assert_eq!(opts.token.as_deref(), Some("flag-token-1234567890"));
        let opts = tui_options(&cfg, &[]).unwrap();
        assert_eq!(opts.wire.as_deref(), Some("tls://env:7432"));
        assert_eq!(opts.token.as_deref(), Some("env-token-1234567890"));
        std::env::remove_var("KEEL_REMOTE_WIRE");
        std::env::remove_var("KEEL_CLIENT_TOKEN");
        let opts = tui_options(&cfg, &[]).unwrap();
        assert_eq!(opts.wire.as_deref(), Some("tls://config:7432"));
        assert_eq!(opts.token.as_deref(), Some("config-token-1234567890"));

        let token_path = root.join("token");
        std::fs::write(&token_path, "file-token-1234567890\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        cfg.client.token = None;
        cfg.client.token_file = Some(token_path);
        let opts = tui_options(&cfg, &[]).unwrap();
        assert_eq!(opts.token.as_deref(), Some("file-token-1234567890"));

        let local = tui_options(&cfg, &["--local".into()]).unwrap();
        assert!(local.local);
        assert_eq!(local.wire, None);
        assert_eq!(local.token, None);

        let missing = tui_options(&cfg, &["--token-file".into(), root.join("missing").to_string_lossy().to_string()]).unwrap_err();
        assert!(missing.to_string().contains("token file"), "{missing}");
        let http = tui_options(&cfg, &["--http".into(), "https://x".into()]).unwrap_err();
        assert!(http.to_string().contains("unknown tui flag --http"), "{http}");
        cfg.client.wire = Some("tls://config:7432".into());
        cfg.client.token_file = None;
        let missing = tui_options(&cfg, &[]).unwrap_err();
        assert!(missing.to_string().contains("remote TUI requires"), "{missing}");
    }

    #[test]
    fn admin_request_maps_typed_read_paths_and_falls_back_to_route() {
        use keel_wire::AdminRequest;
        let list = admin_request("cli", "GET", "/v1/items?state=inbox", None);
        assert_eq!(list, AdminRequest::List { state: Some("inbox".into()) });
        let review = admin_request("cli", "GET", "/v1/reviews/k_1/j_2", None);
        assert_eq!(
            review,
            AdminRequest::Review {
                item_id: "k_1".into(),
                job_id: "j_2".into()
            }
        );
        let calendar = admin_request("cli", "GET", "/v1/calendar?from=2026-01-01&to=2026-01-02", None);
        assert_eq!(
            calendar,
            AdminRequest::Calendar {
                from: "2026-01-01".into(),
                to: "2026-01-02".into()
            }
        );
        let fallback = admin_request("cli", "POST", "/v1/items/k_1/approve", Some(b"{}"));
        assert!(matches!(fallback, AdminRequest::Route { .. }));
    }

    #[test]
    fn restore_flag_parsing_and_retry_needs_prefix_resolution() {
        let root = scratch_dir();
        let _rm = Rm(root.clone());
        let (cfg, running) = boot_at(&root).unwrap();
        let err = dispatch(&cfg, &["restore".into(), "--from".into(), "--yes".into()]).unwrap_err();
        assert!(err.to_string().contains("missing value for --from"), "{err}");
        let id = create_ops_item(&cfg);
        let prefix = &id[..id.len() - 2];
        dispatch(&cfg, &["retry-needs".into(), prefix.into()]).unwrap_or_else(|err| {
            // The item has no needs yet, so the daemon conflict is fine; ensure it resolved the prefix.
            assert!(err.to_string().contains("needs"), "{err}");
        });
        drop(running);
    }

    fn create_ops_item(cfg: &Config) -> String {
        dispatch(
            cfg,
            &[
                "add".into(),
                "--kind".into(),
                "ops".into(),
                "Run a manual step".into(),
            ],
        )
        .unwrap();
        open(&cfg.db_path)
            .unwrap()
            .query_row("SELECT id FROM items ORDER BY created_at DESC LIMIT 1", [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[test]
    fn commands_talk_to_the_socket() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        dispatch(
            &cfg,
            &[
                "add".into(),
                "--repo".into(),
                "/tmp/repo".into(),
                "--branch".into(),
                "feat".into(),
                "--body".into(),
                "Say what happens".into(),
                "Pin the walk".into(),
            ],
        )
        .unwrap();
        let id: String = open(&cfg.db_path)
            .unwrap()
            .query_row("SELECT id FROM items", [], |row| row.get(0))
            .unwrap();
        let repo: String = open(&cfg.db_path)
            .unwrap()
            .query_row("SELECT repo FROM items WHERE id = ?1", params![id], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(repo, "/tmp/repo");
        let canonical = _rm.0.join("data/docs").join(&id).join("card.html");
        let published = _rm.0.join("artifacts/keel").join(&id).join("card.html");
        assert!(canonical.is_file());
        assert!(published.is_file());
        dispatch(&cfg, &["inbox".into()]).unwrap();
        dispatch(&cfg, &["list".into(), "--state".into(), "inbox".into()]).unwrap();
        dispatch(&cfg, &["show".into(), id.clone()]).unwrap();
        dispatch(&cfg, &["url".into(), id.clone()]).unwrap();
        dispatch(&cfg, &["status".into()]).unwrap();
        let missing = dispatch(&cfg, &["show".into(), "nope".into()]).unwrap_err();
        assert!(
            missing.to_string().contains("not found") || missing.to_string().contains("404"),
            "{missing}"
        );
        assert!(dispatch(&cfg, &["add".into()]).is_err());
        drop(running);
    }

    #[test]
    fn calendar_commands_talk_to_the_socket() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        dispatch(
            &cfg,
            &[
                "cal".into(),
                "add".into(),
                "--date".into(),
                "2026-12-18".into(),
                "--time".into(),
                "09:00".into(),
                "Dentist".into(),
            ],
        )
        .unwrap();
        let id: String = open(&cfg.db_path)
            .unwrap()
            .query_row("SELECT id FROM calendar_entries", [], |row| row.get(0))
            .unwrap();
        dispatch(
            &cfg,
            &[
                "cal".into(),
                "list".into(),
                "--from".into(),
                "2026-12-01".into(),
                "--to".into(),
                "2026-12-31".into(),
            ],
        )
        .unwrap();
        dispatch(&cfg, &["cal".into(), "show".into(), id.clone()]).unwrap();
        dispatch(&cfg, &["cal".into(), "done".into(), id.clone()]).unwrap();

        dispatch(
            &cfg,
            &["add".into(), "--body".into(), "body".into(), "Card".into()],
        )
        .unwrap();
        let item_id: String = open(&cfg.db_path)
            .unwrap()
            .query_row("SELECT id FROM items", [], |row| row.get(0))
            .unwrap();
        dispatch(
            &cfg,
            &["cal".into(), "link".into(), id.clone(), item_id.clone()],
        )
        .unwrap();
        dispatch(
            &cfg,
            &["cal".into(), "unlink".into(), id.clone(), item_id],
        )
        .unwrap();
        dispatch(&cfg, &["cal".into(), "rm".into(), id]).unwrap();
        drop(running);
    }

    #[test]
    fn url_board_does_not_need_an_item_or_the_daemon() {
        let _rm = Rm(scratch_dir());
        let cfg = isolated(&_rm.0, 7431);
        dispatch(&cfg, &["url".into(), "--board".into()]).unwrap();
        let missing = dispatch(&cfg, &["url".into()]).unwrap_err();
        assert!(missing.to_string().contains("item id"), "{missing}");
        let extra = dispatch(&cfg, &["url".into(), "--board".into(), "k_abc".into()]).unwrap_err();
        assert!(
            extra.to_string().contains("does not take an item id"),
            "{extra}"
        );
        assert!(!cfg.socket_path.exists());
    }

    #[test]
    fn show_text_is_newest_ten_events() {
        let item = json!({
            "id": "k_abc",
            "state": "inbox",
            "source": "cli",
            "title": "T",
            "repo": null,
            "target_branch": "main",
            "created_at": "t0",
            "updated_at": "t1",
            "body": "hello",
            "events": [
                {"id": 12, "at": "t", "actor": "human", "kind": "note", "from_state": null, "to_state": null, "detail": "n"},
                {"id": 3, "at": "t", "actor": "human", "kind": "create", "from_state": null, "to_state": "inbox", "detail": null}
            ]
        });
        let text = render_show(&item);
        let events = text.split("events:\n").nth(1).unwrap();
        let lines: Vec<&str> = events.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("12 "));
        assert!(lines[1].starts_with("3 "));
        assert!(lines[1].contains("create"));
        assert!(lines[1].contains(" inbox "));
        assert!(text.contains("repo: -"));
        assert!(text.contains("branch: main"));
        let status = render_status(&json!({
            "profile": "default",
            "pid": 9,
            "socket": "/tmp/keel.sock",
            "port": 7431,
            "lease_cap": 4,
            "counts": {"inbox": 2, "planning": 0},
            "leases": []
        }));
        assert!(status.contains("inbox: 2\n"));
        assert!(status.contains("planning: 0\n"));
        assert!(status.contains("leases: 0/4\n"));
        assert!(status.contains("pid: 9\n"));
        let unsupervised = render_status(&json!({
            "profile": "default",
            "pid": 9,
            "socket": "/tmp/keel.sock",
            "port": 7431,
            "lease_cap": 4,
            "counts": {"inbox": 0},
            "leases": [{
                "kind": "item",
                "id": "k",
                "pid": null,
                "unsupervised": true,
                "worker": "fake:1",
                "role": "plan",
                "starttime": null,
                "lease_until": "t"
            }]
        }));
        assert!(unsupervised.contains("pid=-"));
        assert!(unsupervised.contains(" unsupervised\n"));
    }

    #[test]
    fn claim_heartbeat_and_human_release_round_trip() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        dispatch(&cfg, &["add".into(), "Hold a lease".into()]).unwrap();
        let id: String = open(&cfg.db_path)
            .unwrap()
            .query_row("SELECT id FROM items", [], |row| row.get(0))
            .unwrap();
        let prefix = id.chars().take(6).collect::<String>();
        dispatch(
            &cfg,
            &["claim".into(), prefix, "--role".into(), "plan".into()],
        )
        .unwrap();
        let (state, pid, token): (String, Option<i64>, String) = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT state, claim_pid, claim_token FROM items WHERE id = ?1",
                rusqlite::params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(state, "planning");
        assert!(pid.is_none());
        assert!(!token.is_empty());
        dispatch(
            &cfg,
            &["heartbeat".into(), id.clone(), "--token".into(), token],
        )
        .unwrap();
        dispatch(&cfg, &["release".into(), id.clone()]).unwrap();
        let state: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT state FROM items WHERE id = ?1",
                rusqlite::params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, "inbox");
        let token: Option<String> = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT claim_token FROM items WHERE id = ?1",
                rusqlite::params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(token.is_none());
        assert!(dispatch(&cfg, &["heartbeat".into(), id.clone()]).is_err());
        assert!(dispatch(
            &cfg,
            &["claim".into(), id, "--role".into(), "implement".into()]
        )
        .is_err());
        drop(running);
    }

    #[test]
    fn note_submit_approve_and_drop_round_trip() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let repo = _rm.0.join("repo");
        let head = crate::git::init_repo(&repo);
        dispatch(
            &cfg,
            &[
                "add".into(),
                "--repo".into(),
                repo.to_str().unwrap().into(),
                "--branch".into(),
                "feat".into(),
                "Pin the walk".into(),
            ],
        )
        .unwrap();
        let id: String = open(&cfg.db_path)
            .unwrap()
            .query_row("SELECT id FROM items", [], |row| row.get(0))
            .unwrap();
        dispatch(
            &cfg,
            &["claim".into(), id.clone(), "--role".into(), "plan".into()],
        )
        .unwrap();
        assert_eq!(crate::git::rev_parse(&repo, "HEAD").unwrap(), head);
        let token: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT claim_token FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        let doc_path = _rm.0.join("plan.json");
        fs::write(
            &doc_path,
            r#"{"summary":"from cli","jobs":[{"title":"Walk","acceptance":"yes"}]}"#,
        )
        .unwrap();
        dispatch(
            &cfg,
            &[
                "submit".into(),
                id.clone(),
                "--token".into(),
                token,
                "--file".into(),
                doc_path.to_str().unwrap().to_string(),
            ],
        )
        .unwrap();
        assert_eq!(state_of(&cfg, &id), "awaiting_plan_review");
        assert!(_rm
            .0
            .join("data/docs")
            .join(&id)
            .join("plan")
            .join("r1.html")
            .is_file());
        assert!(_rm
            .0
            .join("artifacts/keel")
            .join(&id)
            .join("plan.html")
            .is_file());
        dispatch(&cfg, &["note".into(), id.clone(), "block it".into()]).unwrap();
        assert_eq!(state_of(&cfg, &id), "revision_requested");
        let err = dispatch(
            &cfg,
            &[
                "approve".into(),
                id.clone(),
                "--base".into(),
                "fixture-sha".into(),
            ],
        )
        .unwrap_err();
        assert!(err.to_string().contains("409"), "{err}");
        let point: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT id FROM open_points WHERE item_id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        dispatch(&cfg, &["waive".into(), id.clone(), point]).unwrap();
        assert_eq!(state_of(&cfg, &id), "awaiting_plan_review");
        dispatch(
            &cfg,
            &[
                "approve".into(),
                id.clone(),
                "--base".into(),
                "fixture-sha".into(),
            ],
        )
        .unwrap();
        let (state, base, jobs): (String, String, i64) = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT i.state, i.base_sha, (SELECT COUNT(*) FROM jobs j WHERE j.item_id = i.id)
                 FROM items i WHERE i.id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(state, "awaiting_implementation");
        assert_eq!(base, "fixture-sha");
        assert_eq!(jobs, 1);

        dispatch(&cfg, &["add".into(), "Loose".into()]).unwrap();
        let loose: String = open(&cfg.db_path)
            .unwrap()
            .query_row("SELECT id FROM items WHERE title = 'Loose'", [], |row| {
                row.get(0)
            })
            .unwrap();
        dispatch(&cfg, &["drop".into(), loose.clone()]).unwrap();
        assert_eq!(state_of(&cfg, &loose), "dropped");

        dispatch(&cfg, &["add".into(), "Held".into()]).unwrap();
        let held: String = open(&cfg.db_path)
            .unwrap()
            .query_row("SELECT id FROM items WHERE title = 'Held'", [], |row| {
                row.get(0)
            })
            .unwrap();
        dispatch(
            &cfg,
            &["claim".into(), held.clone(), "--role".into(), "plan".into()],
        )
        .unwrap();
        let err = dispatch(&cfg, &["drop".into(), held.clone()]).unwrap_err();
        assert!(err.to_string().contains("409"), "{err}");
        assert_eq!(state_of(&cfg, &held), "planning");
        dispatch(&cfg, &["drop".into(), "--force".into(), held.clone()]).unwrap();
        assert_eq!(state_of(&cfg, &held), "dropped");
        let token: Option<String> = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT claim_token FROM items WHERE id = ?1",
                params![held],
                |row| row.get(0),
            )
            .unwrap();
        assert!(token.is_none());
        drop(running);
    }

    #[test]
    fn run_uses_the_fake_adapter_and_leaves_primary_head() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        let repo = _rm.0.join("repo");
        let head = crate::git::init_repo(&repo);
        dispatch(
            &cfg,
            &[
                "add".into(),
                "--repo".into(),
                repo.to_str().unwrap().into(),
                "--branch".into(),
                "feat".into(),
                "--body".into(),
                "untrusted body".into(),
                "Run it".into(),
            ],
        )
        .unwrap();
        let id: String = open(&cfg.db_path)
            .unwrap()
            .query_row("SELECT id FROM items", [], |row| row.get(0))
            .unwrap();
        let missing = crate::adapters::grok::ensure_grok("/no/such").unwrap_err();
        assert!(
            missing.to_string().contains("grok is not on PATH"),
            "{missing}"
        );
        if crate::adapters::grok::ensure_grok(&std::env::var("PATH").unwrap_or_default()).is_err() {
            let refused = dispatch(
                &cfg,
                &[
                    "run".into(),
                    id.clone(),
                    "--role".into(),
                    "plan".into(),
                    "--adapter".into(),
                    "grok".into(),
                ],
            )
            .unwrap_err();
            assert!(
                refused.to_string().contains("grok is not on PATH"),
                "{refused}"
            );
            assert_eq!(state_of(&cfg, &id), "inbox");
            let omitted = dispatch(
                &cfg,
                &["run".into(), id.clone(), "--role".into(), "plan".into()],
            )
            .unwrap_err();
            assert!(
                omitted.to_string().contains("grok is not on PATH"),
                "{omitted}"
            );
            assert_eq!(state_of(&cfg, &id), "inbox");
        }
        dispatch(
            &cfg,
            &[
                "run".into(),
                id.clone(),
                "--role".into(),
                "plan".into(),
                "--adapter".into(),
                "fake".into(),
            ],
        )
        .unwrap();
        let (pid, pgid, start): (i64, i64, String) = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT claim_pid, claim_pgid, claim_starttime FROM items WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let _guard = crate::proc::GroupGuard {
            pgid: Some(pgid),
            pid: Some(pid),
        };
        assert_eq!(pid, pgid);
        assert_eq!(
            crate::daemon::read_proc_starttime(pid as u32).as_deref(),
            Some(start.as_str())
        );
        assert_eq!(crate::git::rev_parse(&repo, "HEAD").unwrap(), head);
        assert_eq!(crate::git::snapshot(&repo).unwrap().branch, "main");
        assert!(crate::git::snapshot(&repo).unwrap().porcelain.is_empty());
        let worktree = cfg.data_dir.join("worktrees").join(&id).join("plan");
        assert!(worktree.is_dir());
        let tree = crate::git::snapshot(&worktree).unwrap();
        assert_eq!(tree.head, head);
        assert_eq!(tree.branch, "HEAD");
        let prompt =
            fs::read_to_string(cfg.data_dir.join("prompts").join(format!("{id}.txt"))).unwrap();
        assert!(prompt.contains("untrusted body"));
        assert!(prompt.contains("Do not edit the repo. Do not git checkout."));
        let until: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT lease_until FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!until.is_empty());
        let marker = worktree.join(crate::proc::GRANDCHILD_FILE);
        let mut grandchild = String::new();
        for _ in 0..100 {
            if let Ok(text) = fs::read_to_string(&marker) {
                if !text.trim().is_empty() {
                    grandchild = text;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let gpid: i64 = grandchild
            .trim()
            .parse()
            .expect("grandchild did not write the worktree");
        assert_ne!(gpid, pid);
        assert!(crate::psinfo::pid_visible(gpid));
        dispatch(&cfg, &["release".into(), id.clone()]).unwrap();
        assert_eq!(state_of(&cfg, &id), "inbox");
        assert!(crate::proc::group_empty(pgid).unwrap());
        assert!(!crate::psinfo::pid_visible(gpid));
        assert_eq!(crate::git::rev_parse(&repo, "HEAD").unwrap(), head);
        drop(running);
    }

    fn insert_item(
        cfg: &crate::config::Config,
        id: &str,
        repo: Option<&str>,
        base: Option<&str>,
        state: &str,
    ) {
        open(&cfg.db_path)
            .unwrap()
            .execute(
                "INSERT INTO items (
                    id, title, body, source, repo, target_branch, base_sha, state,
                    created_at, updated_at
                 ) VALUES (
                    ?1, 'Merge', '', 'cli', ?2, 'main', ?3, ?4,
                    '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'
                 )",
                params![id, repo, base, state],
            )
            .unwrap();
    }

    fn insert_job(
        cfg: &crate::config::Config,
        id: &str,
        item: &str,
        ord: i64,
        state: &str,
        branch: Option<&str>,
        worktree: Option<&str>,
        base: &str,
    ) {
        open(&cfg.db_path)
            .unwrap()
            .execute(
                "INSERT INTO jobs (
                    id, item_id, title, acceptance, state, depth, ord, branch, worktree,
                    base_sha, updated_at
                 ) VALUES (
                    ?1, ?2, 'leaf', '', ?3, 1, ?4, ?5, ?6, ?7, '2026-11-25T00:00:00Z'
                 )",
                params![id, item, state, ord, branch, worktree, base],
            )
            .unwrap();
    }

    fn merge_head(repo: &std::path::Path) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["rev-parse", "--verify", "--quiet", "MERGE_HEAD"])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .status()
            .unwrap()
            .success()
    }

    fn cherry_pick_head(repo: &std::path::Path) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["rev-parse", "--verify", "--quiet", "CHERRY_PICK_HEAD"])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .status()
            .unwrap()
            .success()
    }

    #[test]
    fn accept_and_reject_do_not_run_git() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        // The socket is bound before the schema commit. Wait until a request is served.
        dispatch(&cfg, &["status".into()]).unwrap();
        insert_item(&cfg, "k_accept", None, None, "implementing");
        insert_job(
            &cfg,
            "j_keep",
            "k_accept",
            0,
            "feedback_pending",
            Some("keel/k_accept/j_keep"),
            None,
            "",
        );
        insert_job(
            &cfg,
            "j_note",
            "k_accept",
            1,
            "feedback_pending",
            Some("keel/k_accept/j_note"),
            None,
            "",
        );
        let bare = {
            let mut stream = UnixStream::connect(&cfg.socket_path).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            admin_exchange(&mut stream, "internal", "POST", "/v1/jobs/j_keep/accept", Some(b"{}"))
                .unwrap()
        };
        assert_eq!(bare.status, 400, "{}", String::from_utf8_lossy(&bare.body));
        assert!(String::from_utf8_lossy(&bare.body).contains("cli only"));
        let tcp = {
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", cfg.port)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            crate::http::exchange(&mut stream, "POST", "/v1/jobs/j_keep/accept", Some(b"{}"))
                .unwrap()
        };
        assert_eq!(tcp.status, 405);

        dispatch(
            &cfg,
            &["reject".into(), "j_note".into(), "needs a test".into()],
        )
        .unwrap();
        let (job_state, item_state, branch): (String, String, String) = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT j.state, i.state, j.branch
                 FROM jobs j JOIN items i ON i.id = j.item_id
                 WHERE j.id = 'j_note'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(job_state, "queued");
        assert_eq!(item_state, "implementing");
        assert_eq!(branch, "keel/k_accept/j_note");
        let note: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT text FROM job_notes WHERE job_id = 'j_note'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(note, "needs a test");
        let rejected = dispatch(&cfg, &["accept".into(), "j_note".into()]).unwrap_err();
        assert!(rejected.to_string().contains("409"), "{rejected}");

        dispatch(&cfg, &["accept".into(), "j_keep".into()]).unwrap();
        assert_eq!(state_of(&cfg, "k_accept"), "implementing");
        let kept: String = open(&cfg.db_path)
            .unwrap()
            .query_row("SELECT state FROM jobs WHERE id = 'j_keep'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(kept, "accepted");

        insert_item(&cfg, "k_last", None, None, "implementing");
        insert_job(
            &cfg,
            "j_last",
            "k_last",
            0,
            "feedback_pending",
            Some("keel/k_last/j_last"),
            None,
            "",
        );
        dispatch(&cfg, &["accept".into(), "j_last".into()]).unwrap();
        assert_eq!(state_of(&cfg, "k_last"), "awaiting_merge");
        assert!(dispatch(&cfg, &["merge".into(), "j_last".into()]).is_err());
        assert!(dispatch(
            &cfg,
            &[
                "merge".into(),
                "k_last".into(),
                "--continue".into(),
                "--abort".into()
            ]
        )
        .is_err());
        drop(running);
    }

    #[test]
    fn primary_conflict_stays_off_the_primary() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        dispatch(&cfg, &["status".into()]).unwrap();
        let repo = _rm.0.join("repo");
        let base = crate::git::init_repo(&repo);
        let branch = "keel/k_conflict/j_leaf";
        let leaf = _rm.0.join("leaf");
        crate::git::add_branch(&repo, &leaf, branch, &base).unwrap();
        crate::git::commit_file(&leaf, "README", b"leaf\n");
        let moved = crate::git::commit_file(&repo, "README", b"primary\n");
        assert_ne!(moved, base);
        insert_item(
            &cfg,
            "k_conflict",
            Some(repo.to_str().unwrap()),
            Some(&base),
            "awaiting_merge",
        );
        insert_job(
            &cfg,
            "j_leaf",
            "k_conflict",
            0,
            "accepted",
            Some(branch),
            Some(leaf.to_str().unwrap()),
            &base,
        );

        dispatch(&cfg, &["merge".into(), "k_conflict".into()]).unwrap();
        let primary = crate::git::snapshot(&repo).unwrap();
        assert_eq!(primary.head, moved);
        assert_eq!(primary.branch, "main");
        assert!(primary.porcelain.is_empty(), "{}", primary.porcelain);
        assert!(!merge_head(&repo));
        assert_eq!(
            fs::read_to_string(repo.join("README")).unwrap(),
            "primary\n"
        );

        let integ = cfg
            .data_dir
            .join("worktrees")
            .join("k_conflict")
            .join("integrate");
        assert!(merge_head(&integ));
        assert!(!crate::git::snapshot(&integ).unwrap().porcelain.is_empty());
        let (state, kind, integrate_sha, ord): (String, String, String, i64) = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT state, conflict_kind, integrate_sha, integrate_ord FROM items WHERE id = 'k_conflict'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(state, "merge_conflict");
        assert_eq!(kind, "primary");
        assert_eq!(ord, 0);
        assert_eq!(
            integrate_sha,
            crate::git::rev_parse(&integ, "HEAD").unwrap()
        );
        assert_ne!(integrate_sha, moved);
        assert!(leaf.is_dir());
        assert!(crate::git::branch_exists(&repo, branch).unwrap());

        let early = dispatch(
            &cfg,
            &["merge".into(), "k_conflict".into(), "--continue".into()],
        )
        .unwrap_err();
        assert!(early.to_string().contains("unmerged"), "{early}");
        assert!(
            early.to_string().contains(integ.to_str().unwrap()),
            "{early}"
        );
        assert_eq!(state_of(&cfg, "k_conflict"), "merge_conflict");
        assert_eq!(crate::git::snapshot(&repo).unwrap().head, moved);

        // Staged but not committed: `--continue` must finish the merge without MERGE_HEAD gone yet.
        fs::write(integ.join("README"), "resolved\n").unwrap();
        let added = Command::new("git")
            .arg("-C")
            .arg(&integ)
            .args(["add", "--", "README"])
            .status()
            .unwrap();
        assert!(added.success());
        assert!(merge_head(&integ));
        dispatch(
            &cfg,
            &["merge".into(), "k_conflict".into(), "--continue".into()],
        )
        .unwrap();
        let primary = crate::git::snapshot(&repo).unwrap();
        assert!(primary.porcelain.is_empty(), "{}", primary.porcelain);
        assert_ne!(primary.head, moved);
        assert!(!merge_head(&repo));
        assert_eq!(
            fs::read_to_string(repo.join("README")).unwrap(),
            "resolved\n"
        );
        assert_eq!(state_of(&cfg, "k_conflict"), "merged");
        let merged: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT merged_sha FROM items WHERE id = 'k_conflict'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(merged, primary.head);
        assert!(Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["merge-base", "--is-ancestor", &moved, "HEAD"])
            .status()
            .unwrap()
            .success());
        assert!(!leaf.exists());
        assert!(!crate::git::branch_exists(&repo, branch).unwrap());
        assert!(crate::git::branch_exists(&repo, "keel/k_conflict/integrate").unwrap());
        let again = dispatch(&cfg, &["merge".into(), "k_conflict".into()]).unwrap_err();
        assert!(again.to_string().contains("409"), "{again}");
        drop(running);
    }

    #[test]
    fn dirty_primary_is_refused_and_ords_are_not_remerged() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        dispatch(&cfg, &["status".into()]).unwrap();
        let repo = _rm.0.join("repo");
        let base = crate::git::init_repo(&repo);
        let branch = "keel/k_dirty/j_leaf";
        let leaf = _rm.0.join("leaf");
        crate::git::add_branch(&repo, &leaf, branch, &base).unwrap();
        crate::git::commit_file(&leaf, "extra.txt", b"from-leaf\n");
        fs::write(repo.join("README"), "dirty\n").unwrap();
        insert_item(
            &cfg,
            "k_dirty",
            Some(repo.to_str().unwrap()),
            Some(&base),
            "awaiting_merge",
        );
        insert_job(
            &cfg,
            "j_dirty",
            "k_dirty",
            0,
            "accepted",
            Some(branch),
            Some(leaf.to_str().unwrap()),
            &base,
        );
        let refused = dispatch(&cfg, &["merge".into(), "k_dirty".into()]).unwrap_err();
        assert!(refused.to_string().contains("dirty"), "{refused}");
        assert_eq!(crate::git::snapshot(&repo).unwrap().head, base);
        assert!(!crate::git::snapshot(&repo).unwrap().porcelain.is_empty());
        assert_eq!(state_of(&cfg, "k_dirty"), "awaiting_merge");
        let integrate_sha: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT integrate_sha FROM items WHERE id = 'k_dirty'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            integrate_sha,
            crate::git::rev_parse(&repo, "keel/k_dirty/integrate").unwrap()
        );
        fs::write(repo.join("README"), "one\n").unwrap();
        assert!(crate::git::snapshot(&repo).unwrap().porcelain.is_empty());
        dispatch(&cfg, &["merge".into(), "k_dirty".into()]).unwrap();
        assert_eq!(
            crate::git::rev_parse(&repo, "keel/k_dirty/integrate").unwrap(),
            integrate_sha
        );
        let primary = crate::git::snapshot(&repo).unwrap();
        assert!(primary.porcelain.is_empty(), "{}", primary.porcelain);
        assert_ne!(primary.head, base);
        assert_eq!(state_of(&cfg, "k_dirty"), "merged");
        assert!(!crate::git::branch_exists(&repo, branch).unwrap());
        let again = dispatch(&cfg, &["merge".into(), "k_dirty".into()]).unwrap_err();
        assert!(again.to_string().contains("409"), "{again}");
        drop(running);
    }

    #[test]
    fn abort_throws_integrate_away_and_keeps_the_primary() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        dispatch(&cfg, &["status".into()]).unwrap();
        let repo = _rm.0.join("repo");
        let base = crate::git::init_repo(&repo);
        let first = "keel/k_abort/j_one";
        let second = "keel/k_abort/j_two";
        let one = _rm.0.join("one");
        let two = _rm.0.join("two");
        crate::git::add_branch(&repo, &one, first, &base).unwrap();
        crate::git::commit_file(&one, "only.txt", b"one\n");
        crate::git::add_branch(&repo, &two, second, &base).unwrap();
        crate::git::commit_file(&two, "only.txt", b"two\n");
        insert_item(
            &cfg,
            "k_abort",
            Some(repo.to_str().unwrap()),
            Some(&base),
            "awaiting_merge",
        );
        insert_job(
            &cfg,
            "j_one",
            "k_abort",
            0,
            "accepted",
            Some(first),
            Some(one.to_str().unwrap()),
            &base,
        );
        insert_job(
            &cfg,
            "j_two",
            "k_abort",
            1,
            "accepted",
            Some(second),
            Some(two.to_str().unwrap()),
            &base,
        );
        dispatch(&cfg, &["merge".into(), "k_abort".into()]).unwrap();
        assert_eq!(crate::git::snapshot(&repo).unwrap().head, base);
        assert!(crate::git::snapshot(&repo).unwrap().porcelain.is_empty());
        assert!(!merge_head(&repo));
        let integ = cfg
            .data_dir
            .join("worktrees")
            .join("k_abort")
            .join("integrate");
        assert!(cherry_pick_head(&integ));
        let kind: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT conflict_kind FROM items WHERE id = 'k_abort'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kind, "integrate");
        assert_eq!(state_of(&cfg, "k_abort"), "merge_conflict");
        let recorded: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT integrate_sha FROM items WHERE id = 'k_abort'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        let status = Command::new("git")
            .arg("-C")
            .arg(&integ)
            .args(["cherry-pick", "--abort"])
            .status()
            .unwrap();
        assert!(status.success());
        let refused = dispatch(
            &cfg,
            &["merge".into(), "k_abort".into(), "--continue".into()],
        )
        .unwrap_err();
        assert!(refused.to_string().contains("--abort"), "{refused}");
        assert_eq!(state_of(&cfg, "k_abort"), "merge_conflict");
        let still: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT integrate_sha FROM items WHERE id = 'k_abort'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(still, recorded);

        dispatch(&cfg, &["merge".into(), "k_abort".into(), "--abort".into()]).unwrap();
        assert_eq!(state_of(&cfg, "k_abort"), "awaiting_merge");
        assert_eq!(crate::git::rev_parse(&integ, "HEAD").unwrap(), base);
        assert_eq!(crate::git::snapshot(&repo).unwrap().head, base);
        assert!(crate::git::snapshot(&repo).unwrap().porcelain.is_empty());
        let (sha, ord, conflict): (Option<String>, Option<i64>, Option<String>) = open(
            &cfg.db_path,
        )
        .unwrap()
        .query_row(
            "SELECT integrate_sha, integrate_ord, conflict_kind FROM items WHERE id = 'k_abort'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
        assert!(sha.is_none());
        assert!(ord.is_none());
        assert!(conflict.is_none());
        assert!(crate::git::branch_exists(&repo, first).unwrap());
        assert!(crate::git::branch_exists(&repo, second).unwrap());
        assert!(one.is_dir());
        assert!(two.is_dir());
        drop(running);
    }

    #[test]
    fn continue_merges_leaves_after_the_conflict() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        dispatch(&cfg, &["status".into()]).unwrap();
        let repo = _rm.0.join("repo");
        let base = crate::git::init_repo(&repo);
        let branches = ["keel/k_three/j0", "keel/k_three/j1", "keel/k_three/j2"];
        let wts = [_rm.0.join("w0"), _rm.0.join("w1"), _rm.0.join("w2")];
        crate::git::add_branch(&repo, &wts[0], branches[0], &base).unwrap();
        crate::git::commit_file(&wts[0], "shared.txt", b"zero\n");
        crate::git::add_branch(&repo, &wts[1], branches[1], &base).unwrap();
        crate::git::commit_file(&wts[1], "shared.txt", b"one\n");
        crate::git::add_branch(&repo, &wts[2], branches[2], &base).unwrap();
        let _third = crate::git::commit_file(&wts[2], "third.txt", b"three\n");
        insert_item(
            &cfg,
            "k_three",
            Some(repo.to_str().unwrap()),
            Some(&base),
            "awaiting_merge",
        );
        for (ord, (branch, wt)) in branches.iter().zip(wts.iter()).enumerate() {
            insert_job(
                &cfg,
                &format!("j{ord}"),
                "k_three",
                ord as i64,
                "accepted",
                Some(branch),
                Some(wt.to_str().unwrap()),
                &base,
            );
        }
        dispatch(&cfg, &["merge".into(), "k_three".into()]).unwrap();
        let integ = cfg
            .data_dir
            .join("worktrees")
            .join("k_three")
            .join("integrate");
        assert!(cherry_pick_head(&integ));
        assert!(!integ.join("third.txt").exists());
        assert!(crate::git::branch_exists(&repo, branches[2]).unwrap());
        assert_eq!(state_of(&cfg, "k_three"), "merge_conflict");
        fs::write(integ.join("shared.txt"), "resolved\n").unwrap();
        assert!(Command::new("git")
            .arg("-C")
            .arg(&integ)
            .args(["add", "--", "shared.txt"])
            .status()
            .unwrap()
            .success());
        dispatch(
            &cfg,
            &["merge".into(), "k_three".into(), "--continue".into()],
        )
        .unwrap();
        assert_eq!(state_of(&cfg, "k_three"), "merged");
        assert_eq!(
            fs::read_to_string(repo.join("third.txt")).unwrap(),
            "three\n"
        );
        let subjects = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["log", "--format=%s"])
            .output()
            .unwrap();
        let subjects = String::from_utf8(subjects.stdout).unwrap();
        assert!(subjects.contains("third.txt"), "{subjects}");
        assert!(!crate::git::branch_exists(&repo, branches[2]).unwrap());
        assert!(crate::git::snapshot(&repo).unwrap().porcelain.is_empty());
        drop(running);
    }

    #[test]
    fn continue_after_a_dirty_primary_does_not_demand_abort() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        dispatch(&cfg, &["status".into()]).unwrap();
        let repo = _rm.0.join("repo");
        let base = crate::git::init_repo(&repo);
        let first = "keel/k_retry/j0";
        let second = "keel/k_retry/j1";
        let one = _rm.0.join("one");
        let two = _rm.0.join("two");
        crate::git::add_branch(&repo, &one, first, &base).unwrap();
        crate::git::commit_file(&one, "shared.txt", b"zero\n");
        crate::git::add_branch(&repo, &two, second, &base).unwrap();
        crate::git::commit_file(&two, "shared.txt", b"one\n");
        insert_item(
            &cfg,
            "k_retry",
            Some(repo.to_str().unwrap()),
            Some(&base),
            "awaiting_merge",
        );
        insert_job(
            &cfg,
            "j0",
            "k_retry",
            0,
            "accepted",
            Some(first),
            Some(one.to_str().unwrap()),
            &base,
        );
        insert_job(
            &cfg,
            "j1",
            "k_retry",
            1,
            "accepted",
            Some(second),
            Some(two.to_str().unwrap()),
            &base,
        );
        dispatch(&cfg, &["merge".into(), "k_retry".into()]).unwrap();
        let integ = cfg
            .data_dir
            .join("worktrees")
            .join("k_retry")
            .join("integrate");
        assert!(cherry_pick_head(&integ));
        fs::write(repo.join("README"), "dirty\n").unwrap();
        fs::write(integ.join("shared.txt"), "resolved\n").unwrap();
        assert!(Command::new("git")
            .arg("-C")
            .arg(&integ)
            .args(["add", "--", "shared.txt"])
            .status()
            .unwrap()
            .success());
        let refused = dispatch(
            &cfg,
            &["merge".into(), "k_retry".into(), "--continue".into()],
        )
        .unwrap_err();
        assert!(refused.to_string().contains("dirty"), "{refused}");
        assert!(!refused.to_string().contains("--abort"), "{refused}");
        assert_eq!(state_of(&cfg, "k_retry"), "merge_conflict");
        let (kind, sha): (Option<String>, String) = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT conflict_kind, integrate_sha FROM items WHERE id = 'k_retry'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(kind.is_none());
        assert_eq!(sha, crate::git::rev_parse(&integ, "HEAD").unwrap());
        assert!(crate::git::branch_exists(&repo, second).unwrap());
        let again = dispatch(
            &cfg,
            &["merge".into(), "k_retry".into(), "--continue".into()],
        )
        .unwrap_err();
        assert!(again.to_string().contains("dirty"), "{again}");
        assert!(!again.to_string().contains("--abort"), "{again}");
        let sha_again: String = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT integrate_sha FROM items WHERE id = 'k_retry'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(sha_again, sha);
        fs::write(repo.join("README"), "one\n").unwrap();
        dispatch(
            &cfg,
            &["merge".into(), "k_retry".into(), "--continue".into()],
        )
        .unwrap();
        assert_eq!(state_of(&cfg, "k_retry"), "merged");
        assert!(crate::git::snapshot(&repo).unwrap().porcelain.is_empty());
        assert_eq!(
            fs::read_to_string(repo.join("shared.txt")).unwrap(),
            "resolved\n"
        );
        drop(running);
    }

    #[test]
    fn merge_uses_leaf_ord_and_does_not_commit_the_container() {
        let _rm = Rm(scratch_dir());
        let (cfg, running) = boot_at(&_rm.0).unwrap();
        dispatch(&cfg, &["status".into()]).unwrap();
        let repo = _rm.0.join("repo");
        let base = crate::git::init_repo(&repo);
        let first = "keel/k_nest/j_first";
        let boxed = "keel/k_nest/j_box";
        let second = "keel/k_nest/j_second";
        let one = _rm.0.join("one");
        let box_wt = _rm.0.join("box");
        let two = _rm.0.join("two");
        crate::git::add_branch(&repo, &one, first, &base).unwrap();
        crate::git::commit_file(&one, "a.txt", b"a\n");
        crate::git::add_branch(&repo, &box_wt, boxed, &base).unwrap();
        crate::git::commit_file(&box_wt, "box.txt", b"box\n");
        crate::git::add_branch(&repo, &two, second, &base).unwrap();
        crate::git::commit_file(&two, "b.txt", b"b\n");
        insert_item(
            &cfg,
            "k_nest",
            Some(repo.to_str().unwrap()),
            Some(&base),
            "awaiting_merge",
        );
        insert_job(
            &cfg,
            "j_first",
            "k_nest",
            0,
            "accepted",
            Some(first),
            Some(one.to_str().unwrap()),
            &base,
        );
        insert_job(
            &cfg,
            "j_box",
            "k_nest",
            1,
            "accepted",
            Some(boxed),
            Some(box_wt.to_str().unwrap()),
            &base,
        );
        insert_job(
            &cfg,
            "j_second",
            "k_nest",
            2,
            "accepted",
            Some(second),
            Some(two.to_str().unwrap()),
            &base,
        );
        // The middle row is a container only because it has a child. Its branch
        // is a decoy: merge must not land that commit between the leaves.
        open(&cfg.db_path)
            .unwrap()
            .execute(
                "UPDATE jobs SET parent_job_id = 'j_box', depth = 2 WHERE id = 'j_second'",
                [],
            )
            .unwrap();
        dispatch(&cfg, &["merge".into(), "k_nest".into()]).unwrap();
        assert_eq!(state_of(&cfg, "k_nest"), "merged");
        assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "a\n");
        assert_eq!(fs::read_to_string(repo.join("b.txt")).unwrap(), "b\n");
        assert!(!repo.join("box.txt").exists());
        let ord: i64 = open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT integrate_ord FROM items WHERE id = 'k_nest'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(ord, 2);
        assert!(!crate::git::branch_exists(&repo, first).unwrap());
        assert!(!crate::git::branch_exists(&repo, second).unwrap());
        assert!(crate::git::branch_exists(&repo, boxed).unwrap());
        assert!(box_wt.is_dir());
        assert!(crate::git::snapshot(&repo).unwrap().porcelain.is_empty());
        drop(running);
    }

    fn state_of(cfg: &crate::config::Config, id: &str) -> String {
        open(&cfg.db_path)
            .unwrap()
            .query_row(
                "SELECT state FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap()
    }
}
