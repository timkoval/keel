use super::*;
use crate::config::isolated;
use crate::state::RawIntake;
use std::os::unix::net::UnixListener as StdUnix;

#[test]
fn auto_plan_starts_once_and_a_trust_block_names_the_repo() {
    assert_eq!(
        with_trust_repo("herdr agent prompt: agent_not_ready", None),
        "herdr agent prompt: agent_not_ready"
    );
    assert_eq!(
        with_trust_repo("herdr agent prompt: agent_not_ready", Some("/src/plutus")),
        "herdr agent prompt: agent_not_ready; trust the repository: /src/plutus"
    );
    assert_eq!(
        with_trust_repo("claude is not on PATH", Some("/src/plutus")),
        "claude is not on PATH"
    );

    let mut conn = crate::db::open_in_memory().unwrap();
    let raw = RawIntake {
        source: "teams".into(),
        external_id: None,
        title: "Rotate the key".into(),
        body: "body".into(),
        repo: None,
        target_branch: None,
        kind: "ops".into(),
        drop_reason: None,
        link: None,
        adapter: None,
        reply_target: None,
        project: None,
    };
    let id = state::create_item(&mut conn, raw.clone()).unwrap();
    let teams = BTreeSet::from(["teams".to_string()]);
    assert!(wants_auto_plan(&conn, &id, &teams).unwrap());
    assert!(!wants_auto_plan(&conn, &id, &BTreeSet::new()).unwrap());
    conn.execute(
        "INSERT INTO events (at, actor, item_id, kind, detail)
         VALUES ('2026-12-04T00:00:00Z', 'daemon', ?1, 'claim', 'plan')",
        params![id],
    )
    .unwrap();
    assert!(!wants_auto_plan(&conn, &id, &teams).unwrap());
    conn.execute(
        "INSERT INTO events (at, actor, item_id, kind, detail)
         VALUES ('2026-12-04T00:00:00Z', 'daemon', ?1, 'release', '')",
        params![id],
    )
    .unwrap();
    assert!(wants_auto_plan(&conn, &id, &teams).unwrap());
    conn.execute(
        "INSERT INTO events (at, actor, item_id, kind, detail)
         VALUES ('2026-12-04T00:00:01Z', 'daemon', ?1, 'claim', 'plan')",
        params![id],
    )
    .unwrap();
    assert!(!wants_auto_plan(&conn, &id, &teams).unwrap());
    // Another step's restart does not reopen this plan.
    conn.execute(
        "INSERT INTO events (at, actor, item_id, kind, detail, from_state)
         VALUES ('2026-12-04T00:00:02Z', 'reaper', ?1, 'release', 'restart', 'implementing')",
        params![id],
    )
    .unwrap();
    assert!(!wants_auto_plan(&conn, &id, &teams).unwrap());
    conn.execute(
        "INSERT INTO events (at, actor, item_id, kind, detail, from_state)
         VALUES ('2026-12-04T00:00:03Z', 'reaper', ?1, 'release', 'restart', 'planning')",
        params![id],
    )
    .unwrap();
    assert!(wants_auto_plan(&conn, &id, &teams).unwrap());
    conn.execute(
        "INSERT INTO events (at, actor, item_id, kind, detail, from_state)
         VALUES ('2026-12-04T00:00:04Z', 'daemon', ?1, 'claim', 'plan', 'inbox'),
                ('2026-12-04T00:00:05Z', 'human', ?1, 'release', '', 'planning')",
        params![id],
    )
    .unwrap();
    assert!(!wants_auto_plan(&conn, &id, &teams).unwrap());
    assert!(!pending_restart(&conn, &id, "preparing", "prepare").unwrap());
    conn.execute(
        "INSERT INTO events (at, actor, item_id, kind, detail, from_state)
         VALUES ('2026-12-04T00:00:06Z', 'reaper', ?1, 'release', 'restart', 'preparing')",
        params![id],
    )
    .unwrap();
    assert!(pending_restart(&conn, &id, "preparing", "prepare").unwrap());
    conn.execute(
        "INSERT INTO events (at, actor, item_id, kind, detail)
         VALUES ('2026-12-04T00:00:07Z', 'daemon', ?1, 'claim', 'prepare')",
        params![id],
    )
    .unwrap();
    assert!(!pending_restart(&conn, &id, "preparing", "prepare").unwrap());

    let mut board = raw.clone();
    board.source = "board".into();
    let unfiled = state::create_item(&mut conn, board).unwrap();
    assert!(!wants_auto_plan(&conn, &unfiled, &teams).unwrap());
    conn.execute("UPDATE items SET filed = 1 WHERE id = ?1", params![unfiled])
        .unwrap();
    let board_sources = BTreeSet::from(["board".to_string()]);
    assert!(wants_auto_plan(&conn, &unfiled, &board_sources).unwrap());
}

#[test]
fn a_person_can_start_a_plan_that_auto_plan_left_stopped() {
    let mut conn = crate::db::open_in_memory().unwrap();
    let raw = RawIntake {
        source: "teams".into(),
        external_id: None,
        title: "Check the logs".into(),
        body: "body".into(),
        repo: None,
        target_branch: None,
        kind: "code".into(),
        drop_reason: None,
        link: None,
        adapter: None,
        reply_target: None,
        project: None,
    };
    let id = state::create_item(&mut conn, raw.clone()).unwrap();
    conn.execute(
        "INSERT INTO events (at, actor, item_id, kind, detail)
         VALUES ('2026-12-21T13:03:54Z', 'dispatcher', ?1, 'claim', 'plan')",
        params![id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO events (at, actor, item_id, kind, detail)
         VALUES ('2026-12-21T13:05:11Z', 'human', ?1, 'release', '')",
        params![id],
    )
    .unwrap();
    let teams = BTreeSet::from(["teams".to_string()]);
    assert!(!wants_auto_plan(&conn, &id, &teams).unwrap());
    plan_ready(&conn, &id).unwrap();

    conn.execute("UPDATE items SET state = 'planning' WHERE id = ?1", params![id])
        .unwrap();
    let err = plan_ready(&conn, &id).unwrap_err().to_string();
    assert!(err.contains("only from inbox"), "{err}");

    let mut board = raw;
    board.source = "board".into();
    let unfiled = state::create_item(&mut conn, board).unwrap();
    let err = plan_ready(&conn, &unfiled).unwrap_err().to_string();
    assert!(err.contains("not filed yet"), "{err}");
    assert!(matches!(plan_ready(&conn, "k_missing"), Err(Error::NotFound(_))));
}

#[test]
fn the_plan_route_is_for_a_person_not_a_tool() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let item = post_item(&cfg, "Plan me", "body");
    let id = item["id"].as_str().unwrap();
    let tool = post(&cfg, &format!("/v1/items/{id}/plan"), json!({}));
    assert_ne!(tool.status, 200, "{}", String::from_utf8_lossy(&tool.body));

    // A pull request links only to a merged card, and only from a person.
    let url = json!({"url": "https://github.com/example/repo/pull/1"});
    let tool = post(&cfg, &format!("/v1/items/{id}/pr"), url.clone());
    assert_ne!(tool.status, 200, "{}", String::from_utf8_lossy(&tool.body));
    let early = post_cli(&cfg, &format!("/v1/items/{id}/pr"), url);
    assert_eq!(early.status, 409, "{}", String::from_utf8_lossy(&early.body));
    assert!(String::from_utf8_lossy(&early.body).contains("merged card"));
    drop(running);
}

#[test]
fn a_review_claim_released_a_second_later_never_ran() {
    let conn = crate::db::open_in_memory().unwrap();
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    let add = |at: &str, kind: &str, detail: &str| {
        conn.execute(
            "INSERT INTO events (at, actor, item_id, job_id, kind, from_state, to_state, detail)
             VALUES (?1, 'x', 'k_1', 'j_1', ?2, 'ready_for_review', 'in_review', ?3)",
            params![at, kind, detail],
        )
        .unwrap();
    };
    add("2026-12-29T12:25:07Z", "claim", "review");
    add("2026-12-29T12:25:08Z", "release", "");
    assert_eq!(open_claim_at(&conn, "job_id", "j_1", "review", "in_review", 5).unwrap(), None);
    // With no grace (plans), only a release in the same second is dropped.
    assert!(open_claim_at(&conn, "job_id", "j_1", "review", "in_review", 0).unwrap().is_some());
    // A review that ran for a minute still counts.
    add("2026-12-29T12:30:00Z", "claim", "review");
    add("2026-12-29T12:31:00Z", "release", "");
    assert_eq!(
        open_claim_at(&conn, "job_id", "j_1", "review", "in_review", 5).unwrap().as_deref(),
        Some("2026-12-29T12:30:00Z")
    );
}

#[test]
fn project_files_tag_new_cards_and_a_person_moves_them() {
    let _rm = Rm(scratch_dir());
    let dir = _rm.0.join("config/projects");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("pilot.toml"),
        "title = \"Pilot\"\nkeywords = \"homepage\"\n\n[component.iris]\nsource = \"inframind\"\nservice = \"iris-backend\"\nenvs = \"uat\"\n",
    )
    .unwrap();
    fs::write(dir.join("Broken.toml"), "nope\n").unwrap();
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let json_of = |response: Response| -> Value {
        assert_eq!(response.status, 200, "{}", String::from_utf8_lossy(&response.body));
        serde_json::from_slice(&response.body).unwrap()
    };
    let tagged = post_item(&cfg, "Homepage balance late", "body");
    let tagged = tagged["id"].as_str().unwrap().to_string();
    let plain = post_item(&cfg, "Fix lint", "body");
    let plain = plain["id"].as_str().unwrap().to_string();
    let item = json_of(api(&cfg, "GET", &format!("/v1/items/{tagged}"), None));
    assert_eq!(item["project"], "pilot");

    let list = json_of(api(&cfg, "GET", "/v1/projects", None));
    let row = |name: &str| {
        list["projects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == name)
            .cloned()
            .unwrap()
    };
    assert_eq!(row("pilot")["counts"]["open"], 1);
    assert_eq!(row("pilot")["components"], 1);
    assert_eq!(row("quick")["counts"]["open"], 1);
    assert_eq!(list["errors"].as_array().unwrap().len(), 1);

    // Moving a card is a person's act.
    let path = format!("/v1/items/{plain}/project");
    let tool = post(&cfg, &path, json!({"project": "pilot"}));
    assert_ne!(tool.status, 200);
    json_of(post_cli(&cfg, &path, json!({"project": "pilot"})));
    let show = json_of(api(&cfg, "GET", "/v1/projects/pilot", None));
    assert_eq!(show["cards"].as_array().unwrap().len(), 2);
    assert_eq!(show["components"][0]["service"], "iris-backend");
    json_of(post_cli(&cfg, &path, json!({"project": ""})));
    let quick = json_of(api(&cfg, "GET", "/v1/projects/quick", None));
    assert!(quick["cards"].as_array().unwrap().iter().any(|card| card["id"] == plain.as_str()));
    assert_eq!(api(&cfg, "GET", "/v1/projects/nope", None).status, 404);
    drop(running);
}

#[test]
fn lost_sessions_skip_a_cli_claim_and_an_unexpired_timer_row() {
    let mut conn = crate::db::open_in_memory().unwrap();
    let raw = RawIntake {
        source: "cli".into(),
        external_id: None,
        title: "Held".into(),
        body: "body".into(),
        repo: None,
        target_branch: None,
        kind: "code".into(),
        drop_reason: None,
        link: None,
        adapter: None,
        reply_target: None,
        project: None,
    };
    let cli = state::create_item(&mut conn, raw.clone()).unwrap();
    state::claim_item(
        &mut conn,
        &cli,
        state::ClaimSpec::daemon("cli:one", state::Role::Plan),
    )
    .unwrap();
    let claude = state::create_item(&mut conn, raw.clone()).unwrap();
    state::claim_item(
        &mut conn,
        &claude,
        state::ClaimSpec::daemon("claude:one", state::Role::Plan),
    )
    .unwrap();
    let grok = state::create_item(&mut conn, raw).unwrap();
    state::claim_item(
        &mut conn,
        &grok,
        state::ClaimSpec::daemon("grok:one", state::Role::Plan),
    )
    .unwrap();
    let startup = lost_sessions(&conn, false).unwrap();
    let ids: Vec<_> = startup.iter().map(|row| row.id.clone()).collect();
    assert!(ids.contains(&claude), "{ids:?}");
    assert!(ids.contains(&grok), "{ids:?}");
    assert!(!ids.contains(&cli), "{ids:?}");
    conn.execute("UPDATE items SET lease_until = '2999-01-01T00:00:00Z'", [])
        .unwrap();
    assert!(lost_sessions(&conn, true).unwrap().is_empty());
    conn.execute(
        "UPDATE items SET lease_until = '2000-01-01T00:00:00Z' WHERE id = ?1",
        params![claude],
    )
    .unwrap();
    let expired = lost_sessions(&conn, true).unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].id, claude);
    assert!(expired[0].claude);
    assert_eq!(expired[0].role, state::Role::Plan);
}

#[test]
fn an_omitted_project_uses_config_and_an_explicit_tag_wins() {
    let _rm = Rm(scratch_dir());
    let mut cfg = isolated(&_rm.0, free_port());
    cfg.project = Some("plant".into());
    let running = Running::start(cfg.clone()).unwrap();

    let created = api(
        &cfg,
        "POST",
        "/v1/items",
        Some(br#"{"title":"From config","body":"b"}"#),
    );
    assert_eq!(
        created.status,
        200,
        "{}",
        String::from_utf8_lossy(&created.body)
    );
    let created: Value = serde_json::from_slice(&created.body).unwrap();
    let id = created["id"].as_str().unwrap();
    let shown = api(&cfg, "GET", &format!("/v1/items/{id}"), None);
    let shown: Value = serde_json::from_slice(&shown.body).unwrap();
    assert_eq!(shown["project"], "plant");
    let card =
        String::from_utf8(tcp(&cfg, "GET", &format!("/i/{id}/card"), None).body).unwrap();
    assert!(card.contains("<span class=\"chip\">#plant</span>"));
    let board = String::from_utf8(tcp(&cfg, "GET", "/board", None).body).unwrap();
    assert!(board.contains("<span class=\"tag\">#plant</span>"));

    let named = api(
        &cfg,
        "POST",
        "/v1/items",
        Some(b"{\"title\":\"Named\",\"body\":\"b\",\"project\":\"#Other\"}"),
    );
    assert_eq!(
        named.status,
        200,
        "{}",
        String::from_utf8_lossy(&named.body)
    );
    let named: Value = serde_json::from_slice(&named.body).unwrap();
    let named_id = named["id"].as_str().unwrap();
    let shown = api(&cfg, "GET", &format!("/v1/items/{named_id}"), None);
    let shown: Value = serde_json::from_slice(&shown.body).unwrap();
    assert_eq!(shown["project"], "other");

    let cleared = api(
        &cfg,
        "POST",
        "/v1/items",
        Some(br#"{"title":"Clear","body":"b","project":""}"#),
    );
    assert_eq!(
        cleared.status,
        200,
        "{}",
        String::from_utf8_lossy(&cleared.body)
    );
    let cleared: Value = serde_json::from_slice(&cleared.body).unwrap();
    let cleared_id = cleared["id"].as_str().unwrap();
    let shown = api(&cfg, "GET", &format!("/v1/items/{cleared_id}"), None);
    let shown: Value = serde_json::from_slice(&shown.body).unwrap();
    assert!(shown["project"].is_null());
    let card = String::from_utf8(tcp(&cfg, "GET", &format!("/i/{cleared_id}/card"), None).body)
        .unwrap();
    assert!(!card.contains("#plant"));
    assert!(!card.contains("#other"));

    let bad = api(
        &cfg,
        "POST",
        "/v1/items",
        Some(b"{\"title\":\"Bad\",\"body\":\"b\",\"project\":\"##no\"}"),
    );
    assert_eq!(bad.status, 400, "{}", String::from_utf8_lossy(&bad.body));
    assert!(String::from_utf8_lossy(&bad.body).contains("project"));
    drop(running);
}

#[test]
fn a_frame_ping_shares_the_socket_with_http_and_the_document_port_stays_http() {
    let root = scratch_dir();
    let _rm = Rm(root.clone());
    let (cfg, running) = boot_at(&root).unwrap();
    let mut stream = UnixStream::connect(&cfg.socket_path).unwrap();
    keel_wire::write_message(
        &mut stream,
        keel_wire::TAG_REQUEST,
        4,
        &keel_wire::Request::Ping,
    )
    .unwrap();
    let (header, response): (keel_wire::Header, keel_wire::Response) =
        keel_wire::read_message(&mut stream, None).unwrap();
    assert_eq!(header.corr, 4);
    assert_eq!(response, keel_wire::Response::Pong);
    keel_wire::write_message(
        &mut stream,
        keel_wire::TAG_REQUEST,
        5,
        &keel_wire::Request::Board,
    )
    .unwrap();
    let (_, board): (keel_wire::Header, keel_wire::Response) =
        keel_wire::read_message(&mut stream, None).unwrap();
    assert_eq!(
        board,
        keel_wire::Response::Board(keel_wire::BoardSnap {
            items: Vec::new(),
            permits: Vec::new(),
            plan_review: Vec::new(),
            feedback: Vec::new(),
        })
    );
    drop(stream);
    let status = api(&cfg, "GET", "/v1/status", None);
    assert_eq!(status.status, 200);
    let mut tcp = std::net::TcpStream::connect(("127.0.0.1", cfg.port)).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    tcp.set_write_timeout(Some(Duration::from_secs(3))).unwrap();
    keel_wire::write_message(
        &mut tcp,
        keel_wire::TAG_REQUEST,
        1,
        &keel_wire::Request::Ping,
    )
    .unwrap();
    std::io::Write::write_all(&mut tcp, b"\r\n\r\n").unwrap();
    let response = http::read_response(&mut tcp).unwrap();
    assert_ne!(response.status, 200);
    assert!(!response.body.starts_with(&[0]));
    drop(running);
}

fn api(cfg: &Config, method: &str, path: &str, body: Option<&[u8]>) -> Response {
    let mut stream = UnixStream::connect(&cfg.socket_path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    crate::cli::admin_exchange(&mut stream, "internal", method, path, body).unwrap()
}

#[test]
fn the_unix_socket_rejects_raw_http() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let mut stream = UnixStream::connect(&cfg.socket_path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .write_all(b"GET /v1/status HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let mut buf = [0u8; 16];
    let read = stream.read(&mut buf).unwrap_or(0);
    assert_eq!(read, 0, "unix socket answered HTTP: {:?}", &buf[..read]);
    let log = fs::read_to_string(cfg.data_dir.join("logs/daemon.log")).unwrap_or_default();
    assert!(log.contains("frame rejected bad magic"), "{log}");
    drop(running);
}

fn tcp(cfg: &Config, method: &str, path: &str, body: Option<&[u8]>) -> Response {
    tcp_with(cfg, method, path, body, &[])
}

fn tcp_with(
    cfg: &Config,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    headers: &[(&str, &str)],
) -> Response {
    let mut stream = TcpStream::connect(("127.0.0.1", cfg.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    http::exchange_with(&mut stream, method, path, body, headers).unwrap()
}

fn raw_head(cfg: &Config, path: &str) -> (u16, Vec<(String, String)>) {
    let mut stream = TcpStream::connect(("127.0.0.1", cfg.port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    write!(stream, "HEAD {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk).unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.split("\r\n");
    let status: u16 = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    (status, headers)
}

fn post_item(cfg: &Config, title: &str, body: &str) -> Value {
    let payload = json!({
        "source": "cli",
        "title": title,
        "body": body,
    });
    let response = api(
        cfg,
        "POST",
        "/v1/items",
        Some(payload.to_string().as_bytes()),
    );
    assert_eq!(
        response.status,
        200,
        "{}",
        String::from_utf8_lossy(&response.body)
    );
    serde_json::from_slice(&response.body).unwrap()
}

#[test]
fn dead_pid_and_stale_socket_are_replaced() {
    let _rm = Rm(scratch_dir());
    let cfg = isolated(&_rm.0, free_port());
    fs::create_dir_all(&cfg.data_dir).unwrap();
    fs::create_dir_all(&cfg.runtime_dir).unwrap();
    fs::write(&cfg.lock_path, "2147483646 1\n").unwrap();
    assert!(!crate::psinfo::pid_visible(2_147_483_646));
    let listener = StdUnix::bind(&cfg.socket_path).unwrap();
    drop(listener);
    let running = Running::start(cfg.clone()).unwrap();
    let text = fs::read_to_string(&cfg.lock_path).unwrap();
    let start = read_proc_starttime(std::process::id()).unwrap();
    assert_eq!(text.trim(), format!("{} {start}", std::process::id()));
    let mode = fs::metadata(&cfg.socket_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let dir_mode = fs::metadata(&cfg.data_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert!(loopback_only(cfg.port));
    drop(running);
}

#[test]
fn held_flock_does_not_open_the_database_or_unlink_the_socket() {
    let _rm = Rm(scratch_dir());
    let cfg = isolated(&_rm.0, free_port());
    fs::create_dir_all(&cfg.data_dir).unwrap();
    fs::create_dir_all(&cfg.runtime_dir).unwrap();
    let held = acquire_lock(&cfg.lock_path).unwrap();
    let listener = StdUnix::bind(&cfg.socket_path).unwrap();
    drop(listener);
    let err = match Running::start(cfg.clone()) {
        Err(err) => err,
        Ok(_running) => panic!("daemon started while the database lock was held"),
    };
    assert!(err.to_string().contains("already running"), "{err}");
    assert!(!cfg.db_path.exists());
    assert!(cfg.socket_path.exists());
    drop(held);
}

#[test]
fn second_serve_loses_the_database_flock() {
    let _rm = Rm(scratch_dir());
    let cfg = isolated(&_rm.0, free_port());
    let running = Running::start(cfg.clone()).unwrap();
    let real = read_proc_starttime(std::process::id()).unwrap();
    let text = fs::read_to_string(&cfg.lock_path).unwrap();
    assert_eq!(text.trim(), format!("{} {real}", std::process::id()));
    let stop = AtomicBool::new(false);
    let again = serve(&cfg, &stop).expect_err("second daemon");
    assert!(again.to_string().contains("already running"), "{again}");
    let text = fs::read_to_string(&cfg.lock_path).unwrap();
    assert_eq!(text.trim(), format!("{} {real}", std::process::id()));
    assert!(cfg.socket_path.exists());
    drop(running);
}

#[test]
fn intake_card_queue_and_get_only_port() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let created = post_item(&cfg, "Pin <walk>", "</script> & more");
    let id = created["id"].as_str().unwrap().to_string();
    let card_url = created["card_url"].as_str().unwrap();
    assert_eq!(card_url, cfg.card_url(&id));

    let canonical = fs::read_to_string(cfg.docs_dir.join(&id).join("card.html")).unwrap();
    let published =
        fs::read_to_string(cfg.publish_root.join("keel").join(&id).join("card.html")).unwrap();
    assert_eq!(canonical, published);
    assert!(canonical.contains("kind"));
    assert!(canonical.contains(&id));
    assert!(!canonical.contains("</script><script>"));
    assert!(canonical.contains("Pin &lt;walk&gt;"));

    let card = tcp(&cfg, "GET", &format!("/i/{id}/card"), None);
    assert_eq!(card.status, 200);
    assert_eq!(card.body, canonical.as_bytes());

    let health = tcp(&cfg, "GET", "/health", None);
    assert_eq!(health.status, 200);
    assert_eq!(health.body, br#"{"ok":true}"#);

    let posted = tcp(
        &cfg,
        "POST",
        "/v1/items",
        Some(br#"{"title":"nope","body":"x"}"#),
    );
    assert_eq!(posted.status, 405);
    let sneaky = tcp(&cfg, "POST", "/health", Some(b"{}"));
    assert_eq!(sneaky.status, 405);
    let head = tcp(&cfg, "HEAD", "/health", None);
    assert_eq!(head.status, 405);
    assert!(String::from_utf8_lossy(&head.body).contains("method not allowed"));
    let head_unix = api(&cfg, "HEAD", "/v1/status", None);
    assert_eq!(head_unix.status, 405);
    let counts_on_tcp = tcp(&cfg, "GET", "/v1/status", None);
    assert_eq!(counts_on_tcp.status, 404);

    let dup = api(
        &cfg,
        "POST",
        "/v1/items",
        Some(
            json!({"source":"cli","external_id":"ext-1","title":"Once","body":""})
                .to_string()
                .as_bytes(),
        ),
    );
    assert_eq!(dup.status, 200);
    let first: Value = serde_json::from_slice(&dup.body).unwrap();
    let again = api(
        &cfg,
        "POST",
        "/v1/items",
        Some(
            json!({"source":"cli","external_id":"ext-1","title":"Once","body":"ignored"})
                .to_string()
                .as_bytes(),
        ),
    );
    let second: Value = serde_json::from_slice(&again.body).unwrap();
    assert_eq!(first["id"], second["id"]);

    let listed = api(&cfg, "GET", "/v1/items?state=inbox", None);
    let listed: Value = serde_json::from_slice(&listed.body).unwrap();
    assert!(listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["id"] == id));

    let show = api(&cfg, "GET", &format!("/v1/items/{id}"), None);
    let show: Value = serde_json::from_slice(&show.body).unwrap();
    assert_eq!(show["events"][0]["kind"], "create");
    assert_eq!(show["events"][0]["to_state"], "inbox");

    let status = api(&cfg, "GET", "/v1/status", None);
    let status: Value = serde_json::from_slice(&status.body).unwrap();
    assert!(status["counts"]["inbox"].as_i64().unwrap() >= 1);
    assert!(status.get("ok").is_none());
    assert_eq!(status["lease_cap"], LEASE_CAP);
    assert_eq!(status["socket"], cfg.socket_path.to_str().unwrap());

    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "UPDATE items SET state = 'awaiting_plan_review', summary = 'sum' WHERE id = ?1",
            params![id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs (id, item_id, title, acceptance, state, depth, ord, updated_at)
             VALUES ('j_deadbeef', ?1, 'Leaf <x>', '', 'feedback_pending', 1, 0, '2026-11-25T00:00:00Z')",
            params![id],
        )
        .unwrap();
    }
    let plan = tcp(&cfg, "GET", "/queue/plan-review", None);
    let plan_html = String::from_utf8(plan.body).unwrap();
    assert_eq!(plan.status, 200);
    assert!(plan_html.contains("awaiting plan review"));
    assert!(plan_html.contains(&format!("/i/{id}/plan")));
    assert!(!plan_html.to_ascii_lowercase().contains("<button"));
    let feedback = tcp(&cfg, "GET", "/queue/feedback", None);
    let feedback_html = String::from_utf8(feedback.body).unwrap();
    assert!(feedback_html.contains("awaiting feedback"));
    assert!(feedback_html.contains(&format!("/i/{id}/jobs/j_deadbeef/review")));
    assert!(feedback_html.contains("Leaf &lt;x&gt;"));

    let empty = api(
        &cfg,
        "POST",
        "/v1/items",
        Some(br#"{"title":"","body":""}"#),
    );
    assert_eq!(empty.status, 400);

    let rel: String = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT card_relpath FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rel, format!("docs/{id}/card.html"));
    open(&cfg.db_path)
        .unwrap()
        .execute(
            "UPDATE items SET card_relpath = NULL WHERE id = ?1",
            params![id],
        )
        .unwrap();
    let repaired = tcp(&cfg, "GET", &format!("/i/{id}/card"), None);
    assert_eq!(repaired.status, 200);
    let rel: String = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT card_relpath FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rel, format!("docs/{id}/card.html"));
    drop(running);
}

#[test]
fn board_lists_every_column_and_rejects_post() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let created = post_item(&cfg, "Pin <walk>", "body");
    let id = created["id"].as_str().unwrap().to_string();
    let stuck = post_item(&cfg, "Stuck", "body");
    let stuck_id = stuck["id"].as_str().unwrap().to_string();
    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "INSERT INTO jobs (id, item_id, parent_job_id, title, acceptance, state, depth, ord, updated_at)
             VALUES ('j_box', ?1, NULL, 'Hold', '', 'implementing', 1, 0, '2026-11-25T00:00:00Z'),
                    ('j_leaf', ?1, 'j_box', 'Leaf <x>', '', 'queued', 2, 1, '2026-11-25T00:00:00Z')",
            params![id],
        )
        .unwrap();
        conn.execute(
            "UPDATE items SET state = 'merge_conflict', plan_rev = 1 WHERE id = ?1",
            params![stuck_id],
        )
        .unwrap();
    }
    let board = tcp(&cfg, "GET", "/board", None);
    assert_eq!(board.status, 200);
    let html = String::from_utf8(board.body).unwrap();
    assert!(!html.contains("<h2>inbox</h2>"), "{html}");
    assert!(!html.contains("class=\"col "), "{html}");
    let conflict = html.find("data-state=\"merge_conflict\"").unwrap();
    let inbox = html.find("data-state=\"inbox\"").unwrap();
    assert!(conflict < inbox, "a conflict stays above a moving card");
    assert!(html.contains("class=\"stop\""));
    assert!(html.contains("Pin &lt;walk&gt;"));
    assert!(html.contains(&format!("/i/{id}/card")));
    assert!(html.contains("Leaf &lt;x&gt;"));
    assert!(html.contains("<li class=\"sub\">"));
    assert!(html.contains("<span class=\"chip\">queued</span>"));
    assert!(!html.contains("<span class=\"chip\">implementing</span>"));
    assert!(html.contains(
        &cfg.data_dir
            .join("worktrees")
            .join(&stuck_id)
            .join("integrate")
            .display()
            .to_string()
    ));
    assert!(html.contains(&format!("/i/{stuck_id}/plan")));
    assert!(!html.contains(&format!("href=\"/i/{stuck_id}/plan\"")));
    assert!(!html.contains("action=\"/i/"));
    assert!(!html.contains(">approve</button>"));
    assert!(!html.contains(">comment</button>"));
    let policy = crate::render::csp_header(&html);
    assert!(policy.contains("script-src 'sha256-"));
    assert!(!html.contains("http-equiv=\"refresh\""));
    assert!(html.contains(&policy));
    let mut rest = html.as_str();
    let mut scripts = 0;
    while let Some(idx) = rest.find("<script") {
        scripts += 1;
        let tail = &rest[idx..];
        let allowed = tail.starts_with("<script type=\"application/json\" id=\"keel-doc\">")
            || tail.starts_with("<script>");
        assert!(allowed, "executable script");
        rest = &rest[idx + 7..];
    }
    assert_eq!(scripts, 2);
    let doc = keel_doc(&html);
    assert_eq!(doc["kind"], "board");
    assert_eq!(doc["columns"].as_array().unwrap().len(), ITEM_STATES.len());
    let item = doc["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == id)
        .unwrap();
    assert_eq!(item["jobs"][0]["container"], true);
    assert_eq!(item["jobs"][1]["parent_id"], "j_box");
    assert_eq!(item["jobs"][1]["container"], false);
    assert!(item["plan_url"].is_null());

    let posted = tcp(&cfg, "POST", "/board", Some(b"{}"));
    assert_eq!(posted.status, 405);
    assert!(String::from_utf8_lossy(&posted.body).contains("method not allowed"));
    drop(running);
}

#[test]
fn the_inbox_form_files_a_card_and_keeps_a_bad_one() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let board = tcp(&cfg, "GET", "/board", None);
    let html = String::from_utf8(board.body).unwrap();
    assert!(html.contains("action=\"/board/inbox\""), "{html}");
    assert!(html.contains("name=\"text\""), "{html}");
    assert!(html.contains("No matching repo stays here."), "{html}");
    assert!(!html.contains("default (grok)"), "{html}");

    let empty = tcp(&cfg, "POST", "/board/inbox", Some(b"text="));
    assert_eq!(empty.status, 400);
    let empty_html = String::from_utf8(empty.body).unwrap();
    assert!(empty_html.contains("text is empty"), "{empty_html}");
    assert!(empty_html.contains("name=\"text\""), "{empty_html}");

    let mut big = b"text=".to_vec();
    big.extend(std::iter::repeat(b'a').take(32 * 1024 + 1));
    let too_long = tcp(&cfg, "POST", "/board/inbox", Some(&big));
    assert_eq!(too_long.status, 400);
    let too_html = String::from_utf8(too_long.body).unwrap();
    assert!(too_html.contains("body exceeds 32 KiB"), "{too_html}");
    assert!(too_html.contains(&"a".repeat(120)), "{too_html}");

    let cross = tcp_with(
        &cfg,
        "POST",
        "/board/inbox",
        Some(b"text=From+elsewhere"),
        &[
            ("sec-fetch-site", "cross-site"),
            ("origin", "https://evil.example"),
        ],
    );
    assert_eq!(cross.status, 403);

    let filed = tcp(
        &cfg,
        "POST",
        "/board/inbox",
        Some(b"text=File+%3Cme%3E%0Ado+it"),
    );
    assert_eq!(filed.status, 303);
    let mut long = b"text=".to_vec();
    long.extend(std::iter::repeat(b'b').take(150));
    long.extend_from_slice(b"%0Asecond+line");
    let long_filed = tcp(&cfg, "POST", "/board/inbox", Some(&long));
    assert_eq!(long_filed.status, 303);
    let short_id;
    {
        let conn = open(&cfg.db_path).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);
        let (
            id,
            title,
            body,
            state_name,
            kind,
            source,
            adapter,
            repo,
            branch,
            filed_flag,
            claimed,
        ): (
            String,
            String,
            String,
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            i64,
            bool,
        ) = conn
            .query_row(
                "SELECT id, title, body, state, kind, source, adapter, repo, target_branch,
                        filed, claim_token IS NOT NULL
                 FROM items WHERE title = 'File <me>'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                        row.get(10)?,
                    ))
                },
            )
            .unwrap();
        short_id = id;
        assert_eq!(title, "File <me>");
        assert_eq!(body, "File <me>\ndo it");
        assert_eq!(state_name, "inbox");
        assert_eq!(kind, "code");
        assert_eq!(source, "board");
        assert_eq!(adapter, "grok");
        assert_eq!(repo, None);
        assert_eq!(branch, None);
        assert_eq!(filed_flag, 0);
        assert!(!claimed);
        let long_title: String = conn
            .query_row(
                "SELECT title FROM items WHERE body LIKE '%second line'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(long_title, "b".repeat(120));
    }
    let shown = tcp(&cfg, "GET", "/board", None);
    assert!(String::from_utf8_lossy(&shown.body).contains("File &lt;me&gt;"));
    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "UPDATE items SET summary = 'No repo matched. This stays in the inbox.' WHERE id = ?1",
            params![short_id],
        )
        .unwrap();
    }
    let noted = tcp(&cfg, "GET", "/board", None);
    assert!(String::from_utf8_lossy(&noted.body)
        .contains("No repo matched. This stays in the inbox."));
    let card = tcp(&cfg, "GET", &format!("/i/{short_id}/card"), None);
    assert!(String::from_utf8_lossy(&card.body)
        .contains("No repo matched. This stays in the inbox."));
    drop(running);
}

#[test]
fn the_board_manifest_is_an_icon_and_not_a_worker() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let manifest = tcp(&cfg, "GET", "/manifest.webmanifest", None);
    assert_eq!(manifest.status, 200);
    let text = String::from_utf8(manifest.body).unwrap();
    assert!(text.contains("\"start_url\": \"/board\""));
    assert!(!text.contains("serviceWorker"));
    let icon = tcp(&cfg, "GET", "/icon-192.png", None);
    assert_eq!(icon.status, 200);
    assert!(icon.body.starts_with(b"\x89PNG"));
    let large = tcp(&cfg, "GET", "/icon-512.png", None);
    assert_eq!(large.status, 200);
    assert!(large.body.starts_with(b"\x89PNG"));
    let board = String::from_utf8(tcp(&cfg, "GET", "/board", None).body).unwrap();
    assert!(board.contains("href=\"/manifest.webmanifest\""));
    assert!(board.contains("manifest-src 'self'"));
    assert!(!board.contains("serviceWorker"));
    drop(running);
}

#[test]
fn a_card_drops_only_after_the_word() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let created = post_item(&cfg, "Leave this", "body");
    let id = created["id"].as_str().unwrap().to_string();
    let card = tcp(&cfg, "GET", &format!("/i/{id}/card"), None);
    let html = String::from_utf8(card.body).unwrap();
    assert!(html.contains(&format!("action=\"/i/{id}/drop\"")));
    assert!(html.contains(">type drop<"));
    let wrong = tcp(
        &cfg,
        "POST",
        &format!("/i/{id}/drop"),
        Some(b"confirm=please"),
    );
    assert_eq!(wrong.status, 400);
    assert!(String::from_utf8_lossy(&wrong.body).contains("type drop"));
    {
        let conn = open(&cfg.db_path).unwrap();
        let state_name: String = conn
            .query_row(
                "SELECT state FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state_name, "inbox");
        conn.execute(
            "UPDATE items SET claim_token = 'held' WHERE id = ?1",
            params![id],
        )
        .unwrap();
    }
    let held = tcp(&cfg, "GET", &format!("/i/{id}/card"), None);
    assert!(String::from_utf8_lossy(&held.body).contains(">type drop force<"));
    let short = tcp(
        &cfg,
        "POST",
        &format!("/i/{id}/drop"),
        Some(b"confirm=drop"),
    );
    assert_eq!(short.status, 400);
    assert!(String::from_utf8_lossy(&short.body).contains("type drop force"));
    {
        let conn = open(&cfg.db_path).unwrap();
        let state_name: String = conn
            .query_row(
                "SELECT state FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state_name, "inbox");
    }
    let dropped = tcp(
        &cfg,
        "POST",
        &format!("/i/{id}/drop"),
        Some(b"confirm=drop+force"),
    );
    assert_eq!(dropped.status, 303);
    {
        let conn = open(&cfg.db_path).unwrap();
        let state_name: String = conn
            .query_row(
                "SELECT state FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state_name, "dropped");
    }
    let gone = tcp(&cfg, "GET", &format!("/i/{id}/card"), None);
    assert!(!String::from_utf8_lossy(&gone.body).contains(&format!("action=\"/i/{id}/drop\"")));
    drop(running);
}

#[test]
fn board_comment_and_approve_are_same_origin_forms() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let created = post_item(&cfg, "Plan me", "body");
    let id = created["id"].as_str().unwrap().to_string();
    let repo = _rm.0.join("repo");
    let sha = crate::git::init_repo(&repo);
    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "UPDATE items
             SET state = 'awaiting_plan_review', plan_rev = 1, summary = 'Pinned the wire',
                 plan_json = ?1, repo = ?2, target_branch = 'feat'
             WHERE id = ?3",
            params![
                r#"{"summary":"Pinned the wire","jobs":[]}"#,
                repo.display().to_string(),
                id
            ],
        )
        .unwrap();
    }

    let cross = tcp_with(
        &cfg,
        "POST",
        &format!("/i/{id}/note"),
        Some(b"text=from+elsewhere"),
        &[
            ("sec-fetch-site", "cross-site"),
            ("origin", "https://evil.example"),
        ],
    );
    assert_eq!(cross.status, 403);
    {
        let conn = open(&cfg.db_path).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM open_points WHERE item_id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    let noted = tcp(
        &cfg,
        "POST",
        &format!("/i/{id}/note"),
        Some(b"text=Watch+the+%3Cwire%3E"),
    );
    assert_eq!(noted.status, 303);
    {
        let conn = open(&cfg.db_path).unwrap();
        let (state_name, text): (String, String) = conn
            .query_row(
                "SELECT i.state, p.text FROM items i
                 JOIN open_points p ON p.item_id = i.id
                 WHERE i.id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state_name, "revision_requested");
        assert_eq!(text, "Watch the <wire>");
    }
    let board = tcp(&cfg, "GET", "/board", None);
    let html = String::from_utf8(board.body).unwrap();
    assert!(html.contains("Watch the &lt;wire&gt;"));
    assert!(html.contains(&format!("href=\"/i/{id}/card\"")));
    assert!(!html.contains(&format!("action=\"/i/{id}/note\"")));
    assert!(!html.contains(&format!("action=\"/i/{id}/approve\"")));
    let card = tcp(&cfg, "GET", &format!("/i/{id}/card"), None);
    let card_html = String::from_utf8(card.body).unwrap();
    assert!(card_html.contains("Watch the &lt;wire&gt;"));
    assert!(card_html.contains("<span class=\"who\">you</span>"));
    assert!(card_html.contains("<span class=\"who\">revise</span>"));
    assert!(card_html.contains("Pinned the wire"));
    assert!(card_html.contains(&format!("action=\"/i/{id}/note\"")));
    assert!(card_html.contains(">comment</button>"));
    assert!(!card_html.contains(">approve</button>"));
    {
        let conn = open(&cfg.db_path).unwrap();
        let token: Option<String> = conn
            .query_row(
                "SELECT claim_token FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(token.is_none());
        assert!(wants_auto_revise(&conn, &id).unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2999-01-01T00:00:00Z', 'daemon', ?1, 'claim', 'revise')",
            params![id],
        )
        .unwrap();
        assert!(!wants_auto_revise(&conn, &id).unwrap());
        conn.execute(
            "DELETE FROM events WHERE item_id = ?1 AND kind = 'claim'",
            params![id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             SELECT created_at, 'daemon', item_id, 'claim', 'revise'
             FROM open_points WHERE item_id = ?1 AND status = 'open'",
            params![id],
        )
        .unwrap();
        assert!(wants_auto_revise(&conn, &id).unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             SELECT created_at, 'daemon', item_id, 'release', ''
             FROM open_points WHERE item_id = ?1 AND status = 'open'",
            params![id],
        )
        .unwrap();
        assert!(wants_auto_revise(&conn, &id).unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2999-01-01T00:00:01Z', 'daemon', ?1, 'claim', 'revise'),
                    ('2999-01-01T00:00:01Z', 'daemon', ?1, 'release', '')",
            params![id],
        )
        .unwrap();
        assert!(wants_auto_revise(&conn, &id).unwrap());
        conn.execute(
            "DELETE FROM events WHERE item_id = ?1 AND kind = 'claim'",
            params![id],
        )
        .unwrap();
    }

    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "UPDATE open_points SET status = 'waived' WHERE item_id = ?1",
            params![id],
        )
        .unwrap();
        conn.execute(
            "UPDATE items SET state = 'awaiting_plan_review' WHERE id = ?1",
            params![id],
        )
        .unwrap();
    }
    let approved = tcp(&cfg, "POST", &format!("/i/{id}/approve"), Some(b""));
    assert_eq!(approved.status, 303);
    {
        let conn = open(&cfg.db_path).unwrap();
        let (state_name, base): (String, String) = conn
            .query_row(
                "SELECT state, base_sha FROM items WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state_name, "awaiting_implementation");
        assert_eq!(base, sha);
        let jobs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM jobs WHERE item_id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(jobs, 1);
        let job_id: String = conn
            .query_row(
                "SELECT id FROM jobs WHERE item_id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        let token: Option<String> = conn
            .query_row(
                "SELECT claim_token FROM jobs WHERE id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(token.is_none());
        assert!(wants_auto_implement(&conn, &job_id).unwrap());
    }
    assert_eq!(crate::git::rev_parse(&repo, "HEAD").unwrap(), sha);

    let other = tcp(&cfg, "POST", &format!("/i/{id}/merge"), Some(b""));
    assert_eq!(other.status, 405);
    drop(running);
}

#[test]
fn auto_implement_follows_approve_reject_and_retry_not_a_dead_claim() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let created = post_item(&cfg, "Build the leaves", "body");
    let id = created["id"].as_str().unwrap().to_string();
    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "UPDATE items
             SET state = 'awaiting_plan_review', plan_rev = 1,
                 plan_json = ?1, repo = '/tmp/keel-repo', target_branch = 'feat'
             WHERE id = ?2",
            params![
                r#"{"summary":"s","jobs":[{"title":"Box","acceptance":"","subjobs":[{"title":"Leaf","acceptance":"do it"}]}]}"#,
                id
            ],
        )
        .unwrap();
    }
    let approved = post_cli(
        &cfg,
        &format!("/v1/items/{id}/approve"),
        json!({"base_sha": "abc"}),
    );
    assert_eq!(
        approved.status,
        200,
        "{}",
        String::from_utf8_lossy(&approved.body)
    );
    let (parent, leaf) = {
        let conn = open(&cfg.db_path).unwrap();
        let rows: Vec<(String, bool)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT id, parent_job_id IS NOT NULL FROM jobs
                     WHERE item_id = ?1 ORDER BY ord",
                )
                .unwrap();
            stmt.query_map(params![id], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .map(|row| row.unwrap())
                .collect()
        };
        assert_eq!(rows.len(), 2);
        assert!(!rows[0].1);
        assert!(rows[1].1);
        assert!(!wants_auto_implement(&conn, &rows[0].0).unwrap());
        assert!(wants_auto_implement(&conn, &rows[1].0).unwrap());
        (rows[0].0.clone(), rows[1].0.clone())
    };

    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "INSERT INTO events (at, actor, item_id, job_id, kind, detail)
             VALUES ('2999-01-01T00:00:00Z', 'daemon', ?1, ?2, 'claim', 'implement')",
            params![id, leaf],
        )
        .unwrap();
        assert!(!wants_auto_implement(&conn, &leaf).unwrap());
        conn.execute(
            "DELETE FROM events WHERE job_id = ?1 AND at = '2999-01-01T00:00:00Z'",
            params![leaf],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events (at, actor, item_id, job_id, kind, detail)
             SELECT at, 'daemon', item_id, ?2, 'claim', 'implement' FROM events
             WHERE item_id = ?1 AND kind = 'approve'",
            params![id, leaf],
        )
        .unwrap();
        assert!(!wants_auto_implement(&conn, &leaf).unwrap());
        conn.execute(
            "UPDATE jobs SET state = 'feedback_pending' WHERE id = ?1",
            params![leaf],
        )
        .unwrap();
    }
    let rejected = post_cli(
        &cfg,
        &format!("/v1/jobs/{leaf}/reject"),
        json!({"text": "do the other edge"}),
    );
    assert_eq!(
        rejected.status,
        200,
        "{}",
        String::from_utf8_lossy(&rejected.body)
    );
    {
        let conn = open(&cfg.db_path).unwrap();
        // Approve and reject can share a timestamp. The comparison is strict.
        conn.execute(
            "UPDATE events SET at = '2099-01-01T00:00:00Z'
             WHERE job_id = ?1 AND kind = 'reject'",
            params![leaf],
        )
        .unwrap();
        assert!(wants_auto_implement(&conn, &leaf).unwrap());
        assert!(!wants_auto_implement(&conn, &parent).unwrap());
        let state_name: String = conn
            .query_row(
                "SELECT state FROM jobs WHERE id = ?1",
                params![leaf],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state_name, "queued");
        let token: Option<String> = conn
            .query_row(
                "SELECT claim_token FROM jobs WHERE id = ?1",
                params![leaf],
                |row| row.get(0),
            )
            .unwrap();
        assert!(token.is_none());
        conn.execute(
            "UPDATE jobs SET state = 'implementing', blocked_reason = 'dirty'
             WHERE id = ?1",
            params![leaf],
        )
        .unwrap();
        assert!(!wants_auto_implement(&conn, &leaf).unwrap());
    }
    let refused = post(&cfg, &format!("/v1/jobs/{leaf}/retry"), json!({}));
    assert_eq!(refused.status, 400);
    let retried = post_cli(&cfg, &format!("/v1/jobs/{leaf}/retry"), json!({}));
    assert_eq!(
        retried.status,
        200,
        "{}",
        String::from_utf8_lossy(&retried.body)
    );
    {
        let conn = open(&cfg.db_path).unwrap();
        let (state_name, blocked): (String, Option<String>) = conn
            .query_row(
                "SELECT state, blocked_reason FROM jobs WHERE id = ?1",
                params![leaf],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state_name, "queued");
        assert!(blocked.is_none());
        conn.execute(
            "UPDATE events SET at = '2100-01-01T00:00:00Z'
             WHERE job_id = ?1 AND kind = 'retry'",
            params![leaf],
        )
        .unwrap();
        assert!(wants_auto_implement(&conn, &leaf).unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, job_id, kind, detail)
             VALUES ('2100-01-01T00:00:01Z', 'worker', ?1, ?2, 'fail_clean', 'herdr agent start failed')",
            params![id, leaf],
        )
        .unwrap();
        assert!(!wants_auto_implement(&conn, &leaf).unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, job_id, kind)
             VALUES ('2100-01-01T00:00:01Z', 'human', ?1, ?2, 'retry')",
            params![id, leaf],
        )
        .unwrap();
        assert!(wants_auto_implement(&conn, &leaf).unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, job_id, kind, detail, from_state)
             VALUES ('2100-01-02T00:00:00Z', 'daemon', ?1, ?2, 'claim', 'implement', 'queued')",
            params![id, leaf],
        )
        .unwrap();
        assert!(!wants_auto_implement(&conn, &leaf).unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, job_id, kind, detail, from_state)
             VALUES ('2100-01-02T00:00:01Z', 'reaper', ?1, ?2, 'release', 'restart', 'implementing')",
            params![id, leaf],
        )
        .unwrap();
        assert!(wants_auto_implement(&conn, &leaf).unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, job_id, kind, detail, from_state)
             VALUES ('2100-01-02T00:00:02Z', 'daemon', ?1, ?2, 'claim', 'implement', 'queued'),
                    ('2100-01-02T00:00:03Z', 'human', ?1, ?2, 'release', '', 'implementing')",
            params![id, leaf],
        )
        .unwrap();
        assert!(!wants_auto_implement(&conn, &leaf).unwrap());
    }
    drop(running);
}

#[test]
fn auto_review_follows_a_submit_and_not_a_dead_review() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let created = post_item(&cfg, "Review the leaf", "body");
    let id = created["id"].as_str().unwrap().to_string();
    let conn = open(&cfg.db_path).unwrap();
    conn.execute(
        "UPDATE items SET state = 'implementing' WHERE id = ?1",
        params![id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO jobs
            (id, item_id, title, state, depth, ord, implementer_worker, updated_at)
         VALUES
            ('j_box', ?1, 'Box', 'ready_for_review', 1, 0, NULL, '2026-11-29T00:00:00Z'),
            ('j_leaf', ?1, 'Leaf', 'ready_for_review', 2, 1, 'grok:impl', '2026-11-29T00:00:00Z')",
        params![id],
    )
    .unwrap();
    conn.execute(
        "UPDATE jobs SET parent_job_id = 'j_box' WHERE id = 'j_leaf'",
        [],
    )
    .unwrap();
    assert!(!wants_auto_review(&conn, "j_box").unwrap());
    assert!(!wants_auto_review(&conn, "j_leaf").unwrap());
    conn.execute(
        "INSERT INTO events (at, actor, item_id, job_id, kind, from_state, to_state)
         VALUES ('2026-11-29T00:00:01Z', 'worker', ?1, 'j_leaf',
                 'submit_implement', 'implementing', 'ready_for_review')",
        params![id],
    )
    .unwrap();
    assert!(wants_auto_review(&conn, "j_leaf").unwrap());
    assert!(!wants_auto_review(&conn, "j_box").unwrap());
    conn.execute(
        "INSERT INTO events (at, actor, item_id, job_id, kind, detail)
         VALUES ('2026-11-29T00:00:02Z', 'daemon', ?1, 'j_leaf', 'claim', 'review')",
        params![id],
    )
    .unwrap();
    assert!(!wants_auto_review(&conn, "j_leaf").unwrap());
    conn.execute(
        "INSERT INTO events (at, actor, item_id, job_id, kind, detail, from_state)
         VALUES ('2026-11-29T00:00:02Z', 'reaper', ?1, 'j_leaf', 'release', 'restart', 'in_review')",
        params![id],
    )
    .unwrap();
    assert!(wants_auto_review(&conn, "j_leaf").unwrap());
    conn.execute(
        "INSERT INTO events (at, actor, item_id, job_id, kind, from_state, to_state)
         VALUES ('2026-11-29T00:00:03Z', 'worker', ?1, 'j_leaf',
                 'submit_implement', 'implementing', 'ready_for_review')",
        params![id],
    )
    .unwrap();
    assert!(wants_auto_review(&conn, "j_leaf").unwrap());
    let token: Option<String> = conn
        .query_row(
            "SELECT claim_token FROM jobs WHERE id = 'j_leaf'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(token.is_none());
    drop(running);
}

#[test]
fn auto_merge_lands_a_clean_checkout_and_a_conflict_waits_for_review() {
    let _rm = Rm(scratch_dir());
    let cfg = isolated(&_rm.0, 9);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    open(&cfg.db_path).unwrap();
    let shared = Arc::new(Shared {
        db: Mutex::new(open(&cfg.db_path).unwrap()),
        config: cfg.clone(),
        auto_revise: true,
        pr_sweep: AtomicBool::new(false),
        pr_remote_at: Mutex::new(None),
        intake_busy: Mutex::new(std::collections::BTreeSet::new()),
        pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        remote_token: None,
        apk_cache: Mutex::new(None),
        wire_conns: std::sync::atomic::AtomicUsize::new(0),
    });
    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "INSERT INTO items (
                id, title, body, source, state, created_at, updated_at
             ) VALUES (
                'k_gate', 'gate', '', 'cli', 'merge_conflict',
                '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'
             )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-11-25T00:00:01Z', 'daemon', 'k_gate', 'merge_conflict', 'integrate')",
            [],
        )
        .unwrap();
        assert!(wants_auto_resolve(&conn, "k_gate").unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-11-25T00:00:01Z', 'dispatcher', 'k_gate', 'claim', 'resolve'),
                    ('2026-11-25T00:00:01Z', 'human', 'k_gate', 'release', NULL)",
            [],
        )
        .unwrap();
        assert!(wants_auto_resolve(&conn, "k_gate").unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-11-25T00:00:02Z', 'dispatcher', 'k_gate', 'claim', 'resolve')",
            [],
        )
        .unwrap();
        assert!(!wants_auto_resolve(&conn, "k_gate").unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-11-25T00:00:03Z', 'worker', 'k_gate', 'submit_resolve', 'abc')",
            [],
        )
        .unwrap();
        assert!(wants_auto_resolve_review(&conn, "k_gate").unwrap());
        assert!(!wants_auto_resolve(&conn, "k_gate").unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-11-25T00:00:04Z', 'worker', 'k_gate', 'submit_resolve_review', 'risk')",
            [],
        )
        .unwrap();
        assert!(wants_auto_resolve(&conn, "k_gate").unwrap());
        assert!(!wants_auto_resolve_review(&conn, "k_gate").unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-11-25T00:00:05Z', 'worker', 'k_gate', 'submit_resolve', 'def'),
                    ('2026-11-25T00:00:06Z', 'worker', 'k_gate', 'submit_resolve_review', 'clean')",
            [],
        )
        .unwrap();
        assert!(resolution_accepted(&conn, "k_gate").unwrap());
        assert!(!wants_auto_resolve(&conn, "k_gate").unwrap());
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2026-11-25T00:00:06Z', 'daemon', 'k_gate', 'merge_conflict', 'integrate')",
            [],
        )
        .unwrap();
        assert!(!resolution_accepted(&conn, "k_gate").unwrap());
        assert!(wants_auto_resolve(&conn, "k_gate").unwrap());
        conn.execute(
            "DELETE FROM events WHERE item_id = 'k_gate' AND kind = 'merge_conflict'
               AND at = '2026-11-25T00:00:06Z'",
            [],
        )
        .unwrap();
        conn.execute("UPDATE items SET state = 'dropped' WHERE id = 'k_gate'", [])
            .unwrap();
    }

    let repo = _rm.0.join("repo");
    let base = crate::git::init_repo(&repo);
    let branch = "keel/k_conflict/j_leaf";
    let leaf = _rm.0.join("leaf");
    crate::git::add_branch(&repo, &leaf, branch, &base).unwrap();
    crate::git::commit_file(&leaf, "README", b"leaf\n");
    let moved = crate::git::commit_file(&repo, "README", b"primary\n");
    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "INSERT INTO items (
                id, title, body, source, repo, target_branch, base_sha, state,
                created_at, updated_at
             ) VALUES (
                'k_conflict', 'Conflict', '', 'cli', ?1, 'main', ?2, 'awaiting_merge',
                '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'
             )",
            params![repo.to_str().unwrap(), base],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs (
                id, item_id, title, acceptance, state, depth, ord, branch, base_sha, updated_at
             ) VALUES (
                'j_leaf', 'k_conflict', 'leaf', '', 'accepted', 1, 0, ?1, ?2,
                '2026-11-25T00:00:00Z'
             )",
            params![branch, base],
        )
        .unwrap();
    }
    merge_waiting(&shared);
    {
        let conn = open(&cfg.db_path).unwrap();
        let state_name: String = conn
            .query_row(
                "SELECT state FROM items WHERE id = 'k_conflict'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state_name, "merge_conflict");
        assert!(wants_auto_resolve(&conn, "k_conflict").unwrap());
        assert!(!resolution_accepted(&conn, "k_conflict").unwrap());
    }
    assert_eq!(crate::git::snapshot(&repo).unwrap().head, moved);
    let integ = cfg
        .data_dir
        .join("worktrees")
        .join("k_conflict")
        .join("integrate");
    std::fs::write(integ.join("README"), "resolved\n").unwrap();
    let added = std::process::Command::new("git")
        .arg("-C")
        .arg(&integ)
        .args(["add", "--", "README"])
        .status()
        .unwrap();
    assert!(added.success());
    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES ('2099-01-01T00:00:00Z', 'worker', 'k_conflict', 'submit_resolve', 'head'),
                    ('2099-01-01T00:00:01Z', 'worker', 'k_conflict', 'submit_resolve_review', 'clean')",
            [],
        )
        .unwrap();
        assert!(resolution_accepted(&conn, "k_conflict").unwrap());
    }
    continue_resolution(&shared, "k_conflict");
    {
        let conn = open(&cfg.db_path).unwrap();
        let state_name: String = conn
            .query_row(
                "SELECT state FROM items WHERE id = 'k_conflict'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state_name, "merged");
    }
    assert_eq!(
        std::fs::read_to_string(repo.join("README")).unwrap(),
        "resolved\n"
    );

    let clean = _rm.0.join("clean");
    let clean_base = crate::git::init_repo(&clean);
    for (id, job, when) in [
        ("k_one", "j_one", "2026-11-25T00:00:01Z"),
        ("k_two", "j_two", "2026-11-25T00:00:02Z"),
    ] {
        let branch = format!("keel/{id}/{job}");
        let tree = _rm.0.join(job);
        crate::git::add_branch(&clean, &tree, &branch, &clean_base).unwrap();
        crate::git::commit_file(&tree, job, b"leaf\n");
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "INSERT INTO items (
                id, title, body, source, repo, target_branch, base_sha, state,
                created_at, updated_at
             ) VALUES (?1, ?1, '', 'cli', ?2, 'main', ?3, 'awaiting_merge', ?4, ?4)",
            params![id, clean.to_str().unwrap(), clean_base, when],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs (
                id, item_id, title, acceptance, state, depth, ord, branch, base_sha, updated_at
             ) VALUES (?1, ?2, 'leaf', '', 'accepted', 1, 0, ?3, ?4, ?5)",
            params![job, id, branch, clean_base, when],
        )
        .unwrap();
    }
    std::fs::write(clean.join("README"), "dirty\n").unwrap();
    merge_waiting(&shared);
    {
        let conn = open(&cfg.db_path).unwrap();
        let state_name: String = conn
            .query_row("SELECT state FROM items WHERE id = 'k_one'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(state_name, "awaiting_merge");
    }
    std::fs::write(clean.join("README"), "one\n").unwrap();
    merge_waiting(&shared);
    {
        let conn = open(&cfg.db_path).unwrap();
        let one: String = conn
            .query_row("SELECT state FROM items WHERE id = 'k_one'", [], |row| {
                row.get(0)
            })
            .unwrap();
        let two: String = conn
            .query_row("SELECT state FROM items WHERE id = 'k_two'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(one, "merged");
        assert_eq!(two, "awaiting_merge");
    }
    merge_waiting(&shared);
    {
        let conn = open(&cfg.db_path).unwrap();
        let two: String = conn
            .query_row("SELECT state FROM items WHERE id = 'k_two'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(two, "merged");
    }
}

#[test]
fn resolve_loop_stops_after_three_fixer_passes() {
    let _rm = Rm(scratch_dir());
    let cfg = isolated(&_rm.0, 13);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let conn = open(&cfg.db_path).unwrap();
    conn.execute(
        "INSERT INTO items (
            id, title, body, source, state, created_at, updated_at
         ) VALUES (
            'k_loop', 'loop', '', 'cli', 'merge_conflict',
            '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'
         )",
        [],
    )
    .unwrap();
    for (at, kind, detail) in [
        ("2026-11-25T00:00:01Z", "merge_conflict", "integrate"),
        ("2026-11-25T00:00:02Z", "claim", "resolve"),
        ("2026-11-25T00:00:03Z", "submit_resolve", "aaa"),
        ("2026-11-25T00:00:04Z", "submit_resolve_review", "risk"),
        ("2026-11-25T00:00:05Z", "claim", "resolve"),
        ("2026-11-25T00:00:06Z", "submit_resolve", "bbb"),
        ("2026-11-25T00:00:07Z", "submit_resolve_review", "risk"),
    ] {
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES (?1, 'worker', 'k_loop', ?2, ?3)",
            params![at, kind, detail],
        )
        .unwrap();
    }
    assert!(wants_auto_resolve(&conn, "k_loop").unwrap());
    conn.execute(
        "INSERT INTO events (at, actor, item_id, kind, detail)
         VALUES ('2026-11-25T00:00:08Z', 'dispatcher', 'k_loop', 'claim', 'resolve')",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO events (at, actor, item_id, kind, detail)
         VALUES ('2026-11-25T00:00:09Z', 'worker', 'k_loop', 'submit_resolve', 'ccc'),
                ('2026-11-25T00:00:10Z', 'worker', 'k_loop', 'submit_resolve_review', 'risk')",
        [],
    )
    .unwrap();
    assert!(!wants_auto_resolve(&conn, "k_loop").unwrap());
    assert!(!wants_auto_resolve_review(&conn, "k_loop").unwrap());
    conn.execute(
        "INSERT INTO events (at, actor, item_id, kind, detail)
         VALUES ('2026-11-25T00:00:11Z', 'worker', 'k_loop', 'submit_resolve', 'ddd')",
        [],
    )
    .unwrap();
    assert!(wants_auto_resolve_review(&conn, "k_loop").unwrap());
    assert!(!wants_auto_resolve(&conn, "k_loop").unwrap());
    conn.execute(
        "INSERT INTO events (at, actor, item_id, kind, detail)
         VALUES ('2026-11-25T00:00:12Z', 'human', 'k_loop', 'merge_abort', NULL),
                ('2026-11-25T00:00:13Z', 'daemon', 'k_loop', 'merge_conflict', 'integrate'),
                ('2026-11-25T00:00:14Z', 'worker', 'k_loop', 'submit_resolve_review', 'risk')",
        [],
    )
    .unwrap();
    assert!(wants_auto_resolve(&conn, "k_loop").unwrap());
}

#[test]
fn one_session_claims_the_ready_leaves_together() {
    let _rm = Rm(scratch_dir());
    let cfg = isolated(&_rm.0, 17);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let shared = Shared {
        db: Mutex::new(open(&cfg.db_path).unwrap()),
        config: cfg.clone(),
        auto_revise: false,
        pr_sweep: AtomicBool::new(false),
        pr_remote_at: Mutex::new(None),
        intake_busy: Mutex::new(std::collections::BTreeSet::new()),
        pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        remote_token: None,
        apk_cache: Mutex::new(None),
        wire_conns: std::sync::atomic::AtomicUsize::new(0),
    };
    let repo = _rm.0.join("repo");
    let base = crate::git::init_repo(&repo);
    let item = {
        let mut conn = shared.db.lock().unwrap();
        let item = state::create_item(
            &mut conn,
            RawIntake {
                source: "cli".into(),
                external_id: None,
                title: "parallel".into(),
                body: "body".into(),
                repo: Some(repo.clone()),
                target_branch: Some("main".into()),
                kind: "code".into(),
                drop_reason: None,
                link: None,
                adapter: Some("grok".into()),
                reply_target: None,
                project: None,
            },
        )
        .unwrap();
        conn.execute(
            "UPDATE items SET state = 'awaiting_implementation', base_sha = ?1 WHERE id = ?2",
            params![base, item],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs (
                id, item_id, parent_job_id, title, acceptance, state, depth, ord, base_sha, updated_at
             ) VALUES
                ('j_one', ?1, NULL, 'One', 'first file', 'queued', 1, 0, ?2, '2026-11-25T00:00:00Z'),
                ('j_two', ?1, NULL, 'Two', 'second file', 'queued', 1, 1, ?2, '2026-11-25T00:00:00Z'),
                ('j_box', ?1, NULL, 'Box', '', 'queued', 1, 2, ?2, '2026-11-25T00:00:00Z'),
                ('j_kid', ?1, 'j_box', 'Kid', 'nested file', 'queued', 2, 3, ?2, '2026-11-25T00:00:00Z')",
            params![item, base],
        )
        .unwrap();
        item
    };
    let prepared = claim::claim_and_prepare_at(
        &shared.db,
        Target::Job,
        "j_one",
        &claim::ClaimInput {
            role: state::Role::Implement,
            adapter: Some("grok".into()),
            worker_id: Some("grok:test".into()),
            pid: None,
        },
        &cfg.data_dir,
        &cfg.work_root,
    )
    .unwrap();
    let cohort = claim_parallel_leaves(&shared, &prepared);
    let ids: Vec<_> = cohort.iter().map(|leaf| leaf.id.as_str()).collect();
    assert_eq!(ids, ["j_two", "j_kid"]);
    let prompt = std::fs::read_to_string(&prepared.prompt_path).unwrap();
    assert!(prompt.contains("in parallel, in this session"), "{prompt}");
    assert!(prompt.contains("resolves a conflict then"), "{prompt}");
    assert!(prompt.contains(&format!("keel/{item}/j_one")), "{prompt}");
    assert!(prompt.contains(&format!("keel/{item}/j_two")), "{prompt}");
    assert!(prompt.contains(&format!("keel/{item}/j_kid")), "{prompt}");
    assert!(!prompt.contains("j_box"), "{prompt}");
    let conn = shared.db.lock().unwrap();
    let state_of = |id: &str| -> (String, bool) {
        conn.query_row(
            "SELECT state, claim_token IS NOT NULL FROM jobs WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    };
    assert_eq!(state_of("j_one"), ("implementing".into(), true));
    assert_eq!(state_of("j_two"), ("implementing".into(), true));
    assert_eq!(state_of("j_kid"), ("implementing".into(), true));
    assert_eq!(state_of("j_box"), ("queued".into(), false));
    assert!(ticket_session_busy(&conn, Target::Job, "j_two").unwrap());
}

#[test]
fn pull_request_resolver_has_its_own_passes() {
    let _rm = Rm(scratch_dir());
    let cfg = isolated(&_rm.0, 15);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let conn = open(&cfg.db_path).unwrap();
    conn.execute(
        "INSERT INTO items (
            id, title, body, source, state, conflict_kind, target_branch,
            created_at, updated_at
         ) VALUES (
            'k_pr', 'pr', '', 'cli', 'merge_conflict', 'pr', 'feat/room',
            '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'
         )",
        [],
    )
    .unwrap();
    for (at, kind, detail) in [
        ("2026-11-25T00:00:01Z", "merge_conflict", "integrate"),
        ("2026-11-25T00:00:02Z", "claim", "resolve"),
        ("2026-11-25T00:00:03Z", "claim", "resolve"),
        ("2026-11-25T00:00:04Z", "claim", "resolve"),
        ("2026-11-25T00:00:05Z", "merge_conflict", "pr"),
    ] {
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES (?1, 'worker', 'k_pr', ?2, ?3)",
            params![at, kind, detail],
        )
        .unwrap();
    }
    assert_eq!(resolve_passes(&conn, "k_pr").unwrap(), 0);
    assert!(wants_auto_resolve(&conn, "k_pr").unwrap());
    conn.execute(
        "INSERT INTO events (at, actor, item_id, kind, detail)
         VALUES ('2026-11-25T00:00:06Z', 'dispatcher', 'k_pr', 'claim', 'resolve'),
                ('2026-11-25T00:00:07Z', 'worker', 'k_pr', 'submit_resolve', 'aaa'),
                ('2026-11-25T00:00:08Z', 'worker', 'k_pr', 'submit_resolve_review', 'risk')",
        [],
    )
    .unwrap();
    assert_eq!(resolve_passes(&conn, "k_pr").unwrap(), 1);
    assert!(wants_auto_resolve(&conn, "k_pr").unwrap());
    for (at, detail) in [
        ("2026-11-25T00:00:09Z", "resolve"),
        ("2026-11-25T00:00:10Z", "resolve"),
    ] {
        conn.execute(
            "INSERT INTO events (at, actor, item_id, kind, detail)
             VALUES (?1, 'dispatcher', 'k_pr', 'claim', ?2)",
            params![at, detail],
        )
        .unwrap();
    }
    assert!(!wants_auto_resolve(&conn, "k_pr").unwrap());

    conn.execute(
        "UPDATE items SET conflict_kind = NULL, state = 'merge_conflict' WHERE id = 'k_pr'",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO events (at, actor, item_id, kind, detail)
         VALUES ('2026-11-25T00:00:11Z', 'human', 'k_pr', 'merge_continue', 'abc'),
                ('2026-11-25T00:00:12Z', 'daemon', 'k_pr', 'merge_conflict', 'integrate')",
        [],
    )
    .unwrap();
    assert_eq!(resolve_passes(&conn, "k_pr").unwrap(), 0);
    assert!(wants_auto_resolve(&conn, "k_pr").unwrap());
}

#[test]
fn pull_request_resolver_accepts_the_feature_branch() {
    let _rm = Rm(scratch_dir());
    let cfg = isolated(&_rm.0, 16);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let shared = Shared {
        db: Mutex::new(open(&cfg.db_path).unwrap()),
        config: cfg.clone(),
        auto_revise: false,
        pr_sweep: AtomicBool::new(false),
        pr_remote_at: Mutex::new(None),
        intake_busy: Mutex::new(std::collections::BTreeSet::new()),
        pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        remote_token: None,
        apk_cache: Mutex::new(None),
        wire_conns: std::sync::atomic::AtomicUsize::new(0),
    };
    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "INSERT INTO items (
                id, title, body, source, state, conflict_kind, target_branch,
                created_at, updated_at
             ) VALUES (
                'k_pr', 'pr', '', 'cli', 'merge_conflict', 'pr', 'feat/room',
                '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'
             )",
            [],
        )
        .unwrap();
    }
    let repo = _rm.0.join("repo");
    let base = crate::git::init_repo(&repo);
    let work = cfg.data_dir.join("worktrees").join("k_pr").join("pr");
    crate::git::add_branch(&repo, &work, "feat/room", &base).unwrap();
    let head = crate::git::commit_file(&work, "room.txt", b"room\n");
    let launch = WorkerLaunch {
        adapter: "grok",
        target: Target::Item,
        id: "k_pr".into(),
        role: state::Role::Resolve,
        token: "t".into(),
        worktree: Some(work),
        cohort: Vec::new(),
    };
    let got = resolve_committed(&shared, &launch, Some(&base)).unwrap();
    assert_eq!(got, head);
}

#[test]
fn unfinished_merge_goes_back_to_the_fixer() {
    assert!(fixer_must_finish("unmerged paths in /tmp/integrate"));
    assert!(fixer_must_finish("integrate worktree is dirty"));
    assert!(fixer_must_finish(
        "integrate HEAD did not move; run keel merge --abort"
    ));
    assert!(!fixer_must_finish("primary checkout is dirty"));
}

#[test]
fn a_conflict_blocks_only_its_own_repo() {
    let _rm = Rm(scratch_dir());
    let cfg = isolated(&_rm.0, 12);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    open(&cfg.db_path).unwrap();
    let shared = Arc::new(Shared {
        db: Mutex::new(open(&cfg.db_path).unwrap()),
        config: cfg.clone(),
        auto_revise: true,
        pr_sweep: AtomicBool::new(false),
        pr_remote_at: Mutex::new(None),
        intake_busy: Mutex::new(std::collections::BTreeSet::new()),
        pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        remote_token: None,
        apk_cache: Mutex::new(None),
        wire_conns: std::sync::atomic::AtomicUsize::new(0),
    });
    let blocked = _rm.0.join("blocked");
    let other = _rm.0.join("other");
    let blocked_base = crate::git::init_repo(&blocked);
    let other_base = crate::git::init_repo(&other);
    let leaf = _rm.0.join("leaf");
    crate::git::add_branch(&other, &leaf, "keel/k_other/j_leaf", &other_base).unwrap();
    crate::git::commit_file(&leaf, "leaf.txt", b"leaf\n");
    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "INSERT INTO items (
                id, title, body, source, repo, target_branch, base_sha, state,
                created_at, updated_at
             ) VALUES
                ('k_conflict', 'conflict', '', 'cli', ?1, 'main', ?2, 'merge_conflict',
                 '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'),
                ('k_same', 'same repo', '', 'cli', ?1, 'main', ?2, 'awaiting_merge',
                 '2026-11-25T00:00:01Z', '2026-11-25T00:00:01Z'),
                ('k_other', 'other repo', '', 'cli', ?3, 'main', ?4, 'awaiting_merge',
                 '2026-11-25T00:00:02Z', '2026-11-25T00:00:02Z')",
            params![
                blocked.to_str().unwrap(),
                blocked_base,
                other.to_str().unwrap(),
                other_base
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs (
                id, item_id, title, acceptance, state, depth, ord, branch, base_sha, updated_at
             ) VALUES (
                'j_leaf', 'k_other', 'leaf', '', 'accepted', 1, 0,
                'keel/k_other/j_leaf', ?1, '2026-11-25T00:00:02Z'
             )",
            params![other_base],
        )
        .unwrap();
    }
    merge_waiting(&shared);
    let conn = open(&cfg.db_path).unwrap();
    let state = |id: &str| -> String {
        conn.query_row(
            "SELECT state FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(state("k_conflict"), "merge_conflict");
    assert_eq!(state("k_same"), "awaiting_merge");
    assert_eq!(state("k_other"), "merged");
    let same_sha: Option<String> = conn
        .query_row(
            "SELECT integrate_sha FROM items WHERE id = 'k_same'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(same_sha.is_none());
}

#[test]
fn auto_merge_uses_the_target_branch_when_the_checkout_is_elsewhere() {
    let _rm = Rm(scratch_dir());
    let cfg = isolated(&_rm.0, 11);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    open(&cfg.db_path).unwrap();
    let shared = Arc::new(Shared {
        db: Mutex::new(open(&cfg.db_path).unwrap()),
        config: cfg.clone(),
        auto_revise: true,
        pr_sweep: AtomicBool::new(false),
        pr_remote_at: Mutex::new(None),
        intake_busy: Mutex::new(std::collections::BTreeSet::new()),
        pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        remote_token: None,
        apk_cache: Mutex::new(None),
        wire_conns: std::sync::atomic::AtomicUsize::new(0),
    });
    let repo = _rm.0.join("repo");
    let base = crate::git::init_repo(&repo);
    let target_tree = _rm.0.join("target");
    crate::git::add_branch(&repo, &target_tree, "docs/topic", &base).unwrap();
    crate::git::commit_file(&target_tree, "topic.txt", b"topic\n");
    crate::git::remove_worktree(&repo, &target_tree).unwrap();
    let leaf_tree = _rm.0.join("leaf");
    crate::git::add_branch(&repo, &leaf_tree, "keel/k_side/j_leaf", &base).unwrap();
    crate::git::commit_file(&leaf_tree, "leaf.txt", b"leaf\n");
    std::fs::write(repo.join("notes.md"), "keep me\n").unwrap();
    let main_head = crate::git::snapshot(&repo).unwrap().head;
    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "INSERT INTO items (
                id, title, body, source, repo, target_branch, base_sha, state,
                created_at, updated_at
             ) VALUES (
                'k_side', 'side', '', 'cli', ?1, 'docs/topic', ?2, 'awaiting_merge',
                '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'
             )",
            params![repo.to_str().unwrap(), base],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs (
                id, item_id, title, acceptance, state, depth, ord, branch, base_sha, updated_at
             ) VALUES (
                'j_leaf', 'k_side', 'leaf', '', 'accepted', 1, 0,
                'keel/k_side/j_leaf', ?1, '2026-11-25T00:00:00Z'
             )",
            params![base],
        )
        .unwrap();
    }
    merge_waiting(&shared);
    let primary = crate::git::snapshot(&repo).unwrap();
    assert_eq!(primary.branch, "main");
    assert_eq!(primary.head, main_head);
    assert!(
        primary.porcelain.contains("notes.md"),
        "{}",
        primary.porcelain
    );
    let topic = crate::git::rev_parse(&repo, "docs/topic").unwrap();
    assert_ne!(topic, base);
    let conn = open(&cfg.db_path).unwrap();
    let (state_name, merged): (String, String) = conn
        .query_row(
            "SELECT state, merged_sha FROM items WHERE id = 'k_side'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(state_name, "merged");
    assert_eq!(merged, topic);
}

#[test]
fn finished_pr_worktree_releases_before_auto_merge() {
    let _rm = Rm(scratch_dir());
    let cfg = isolated(&_rm.0, 18);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    open(&cfg.db_path).unwrap();
    let shared = Arc::new(Shared {
        db: Mutex::new(open(&cfg.db_path).unwrap()),
        config: cfg.clone(),
        auto_revise: true,
        pr_sweep: AtomicBool::new(false),
        pr_remote_at: Mutex::new(None),
        intake_busy: Mutex::new(std::collections::BTreeSet::new()),
        pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        remote_token: None,
        apk_cache: Mutex::new(None),
        wire_conns: std::sync::atomic::AtomicUsize::new(0),
    });
    let repo = _rm.0.join("repo");
    let base = crate::git::init_repo(&repo);
    let target_tree = _rm.0.join("target");
    crate::git::add_branch(&repo, &target_tree, "docs/topic", &base).unwrap();
    crate::git::commit_file(&target_tree, "topic.txt", b"topic\n");
    crate::git::remove_worktree(&repo, &target_tree).unwrap();
    let slot = crate::config::worktree_slot(&cfg.data_dir, &cfg.work_root, "k_old", "pr");
    std::fs::create_dir_all(slot.parent().unwrap()).unwrap();
    crate::git::add_existing_branch(&repo, &slot, "docs/topic").unwrap();
    let held = crate::git::rev_parse(&slot, "HEAD").unwrap();
    let topic_bytes = std::fs::read(slot.join("topic.txt")).unwrap();
    let leaf_tree = _rm.0.join("leaf");
    crate::git::add_branch(&repo, &leaf_tree, "keel/k_side/j_leaf", &base).unwrap();
    crate::git::commit_file(&leaf_tree, "leaf.txt", b"leaf\n");
    std::fs::write(repo.join("notes.md"), "keep me\n").unwrap();
    let main_head = crate::git::snapshot(&repo).unwrap().head;
    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "INSERT INTO items (
                id, title, body, source, repo, target_branch, base_sha, state,
                created_at, updated_at
             ) VALUES (
                'k_old', 'old', '', 'cli', ?1, 'docs/topic', ?2, 'merged',
                '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z'
             )",
            params![repo.to_str().unwrap(), base],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO items (
                id, title, body, source, repo, target_branch, base_sha, state,
                created_at, updated_at
             ) VALUES (
                'k_side', 'side', '', 'cli', ?1, 'docs/topic', ?2, 'awaiting_merge',
                '2026-11-25T00:00:01Z', '2026-11-25T00:00:01Z'
             )",
            params![repo.to_str().unwrap(), base],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs (
                id, item_id, title, acceptance, state, depth, ord, branch, base_sha, updated_at
             ) VALUES (
                'j_leaf', 'k_side', 'leaf', '', 'accepted', 1, 0,
                'keel/k_side/j_leaf', ?1, '2026-11-25T00:00:01Z'
             )",
            params![base],
        )
        .unwrap();
    }

    std::fs::write(slot.join("topic.txt"), b"dirty\n").unwrap();
    merge_waiting(&shared);
    merge_waiting(&shared);
    {
        let conn = open(&cfg.db_path).unwrap();
        let (state_name, updated): (String, String) = conn
            .query_row(
                "SELECT state, updated_at FROM items WHERE id = 'k_side'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state_name, "awaiting_merge");
        assert_eq!(updated, "2026-11-25T00:00:01Z");
        assert_eq!(crate::git::snapshot(&slot).unwrap().branch, "docs/topic");
        let waits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM events WHERE item_id = 'k_side' AND kind = 'merge_wait'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(waits, 1);
        let view = load_board(&conn, &cfg).unwrap();
        let note = view
            .items
            .iter()
            .find(|item| item.id == "k_side")
            .and_then(|item| item.note.clone())
            .unwrap_or_default();
        assert!(note.contains("is checked out at"), "{note}");
        assert!(note.contains("k_old"), "{note}");
        let html = render::board_page(&view);
        assert!(html.contains("is checked out at"), "{html}");
    }
    std::fs::write(slot.join("topic.txt"), &topic_bytes).unwrap();

    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "UPDATE items SET claim_token = 'held', claim_role = 'resolve' WHERE id = 'k_old'",
            [],
        )
        .unwrap();
    }
    merge_waiting(&shared);
    assert_eq!(crate::git::snapshot(&slot).unwrap().branch, "docs/topic");
    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "UPDATE items SET claim_token = NULL, claim_role = NULL, state = 'merge_conflict'
             WHERE id = 'k_old'",
            [],
        )
        .unwrap();
    }
    merge_waiting(&shared);
    assert_eq!(crate::git::snapshot(&slot).unwrap().branch, "docs/topic");
    {
        let conn = open(&cfg.db_path).unwrap();
        let state_name: String = conn
            .query_row("SELECT state FROM items WHERE id = 'k_side'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(state_name, "awaiting_merge");
        conn.execute("UPDATE items SET state = 'merged' WHERE id = 'k_old'", [])
            .unwrap();
    }

    merge_waiting(&shared);
    let primary = crate::git::snapshot(&repo).unwrap();
    assert_eq!(primary.branch, "main");
    assert_eq!(primary.head, main_head);
    assert!(primary.porcelain.contains("notes.md"), "{}", primary.porcelain);
    let released = crate::git::snapshot(&slot).unwrap();
    assert_eq!(released.branch, "HEAD");
    assert_eq!(released.head, held);
    assert_eq!(std::fs::read(slot.join("topic.txt")).unwrap(), topic_bytes);
    assert!(slot.is_dir());
    assert_ne!(crate::git::rev_parse(&repo, "docs/topic").unwrap(), held);
    let conn = open(&cfg.db_path).unwrap();
    let state_name: String = conn
        .query_row("SELECT state FROM items WHERE id = 'k_side'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(state_name, "merged");
    let view = load_board(&conn, &cfg).unwrap();
    let note = view
        .items
        .iter()
        .find(|item| item.id == "k_side")
        .and_then(|item| item.note.clone());
    assert!(note.is_none());
}

#[test]
fn resolve_accepts_a_moved_primary_and_local_noise() {
    let _rm = Rm(scratch_dir());
    let cfg = isolated(&_rm.0, 14);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let shared = Shared {
        db: Mutex::new(open(&cfg.db_path).unwrap()),
        config: cfg.clone(),
        auto_revise: false,
        pr_sweep: AtomicBool::new(false),
        pr_remote_at: Mutex::new(None),
        intake_busy: Mutex::new(std::collections::BTreeSet::new()),
        pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        remote_token: None,
        apk_cache: Mutex::new(None),
        wire_conns: std::sync::atomic::AtomicUsize::new(0),
    };
    let repo = _rm.0.join("repo");
    let base = crate::git::init_repo(&repo);
    let integrate = cfg
        .data_dir
        .join("worktrees")
        .join("k_fix")
        .join("integrate");
    crate::git::add_branch(&repo, &integrate, "keel/k_fix/integrate", &base).unwrap();
    std::fs::create_dir_all(integrate.join("android")).unwrap();
    let head = crate::git::commit_file(
        &integrate,
        "android/local.properties",
        b"flutter.versionCode=1\n",
    );
    std::fs::write(
        integrate.join("android/local.properties"),
        b"sdk.dir=/tmp\n",
    )
    .unwrap();
    crate::git::commit_file(&repo, "human.txt", b"human\n");
    assert!(!integrate_still_open(&shared, "k_fix"));
    let launch = WorkerLaunch {
        adapter: "grok",
        target: Target::Item,
        id: "k_fix".into(),
        role: state::Role::Resolve,
        token: "t".into(),
        worktree: Some(integrate.clone()),
        cohort: Vec::new(),
    };
    let got = resolve_committed(&shared, &launch, Some(&base)).unwrap();
    assert_eq!(got, head);
    assert!(crate::git::snapshot(&integrate)
        .unwrap()
        .porcelain
        .trim()
        .is_empty());
}

#[test]
fn comments_go_back_to_the_implementer_and_approve_stays_on_the_board() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let created = post_item(&cfg, "Fix the comments", "body");
    let id = created["id"].as_str().unwrap().to_string();
    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "UPDATE items SET state = 'implementing', repo = '/tmp/keel-repo',
             target_branch = 'main' WHERE id = ?1",
            params![id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs
                (id, item_id, title, state, depth, ord, implementer_worker,
                 review_rev, review_json, updated_at)
             VALUES
                ('j_fix', ?1, 'Fix it', 'feedback_pending', 1, 0, 'grok:impl',
                 1, ?2, '2026-11-29T00:00:00Z'),
                ('j_ok', ?1, 'Ship it', 'feedback_pending', 1, 1, 'grok:impl',
                 1, ?3, '2026-11-29T00:00:01Z'),
                ('j_risk', ?1, 'Close the latch', 'feedback_pending', 1, 2, 'grok:impl',
                 1, ?4, '2026-11-29T00:00:02Z')",
            params![
                id,
                r#"{"verdict":"comments","summary":"Close the <gate>","findings":["the latch sticks"]}"#,
                r#"{"verdict":"approve","summary":"The wire is sound","residual_risk":"none"}"#,
                r#"{"verdict":"approve","summary":"The wire is sound","residual_risk":"the latch is still open"}"#
            ],
        )
        .unwrap();
    }
    let shared = Arc::new(Shared {
        db: Mutex::new(open(&cfg.db_path).unwrap()),
        config: cfg.clone(),
        auto_revise: false,
        pr_sweep: AtomicBool::new(false),
        pr_remote_at: Mutex::new(None),
        intake_busy: Mutex::new(std::collections::BTreeSet::new()),
        pr_busy: Mutex::new(std::collections::BTreeSet::new()),
        remote_token: None,
        apk_cache: Mutex::new(None),
        wire_conns: std::sync::atomic::AtomicUsize::new(0),
    });
    settle_review(&shared, "j_fix");
    settle_review(&shared, "j_ok");
    settle_review(&shared, "j_risk");
    drop(shared);
    {
        let conn = open(&cfg.db_path).unwrap();
        let state_name: String = conn
            .query_row("SELECT state FROM jobs WHERE id = 'j_fix'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(state_name, "queued");
        let note: String = conn
            .query_row(
                "SELECT text FROM job_notes WHERE job_id = 'j_fix'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(note.contains("Close the <gate>"));
        assert!(note.contains("the latch sticks"));
        assert!(wants_auto_implement(&conn, "j_fix").unwrap());
        let kept: String = conn
            .query_row("SELECT state FROM jobs WHERE id = 'j_ok'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(kept, "feedback_pending");
        let risk_state: String = conn
            .query_row("SELECT state FROM jobs WHERE id = 'j_risk'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(risk_state, "queued");
        let risk_note: String = conn
            .query_row(
                "SELECT text FROM job_notes WHERE job_id = 'j_risk'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(risk_note.contains("still names a risk"), "{risk_note}");
        assert!(risk_note.contains("the latch is still open"), "{risk_note}");
        let rel: String = conn
            .query_row(
                "SELECT review_relpath FROM jobs WHERE id = 'j_ok'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(rel.ends_with("jobs/j_ok/review/r1.html"));
    }
    let page = tcp(&cfg, "GET", &format!("/i/{id}/jobs/j_ok/review"), None);
    assert_eq!(page.status, 200, "{}", String::from_utf8_lossy(&page.body));
    let html = String::from_utf8(page.body).unwrap();
    assert!(html.contains("The wire is sound"));
    assert!(html.contains("approve"));
    let board = tcp(&cfg, "GET", "/board", None);
    let board_html = String::from_utf8(board.body).unwrap();
    assert!(board_html.contains(&format!("href=\"/i/{id}/jobs/j_ok/review\"")));
    assert!(board_html.contains(&format!("action=\"/i/{id}/jobs/j_ok/accept\"")));
    assert!(!board_html.contains(&format!("action=\"/i/{id}/jobs/j_risk/accept\"")));
    assert!(board_html.contains(&format!("action=\"/i/{id}/jobs/j_ok/fix\"")));
    assert!(board_html.contains(">fix</button>"));
    assert!(!board_html.contains(&format!("action=\"/i/{id}/jobs/j_fix/accept\"")));
    assert!(!board_html.contains(&format!("action=\"/i/{id}/jobs/j_fix/fix\"")));
    let accepted = tcp(
        &cfg,
        "POST",
        &format!("/i/{id}/jobs/j_ok/accept"),
        Some(b"".as_slice()),
    );
    assert_eq!(
        accepted.status,
        303,
        "{}",
        String::from_utf8_lossy(&accepted.body)
    );
    {
        let conn = open(&cfg.db_path).unwrap();
        let state_name: String = conn
            .query_row("SELECT state FROM jobs WHERE id = 'j_ok'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(state_name, "accepted");
    }
    drop(running);
}

#[test]
fn a_reply_click_writes_one_outbox_file_and_notify_off_does_not() {
    let _rm = Rm(scratch_dir());
    let outbox = _rm.0.join("outbox");
    fs::create_dir_all(&outbox).unwrap();
    let (cfg, running) = {
        let mut last = None;
        let mut started = None;
        for _ in 0..5 {
            let mut cfg = isolated(&_rm.0, free_port());
            cfg.teams = Some(crate::config::TeamsNotify {
                enabled: true,
                outbox: outbox.clone(),
                stuck_after: std::time::Duration::from_secs(180),
            });
            match Running::start(cfg.clone()) {
                Ok(running) => {
                    started = Some((cfg, running));
                    break;
                }
                Err(err) => last = Some(err),
            }
        }
        started.unwrap_or_else(|| panic!("daemon did not start: {last:?}"))
    };
    let payload = json!({
        "source": "teams",
        "external_id": "m-1",
        "title": "Ship it",
        "body": "body",
        "kind": "ops",
        "reply_to": {
            "kind": "chat",
            "chatId": "19:abc@unq.gbl.spaces",
            "senderId": "aad-1",
            "senderName": "Yuki",
            "senderKind": "person"
        }
    });
    let created = api(
        &cfg,
        "POST",
        "/v1/items",
        Some(payload.to_string().as_bytes()),
    );
    assert_eq!(
        created.status,
        200,
        "{}",
        String::from_utf8_lossy(&created.body)
    );
    let created: Value = serde_json::from_slice(&created.body).unwrap();
    let id = created["id"].as_str().unwrap().to_string();
    let message_id = {
        let conn = open(&cfg.db_path).unwrap();
        let target: String = conn
            .query_row(
                "SELECT reply_target FROM items WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO messages (
                id, item_id, target_json, text, state, author, created_at
             ) VALUES ('m_one', ?1, ?2, 'landed <x>', 'draft', 'human', '2026-01-01T00:00:00Z')",
            params![id, target],
        )
        .unwrap();
        "m_one".to_string()
    };
    let card = tcp(&cfg, "GET", &format!("/i/{id}/card"), None);
    let card_html = String::from_utf8(card.body).unwrap();
    assert!(card_html.contains(&format!("action=\"/i/{id}/messages/{message_id}/send\"")));
    assert!(card_html.contains(">send</button>"));
    assert!(card_html.contains(&format!("action=\"/i/{id}/message\"")));

    let sent = tcp(
        &cfg,
        "POST",
        &format!("/i/{id}/messages/{message_id}/send"),
        Some(b"text=landed+%3Cx%3E"),
    );
    assert_eq!(sent.status, 303, "{}", String::from_utf8_lossy(&sent.body));
    let file = outbox.join(format!("keel-{id}-{message_id}.json"));
    let value: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(value["kind"], "chat");
    assert_eq!(value["chatId"], "19:abc@unq.gbl.spaces");
    assert_eq!(value["html"], "<p>🤖 {{@aad-1}} landed &lt;x&gt;</p>");
    assert_eq!(value["mentions"][0]["id"], "aad-1");
    assert_eq!(value["mentions"][0]["name"], "Yuki");
    assert!(value.get("mention").is_none());
    assert!(value.get("teamId").is_none());
    {
        let conn = open(&cfg.db_path).unwrap();
        let stored: String = conn
            .query_row(
                "SELECT text FROM messages WHERE id = ?1",
                params![message_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, "🤖 landed <x>");
        let detail: String = conn
            .query_row(
                "SELECT detail FROM events WHERE item_id = ?1 AND kind = 'reply'",
                params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!detail.contains("landed"), "{detail}");
    }
    let again = tcp(
        &cfg,
        "POST",
        &format!("/i/{id}/messages/{message_id}/send"),
        Some(b"text=again"),
    );
    assert_eq!(again.status, 409);
    assert!(String::from_utf8_lossy(&again.body).contains("message already sent"));
    let reread: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(reread["html"], "<p>🤖 {{@aad-1}} landed &lt;x&gt;</p>");
    drop(running);

    let _off = Rm(scratch_dir());
    let (off_cfg, off_running) = boot_at(&_off.0).unwrap();
    let created = api(
        &off_cfg,
        "POST",
        "/v1/items",
        Some(payload.to_string().as_bytes()),
    );
    assert_eq!(
        created.status,
        200,
        "{}",
        String::from_utf8_lossy(&created.body)
    );
    let created: Value = serde_json::from_slice(&created.body).unwrap();
    let off_id = created["id"].as_str().unwrap().to_string();
    {
        let conn = open(&off_cfg.db_path).unwrap();
        let target: String = conn
            .query_row(
                "SELECT reply_target FROM items WHERE id = ?1",
                params![off_id],
                |row| row.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO messages (
                id, item_id, target_json, text, state, author, created_at
             ) VALUES ('m_off', ?1, ?2, 'waiting', 'draft', 'human', '2026-01-01T00:00:00Z')",
            params![off_id, target],
        )
        .unwrap();
    }
    let card = tcp(&off_cfg, "GET", &format!("/i/{off_id}/card"), None);
    assert!(String::from_utf8_lossy(&card.body).contains("Teams sending is off."));
    let blocked = tcp(
        &off_cfg,
        "POST",
        &format!("/i/{off_id}/messages/m_off/send"),
        Some(b"text=waiting"),
    );
    assert_eq!(blocked.status, 400);
    assert!(String::from_utf8_lossy(&blocked.body).contains("Teams sending is off."));
    {
        let conn = open(&off_cfg.db_path).unwrap();
        let state_name: String = conn
            .query_row("SELECT state FROM messages WHERE id = 'm_off'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(state_name, "draft");
    }
    drop(off_running);
}

#[test]
fn fix_sends_an_approved_review_back_to_the_implementer() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let created = post_item(&cfg, "Fix the residual", "body");
    let id = created["id"].as_str().unwrap().to_string();
    {
        let conn = open(&cfg.db_path).unwrap();
        conn.execute(
            "UPDATE items SET state = 'implementing' WHERE id = ?1",
            params![id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO jobs
                (id, item_id, title, state, depth, ord, implementer_worker,
                 review_rev, review_json, updated_at)
             VALUES
                ('j_gap', ?1, 'Close the gap', 'feedback_pending', 1, 0, 'grok:impl',
                 1, ?2, '2026-11-29T00:00:00Z')",
            params![
                id,
                r#"{"verdict":"approve","summary":"The wire is sound","residual_risk":"the latch is still open"}"#
            ],
        )
        .unwrap();
    }
    let path = format!("/i/{id}/jobs/j_gap/fix");
    let blocked = tcp_with(
        &cfg,
        "POST",
        &path,
        Some(b"".as_slice()),
        &[("sec-fetch-site", "cross-site")],
    );
    assert_eq!(blocked.status, 403);
    let sent = tcp(&cfg, "POST", &path, Some(b"".as_slice()));
    assert_eq!(sent.status, 303, "{}", String::from_utf8_lossy(&sent.body));
    {
        let conn = open(&cfg.db_path).unwrap();
        let state_name: String = conn
            .query_row("SELECT state FROM jobs WHERE id = 'j_gap'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(state_name, "queued");
        let note: String = conn
            .query_row(
                "SELECT text FROM job_notes WHERE job_id = 'j_gap'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(note.contains("still leaves open"), "{note}");
        assert!(note.contains("the latch is still open"), "{note}");
        assert!(note.contains("The wire is sound"), "{note}");
        assert!(wants_auto_implement(&conn, "j_gap").unwrap());
    }
    let board = String::from_utf8(tcp(&cfg, "GET", "/board", None).body).unwrap();
    assert!(!board.contains(&format!("action=\"/i/{id}/jobs/j_gap/fix\"")));
    assert!(!board.contains(&format!("action=\"/i/{id}/jobs/j_gap/accept\"")));
    drop(running);
}

#[test]
fn a_refused_plan_shows_its_reason_on_the_card_until_the_next_claim() {
    let mut conn = crate::db::open_in_memory().unwrap();
    let raw = RawIntake {
        source: "teams".into(),
        external_id: None,
        title: "Check the logs".into(),
        body: "body".into(),
        repo: None,
        target_branch: None,
        kind: "code".into(),
        drop_reason: None,
        link: None,
        adapter: None,
        reply_target: None,
        project: None,
    };
    let id = state::create_item(&mut conn, raw).unwrap();
    let spec = || state::ClaimSpec::daemon("claude:plan", state::Role::Plan);
    let db = Mutex::new(conn);
    let root = scratch_dir();
    let _rm = Rm(root.clone());
    state::claim_item(&mut db.lock().unwrap(), &id, spec()).unwrap();
    let error = abandon_failed_spawn(
        &db,
        Target::Item,
        &id,
        &root,
        &root,
        proc::SpawnFailure {
            error: Error::Invalid("plan repo and branch are set together".into()),
            group_live: false,
        },
    );
    assert!(error.to_string().contains("set together"));

    let mut conn = db.lock().unwrap();
    let (actor, to_state, detail): (String, String, String) = conn
        .query_row(
            "SELECT actor, to_state, detail FROM events
             WHERE item_id = ?1 AND kind = 'release'",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(actor, "daemon");
    assert_eq!(to_state, "inbox");
    assert!(detail.starts_with(state::FAILED_RUN), "{detail}");
    let failures = load_card_failures(&conn, &id).unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].0, "Plan");
    assert!(failures[0].1.contains("set together"), "{failures:?}");

    // A note keeps the reason. A failed run is not a restart.
    state::note(&mut conn, &id, "look at the logs first").unwrap();
    assert_eq!(load_card_failures(&conn, &id).unwrap().len(), 1);
    assert!(!pending_restart(&conn, &id, "planning", "plan").unwrap());

    state::claim_item(&mut conn, &id, spec()).unwrap();
    assert!(load_card_failures(&conn, &id).unwrap().is_empty());
    // A person stopping the run is not a failure.
    state::release_item(&mut conn, &id, state::Release::human()).unwrap();
    assert!(load_card_failures(&conn, &id).unwrap().is_empty());
}

#[test]
fn show_keeps_the_last_ten_events_newest_first() {
    let _rm = Rm(scratch_dir());
    let cfg = isolated(&_rm.0, free_port());
    fs::create_dir_all(&cfg.data_dir).unwrap();
    let id = {
        let mut conn = open(&cfg.db_path).unwrap();
        let id = state::create_item(
            &mut conn,
            RawIntake {
                source: "cli".into(),
                external_id: None,
                title: "Events".into(),
                body: "body".into(),
                repo: None,
                target_branch: None,
                kind: "code".into(),
                drop_reason: None,
                link: None,
                adapter: None,
                reply_target: None,
                project: None,
            },
        )
        .unwrap();
        for n in 0..12 {
            conn.execute(
                "INSERT INTO events (at, actor, item_id, kind, detail)
                 VALUES ('2026-11-25T00:00:00Z', 'human', ?1, 'note', ?2)",
                params![id, format!("n{n}")],
            )
            .unwrap();
        }
        id
    };
    let (cfg, running) = {
        let running = Running::start(cfg.clone()).unwrap();
        (cfg, running)
    };
    let show = api(&cfg, "GET", &format!("/v1/items/{id}"), None);
    let show: Value = serde_json::from_slice(&show.body).unwrap();
    let events = show["events"].as_array().unwrap();
    assert_eq!(events.len(), 10);
    let ids: Vec<i64> = events
        .iter()
        .map(|event| event["id"].as_i64().unwrap())
        .collect();
    let mut sorted = ids.clone();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(ids, sorted);
    assert_eq!(events[0]["detail"], "n11");
    assert!(events
        .iter()
        .all(|event| event["detail"] != "n0" && event["detail"] != "n1"));
    assert!(events.iter().all(|event| event["kind"] != "create"));
    drop(running);
}

fn post(cfg: &Config, path: &str, body: Value) -> Response {
    api(cfg, "POST", path, Some(body.to_string().as_bytes()))
}

fn post_cli(cfg: &Config, path: &str, body: Value) -> Response {
    let mut stream = UnixStream::connect(&cfg.socket_path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    crate::cli::admin_exchange(
        &mut stream,
        "cli",
        "POST",
        path,
        Some(body.to_string().as_bytes()),
    )
    .unwrap()
}

#[test]
fn claim_heartbeat_release_stay_off_the_document_port() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let created = post_item(&cfg, "Claim me", "body");
    let id = created["id"].as_str().unwrap().to_string();

    let claimed = post(
        &cfg,
        &format!("/v1/items/{id}/claim"),
        json!({"role": "plan", "adapter": "cli"}),
    );
    assert_eq!(
        claimed.status,
        200,
        "{}",
        String::from_utf8_lossy(&claimed.body)
    );
    let claimed: Value = serde_json::from_slice(&claimed.body).unwrap();
    let token = claimed["claim_token"].as_str().unwrap().to_string();
    // No repo, so plan uses a scratch directory rather than a git worktree.
    let scratch = cfg.work_root.join("scratch").join(&id).join("plan");
    assert_eq!(claimed["worktree"].as_str(), scratch.to_str());
    assert!(scratch.is_dir());
    assert!(claimed["snapshot"].is_null());
    let prompt_path = claimed["prompt_path"].as_str().unwrap();
    assert!(Path::new(prompt_path).is_file());
    let pid: Option<i64> = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT claim_pid FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(pid.is_none());

    let expired = post(
        &cfg,
        &format!("/v1/items/{id}/release"),
        json!({"cause": "expiry", "pid_gone": true}),
    );
    assert_eq!(
        expired.status,
        409,
        "{}",
        String::from_utf8_lossy(&expired.body)
    );
    assert!(String::from_utf8_lossy(&expired.body).contains("null claim_pid"));
    let state: String = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT state FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "planning");

    let bare = post(&cfg, &format!("/v1/items/{id}/release"), json!({}));
    assert_eq!(bare.status, 400, "{}", String::from_utf8_lossy(&bare.body));
    assert!(String::from_utf8_lossy(&bare.body).contains("claim_token"));

    open(&cfg.db_path)
        .unwrap()
        .execute(
            "UPDATE items SET lease_until = '2000-01-01T00:00:00Z' WHERE id = ?1",
            params![id],
        )
        .unwrap();
    let beat = post(
        &cfg,
        &format!("/v1/items/{id}/heartbeat"),
        json!({"claim_token": token}),
    );
    assert_eq!(beat.status, 200, "{}", String::from_utf8_lossy(&beat.body));
    let beat: Value = serde_json::from_slice(&beat.body).unwrap();
    assert_ne!(beat["lease_until"], "2000-01-01T00:00:00Z");

    let tcp_claim = tcp(
        &cfg,
        "POST",
        &format!("/v1/items/{id}/claim"),
        Some(br#"{"role":"plan"}"#),
    );
    assert_eq!(tcp_claim.status, 405);
    let tcp_release = tcp(
        &cfg,
        "POST",
        &format!("/v1/items/{id}/release"),
        Some(b"{}"),
    );
    assert_eq!(tcp_release.status, 405);
    let tcp_resolve = tcp(&cfg, "GET", &format!("/v1/resolve?id={id}"), None);
    assert_eq!(tcp_resolve.status, 404);

    let released = post_cli(&cfg, &format!("/v1/items/{id}/release"), json!({}));
    assert_eq!(
        released.status,
        200,
        "{}",
        String::from_utf8_lossy(&released.body)
    );
    let released: Value = serde_json::from_slice(&released.body).unwrap();
    assert_eq!(released["state"], "inbox");
    drop(running);
}

#[test]
fn missing_token_does_not_expire_an_external_lease() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let created = post_item(&cfg, "External", "body");
    let id = created["id"].as_str().unwrap().to_string();
    let claimed = post(
        &cfg,
        &format!("/v1/items/{id}/claim"),
        json!({"role": "plan", "adapter": "mcp", "pid": std::process::id()}),
    );
    assert_eq!(
        claimed.status,
        200,
        "{}",
        String::from_utf8_lossy(&claimed.body)
    );
    let external: i64 = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT claim_external FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(external, 1);
    let pgid: Option<i64> = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT claim_pgid FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(pgid.is_none());

    // The recorded pid is dead, so a real expiry would clear the row.
    // A body with no token must not take that path.
    open(&cfg.db_path)
        .unwrap()
        .execute(
            "UPDATE items SET claim_pid = 2147483646, claim_starttime = '1' WHERE id = ?1",
            params![id],
        )
        .unwrap();
    let bare = post(&cfg, &format!("/v1/items/{id}/release"), json!({}));
    assert_eq!(bare.status, 400, "{}", String::from_utf8_lossy(&bare.body));
    let state: String = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT state FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "planning");

    let expired = post(
        &cfg,
        &format!("/v1/items/{id}/release"),
        json!({"cause": "expiry"}),
    );
    assert_eq!(
        expired.status,
        200,
        "{}",
        String::from_utf8_lossy(&expired.body)
    );
    let state: String = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT state FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "inbox");
    drop(running);
}

#[test]
fn fake_adapter_heartbeats_the_job_route() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let created = post_item(&cfg, "Implement", "body");
    let item_id = created["id"].as_str().unwrap().to_string();
    let repo = _rm.0.join("repo");
    let head = crate::git::init_repo(&repo);
    let before = head.clone();
    open(&cfg.db_path)
        .unwrap()
        .execute(
            "UPDATE items SET state = 'awaiting_implementation', repo = ?1, target_branch = 'main', base_sha = ?2
             WHERE id = ?3",
            params![repo.to_str().unwrap(), head, item_id],
        )
        .unwrap();
    open(&cfg.db_path)
        .unwrap()
        .execute(
            "INSERT INTO jobs (id, item_id, title, acceptance, state, depth, ord, base_sha, updated_at)
             VALUES ('j_impl', ?1, 'Leaf', '', 'queued', 1, 0, ?2, '2026-11-25T00:00:00Z')",
            params![item_id, head],
        )
        .unwrap();
    let claimed = post(
        &cfg,
        "/v1/jobs/j_impl/claim",
        json!({"role": "implement", "adapter": "fake", "worker_id": "fake:impl"}),
    );
    assert_eq!(
        claimed.status,
        200,
        "{}",
        String::from_utf8_lossy(&claimed.body)
    );
    let claimed: Value = serde_json::from_slice(&claimed.body).unwrap();
    let token = claimed["claim_token"].as_str().unwrap().to_string();
    assert_eq!(claimed["snapshot"]["head"], before);
    assert_eq!(crate::git::rev_parse(&repo, "HEAD").unwrap(), before);
    let worktree = claimed["worktree"].as_str().unwrap();
    assert!(Path::new(worktree).is_dir());
    assert!(claimed["prompt_path"]
        .as_str()
        .unwrap()
        .ends_with("j_impl.txt"));
    open(&cfg.db_path)
        .unwrap()
        .execute(
            "UPDATE jobs SET lease_until = '2000-01-01T00:00:00Z' WHERE id = 'j_impl'",
            [],
        )
        .unwrap();

    let adapter = claim::FakeAdapter {
        socket_path: cfg.socket_path.clone(),
        pause: Duration::from_millis(250),
    };
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let handle = thread::spawn(move || {
        started_tx.send(()).unwrap();
        adapter.heartbeat(crate::state::Role::Implement, "j_impl", &token)
    });
    started_rx.recv().unwrap();
    thread::sleep(Duration::from_millis(40));
    let status_at = std::time::Instant::now();
    let status = api(&cfg, "GET", "/v1/status", None);
    assert_eq!(status.status, 200);
    assert!(
        status_at.elapsed() < Duration::from_millis(200),
        "status blocked for {:?}",
        status_at.elapsed()
    );
    let path = handle.join().unwrap().unwrap();
    assert_eq!(path, "/v1/jobs/j_impl/heartbeat");
    let lease: String = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT lease_until FROM jobs WHERE id = 'j_impl'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_ne!(lease, "2000-01-01T00:00:00Z");
    let item_lease: Option<String> = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT lease_until FROM items WHERE id = ?1",
            params![item_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(item_lease.is_none());

    let released = post_cli(&cfg, "/v1/jobs/j_impl/release", json!({}));
    assert_eq!(
        released.status,
        200,
        "{}",
        String::from_utf8_lossy(&released.body)
    );
    let released: Value = serde_json::from_slice(&released.body).unwrap();
    assert_eq!(released["state"], "queued");

    open(&cfg.db_path)
        .unwrap()
        .execute(
            "UPDATE jobs SET state = 'ready_for_review', implementer_worker = 'fake:impl'
             WHERE id = 'j_impl'",
            [],
        )
        .unwrap();
    let review = post(
        &cfg,
        "/v1/jobs/j_impl/claim",
        json!({"role": "review", "adapter": "fake", "worker_id": "fake:rev"}),
    );
    assert_eq!(
        review.status,
        200,
        "{}",
        String::from_utf8_lossy(&review.body)
    );
    let review: Value = serde_json::from_slice(&review.body).unwrap();
    let token = review["claim_token"].as_str().unwrap().to_string();
    let adapter = claim::FakeAdapter {
        socket_path: cfg.socket_path.clone(),
        pause: Duration::ZERO,
    };
    let path = adapter
        .heartbeat(crate::state::Role::Review, "j_impl", &token)
        .unwrap();
    assert_eq!(path, "/v1/jobs/j_impl/heartbeat");
    let released = post_cli(&cfg, "/v1/jobs/j_impl/release", json!({}));
    assert_eq!(
        released.status,
        200,
        "{}",
        String::from_utf8_lossy(&released.body)
    );
    let same = post(
        &cfg,
        "/v1/jobs/j_impl/claim",
        json!({"role": "review", "worker_id": "fake:impl"}),
    );
    assert_eq!(same.status, 409, "{}", String::from_utf8_lossy(&same.body));
    assert!(String::from_utf8_lossy(&same.body).contains("implementer"));
    drop(running);
}

#[test]
fn resolve_asks_for_the_full_id_when_a_prefix_matches_both() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    // The socket is bound before the schema commit. Wait until the accept loop.
    assert_eq!(api(&cfg, "GET", "/v1/status", None).status, 200);
    open(&cfg.db_path)
        .unwrap()
        .execute(
            "INSERT INTO items (id, title, body, source, state, created_at, updated_at)
             VALUES ('ab_item', 't', 'b', 'cli', 'inbox', '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z')",
            [],
        )
        .unwrap();
    open(&cfg.db_path)
        .unwrap()
        .execute(
            "INSERT INTO jobs (id, item_id, title, state, depth, ord, updated_at)
             VALUES ('ab_job', 'ab_item', 't', 'queued', 1, 0, '2026-11-25T00:00:00Z')",
            [],
        )
        .unwrap();
    let both = api(&cfg, "GET", "/v1/resolve?id=ab", None);
    assert_eq!(both.status, 409, "{}", String::from_utf8_lossy(&both.body));
    assert!(String::from_utf8_lossy(&both.body).contains("full id"));
    let item = api(&cfg, "GET", "/v1/resolve?id=ab_item", None);
    assert_eq!(item.status, 200);
    let item: Value = serde_json::from_slice(&item.body).unwrap();
    assert_eq!(item["kind"], "item");
    assert_eq!(item["id"], "ab_item");
    let job = api(&cfg, "GET", "/v1/resolve?id=ab_job", None);
    let job: Value = serde_json::from_slice(&job.body).unwrap();
    assert_eq!(job["kind"], "job");
    let missing = api(&cfg, "GET", "/v1/resolve?id=nope", None);
    assert_eq!(missing.status, 404);
    drop(running);
}

#[test]
fn an_omitted_run_uses_the_card_worker() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    assert_eq!(api(&cfg, "GET", "/v1/status", None).status, 200);
    open(&cfg.db_path)
        .unwrap()
        .execute(
            "INSERT INTO items (id, title, body, source, state, created_at, updated_at)
             VALUES ('k_card', 't', 'b', 'cli', 'inbox', '2026-11-25T00:00:00Z', '2026-11-25T00:00:00Z')",
            [],
        )
        .unwrap();
    open(&cfg.db_path)
        .unwrap()
        .execute(
            "INSERT INTO jobs (id, item_id, title, state, depth, ord, updated_at)
             VALUES ('j_card', 'k_card', 't', 'queued', 1, 0, '2026-11-25T00:00:00Z')",
            [],
        )
        .unwrap();
    let grok = api(&cfg, "GET", "/v1/worker?id=k_card&role=plan", None);
    assert_eq!(grok.status, 200, "{}", String::from_utf8_lossy(&grok.body));
    let grok: Value = serde_json::from_slice(&grok.body).unwrap();
    assert_eq!(grok["adapter"], "grok");
    open(&cfg.db_path)
        .unwrap()
        .execute("UPDATE items SET adapter = 'claude' WHERE id = 'k_card'", [])
        .unwrap();
    let claude = api(&cfg, "GET", "/v1/worker?id=j_card&role=implement", None);
    assert_eq!(claude.status, 200, "{}", String::from_utf8_lossy(&claude.body));
    let claude: Value = serde_json::from_slice(&claude.body).unwrap();
    assert_eq!(claude["adapter"], "claude");
    assert_eq!(claude["kind"], "job");
    let missing = api(&cfg, "GET", "/v1/worker?id=nope&role=plan", None);
    assert_eq!(missing.status, 404);
    drop(running);
}

fn claim_role(cfg: &Config, id: &str, role: &str) -> String {
    let claimed = post(
        cfg,
        &format!("/v1/items/{id}/claim"),
        json!({"role": role, "adapter": "cli", "worker_id": format!("cli:{role}")}),
    );
    assert_eq!(
        claimed.status,
        200,
        "{}",
        String::from_utf8_lossy(&claimed.body)
    );
    let claimed: Value = serde_json::from_slice(&claimed.body).unwrap();
    claimed["claim_token"].as_str().unwrap().to_string()
}

fn item_state_of(cfg: &Config, id: &str) -> String {
    open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT state FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn note_waive_revise_approve_and_drop() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let repo = _rm.0.join("repo");
    crate::git::init_repo(&repo);
    let repo_s = repo.to_str().unwrap();
    let created = api(
        &cfg,
        "POST",
        "/v1/items",
        Some(
            json!({
                "source": "cli",
                "title": "Pin <walk>",
                "body": "body",
                "repo": repo_s,
                "target_branch": "feat",
            })
            .to_string()
            .as_bytes(),
        ),
    );
    assert_eq!(
        created.status,
        200,
        "{}",
        String::from_utf8_lossy(&created.body)
    );
    let created: Value = serde_json::from_slice(&created.body).unwrap();
    let id = created["id"].as_str().unwrap().to_string();

    let early = tcp(&cfg, "GET", &format!("/i/{id}/plan"), None);
    assert_eq!(early.status, 404);

    let token = claim_role(&cfg, &id, "plan");
    let document = r#"{"summary":"Pin </script>","jobs":[{"title":"Walk","acceptance":"listed"}],"sections":[{"heading":"Scope <a>","body":"no twin"}]}"#;
    let submitted = post(
        &cfg,
        &format!("/v1/items/{id}/submit"),
        json!({"claim_token": token, "document": document}),
    );
    assert_eq!(
        submitted.status,
        200,
        "{}",
        String::from_utf8_lossy(&submitted.body)
    );
    let submitted: Value = serde_json::from_slice(&submitted.body).unwrap();
    assert_eq!(submitted["state"], "awaiting_plan_review");
    assert_eq!(submitted["plan_rev"], 1);
    assert_eq!(submitted["plan_url"], cfg.plan_url(&id));
    let stored: String = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT plan_json FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, document);
    let rel: String = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT plan_relpath FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rel, format!("docs/{id}/plan/r1.html"));

    let canonical = cfg.docs_dir.join(&id).join("plan").join("r1.html");
    let published = cfg.publish_root.join("keel").join(&id).join("plan.html");
    let html = fs::read_to_string(&canonical).unwrap();
    assert_eq!(html, fs::read_to_string(&published).unwrap());
    assert!(!cfg.docs_dir.join(&id).join("plan.md").exists());
    assert!(!published.with_extension("md").exists());
    assert_eq!(html.matches("</script>").count(), 1);
    assert!(html.contains("Pin &lt;/script&gt;"));
    assert!(html.contains("Scope &lt;a&gt;"));
    assert!(html.contains("no twin"));
    assert!(html.contains("script-src 'none'"));
    assert!(!html.to_ascii_lowercase().contains("<button"));
    assert!(!html.to_ascii_lowercase().contains("<form"));
    let doc = keel_doc(&html);
    assert_eq!(doc["keel"], 1);
    assert_eq!(doc["kind"], "plan");
    assert_eq!(doc["item_id"], id);
    assert!(doc["job_id"].is_null());
    assert_eq!(doc["rev"], 1);
    assert_eq!(doc["summary"], "Pin </script>");
    assert_eq!(doc["jobs"][0]["title"], "Walk");
    assert!(doc["jobs"][0]["id"].is_null());
    assert!(doc["diff"].is_null());

    fs::remove_file(&canonical).unwrap();
    let repaired = tcp(&cfg, "GET", &format!("/i/{id}/plan"), None);
    assert_eq!(repaired.status, 200);
    assert_eq!(repaired.body, fs::read(&canonical).unwrap());
    let old = tcp(&cfg, "GET", &format!("/i/{id}/plan/r/1"), None);
    assert_eq!(old.status, 200);
    let card_html =
        String::from_utf8(tcp(&cfg, "GET", &format!("/i/{id}/card"), None).body).unwrap();
    let summary_at = card_html.find("Pin &lt;/script&gt;").expect("plan summary");
    let section_at = card_html.find("Scope &lt;a&gt;").expect("section");
    let comment_at = card_html
        .find(&format!("action=\"/i/{id}/note\""))
        .expect("comment");
    let filed_at = card_html
        .find("<pre class=\"body\">body</pre>")
        .expect("filed body");
    assert!(summary_at < section_at && section_at < comment_at && comment_at < filed_at);
    assert!(card_html.contains(">Walk</span>"));
    assert!(!card_html.contains(&format!("href=\"/i/{id}/plan\"")));
    let card_doc = keel_doc(&card_html);
    assert_eq!(card_doc["kind"], "card");
    assert_eq!(card_doc["summary"], "Pin </script>");
    assert_eq!(card_doc["jobs"][0]["title"], "Walk");

    let not_held = post(
        &cfg,
        &format!("/v1/items/{id}/submit"),
        json!({
            "claim_token": "stale",
            "document": r#"{"summary":"s","jobs":[{"title":"t","subjobs":[{"title":"child"}]}]}"#,
        }),
    );
    assert_eq!(
        not_held.status,
        409,
        "{}",
        String::from_utf8_lossy(&not_held.body)
    );
    assert!(String::from_utf8_lossy(&not_held.body).contains("planning"));
    assert_eq!(item_state_of(&cfg, &id), "awaiting_plan_review");

    let first = post(
        &cfg,
        &format!("/v1/items/{id}/note"),
        json!({"text": "first"}),
    );
    assert_eq!(
        first.status,
        200,
        "{}",
        String::from_utf8_lossy(&first.body)
    );
    let first: Value = serde_json::from_slice(&first.body).unwrap();
    let first_id = first["point_id"].as_str().unwrap().to_string();
    assert_eq!(first["state"], "revision_requested");
    let second = post(
        &cfg,
        &format!("/v1/items/{id}/note"),
        json!({"text": "second"}),
    );
    let second: Value = serde_json::from_slice(&second.body).unwrap();
    let second_id = second["point_id"].as_str().unwrap().to_string();
    let bare_waive = post(
        &cfg,
        &format!("/v1/items/{id}/waive"),
        json!({"point_id": first_id}),
    );
    assert_eq!(bare_waive.status, 400);
    let waived = post_cli(
        &cfg,
        &format!("/v1/items/{id}/waive"),
        json!({"point_id": first_id}),
    );
    assert_eq!(
        waived.status,
        200,
        "{}",
        String::from_utf8_lossy(&waived.body)
    );
    let waived: Value = serde_json::from_slice(&waived.body).unwrap();
    assert_eq!(waived["state"], "revision_requested");
    let last = post_cli(
        &cfg,
        &format!("/v1/items/{id}/waive"),
        json!({"point_id": second_id}),
    );
    let last: Value = serde_json::from_slice(&last.body).unwrap();
    assert_eq!(last["state"], "awaiting_plan_review");

    let keep = post(
        &cfg,
        &format!("/v1/items/{id}/note"),
        json!({"text": "keep"}),
    );
    let keep: Value = serde_json::from_slice(&keep.body).unwrap();
    let keep_id = keep["point_id"].as_str().unwrap().to_string();
    let mid_point = post(
        &cfg,
        &format!("/v1/items/{id}/note"),
        json!({"text": "mid"}),
    );
    let mid_point: Value = serde_json::from_slice(&mid_point.body).unwrap();
    let mid_id = mid_point["point_id"].as_str().unwrap().to_string();
    let fix = post(
        &cfg,
        &format!("/v1/items/{id}/note"),
        json!({"text": "fix"}),
    );
    let fix: Value = serde_json::from_slice(&fix.body).unwrap();
    let fix_id = fix["point_id"].as_str().unwrap().to_string();
    assert_eq!(item_state_of(&cfg, &id), "revision_requested");
    let token = claim_role(&cfg, &id, "revise");
    assert_eq!(item_state_of(&cfg, &id), "revising");
    let mid = post_cli(
        &cfg,
        &format!("/v1/items/{id}/waive"),
        json!({"point_id": mid_id}),
    );
    let mid: Value = serde_json::from_slice(&mid.body).unwrap();
    assert_eq!(mid["state"], "revising");
    let missing_point = post(
        &cfg,
        &format!("/v1/items/{id}/submit"),
        json!({
            "claim_token": token,
            "document": r#"{"summary":"nope","jobs":[],"resolved_point_ids":["p_missing"]}"#,
        }),
    );
    assert_eq!(missing_point.status, 400);
    assert_eq!(item_state_of(&cfg, &id), "revising");
    let rev: i64 = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT plan_rev FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rev, 1);
    let revised = format!(
        r#"{{"summary":"revised","jobs":[{{"title":"Walk","acceptance":"listed"}}],"resolved_point_ids":["{fix_id}"]}}"#
    );
    let submitted = post(
        &cfg,
        &format!("/v1/items/{id}/submit"),
        json!({"claim_token": token, "document": revised}),
    );
    assert_eq!(
        submitted.status,
        200,
        "{}",
        String::from_utf8_lossy(&submitted.body)
    );
    let submitted: Value = serde_json::from_slice(&submitted.body).unwrap();
    assert_eq!(submitted["state"], "awaiting_plan_review");
    assert_eq!(submitted["plan_rev"], 2);
    let fix_status: String = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT status FROM open_points WHERE id = ?1",
            params![fix_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(fix_status, "resolved");
    let keep_status: String = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT status FROM open_points WHERE id = ?1",
            params![keep_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(keep_status, "open");
    let open_blocked = post_cli(
        &cfg,
        &format!("/v1/items/{id}/approve"),
        json!({"base_sha": "fixture-base"}),
    );
    assert_eq!(
        open_blocked.status,
        409,
        "{}",
        String::from_utf8_lossy(&open_blocked.body)
    );
    assert!(String::from_utf8_lossy(&open_blocked.body).contains("open"));
    let cleared_keep = post_cli(
        &cfg,
        &format!("/v1/items/{id}/waive"),
        json!({"point_id": keep_id}),
    );
    let cleared_keep: Value = serde_json::from_slice(&cleared_keep.body).unwrap();
    assert_eq!(cleared_keep["state"], "awaiting_plan_review");
    let current = tcp(&cfg, "GET", &format!("/i/{id}/plan"), None);
    let current_html = String::from_utf8(current.body).unwrap();
    assert!(current_html.contains("revised"));
    assert!(current_html.contains("/plan/r/1"));
    let r1 = fs::read_to_string(cfg.docs_dir.join(&id).join("plan").join("r1.html")).unwrap();
    assert!(r1.contains("Pin &lt;/script&gt;"));
    assert!(!r1.contains("revised"));
    let token_after: Option<String> = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT claim_token FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(token_after.is_none());

    let block = post(
        &cfg,
        &format!("/v1/items/{id}/note"),
        json!({"text": "block"}),
    );
    let block: Value = serde_json::from_slice(&block.body).unwrap();
    let block_id = block["point_id"].as_str().unwrap().to_string();
    assert_eq!(block["state"], "revision_requested");
    let noted_html =
        fs::read_to_string(cfg.docs_dir.join(&id).join("plan").join("r2.html")).unwrap();
    assert!(noted_html.contains("block"));
    let blocked = post_cli(
        &cfg,
        &format!("/v1/items/{id}/approve"),
        json!({"base_sha": "fixture-base"}),
    );
    assert_eq!(
        blocked.status,
        409,
        "{}",
        String::from_utf8_lossy(&blocked.body)
    );
    let cleared = post_cli(
        &cfg,
        &format!("/v1/items/{id}/waive"),
        json!({"point_id": block_id}),
    );
    let cleared: Value = serde_json::from_slice(&cleared.body).unwrap();
    assert_eq!(cleared["state"], "awaiting_plan_review");
    let sneaky = post(
        &cfg,
        &format!("/v1/items/{id}/approve"),
        json!({"base_sha": "fixture-base"}),
    );
    assert_eq!(sneaky.status, 400);
    assert_eq!(item_state_of(&cfg, &id), "awaiting_plan_review");
    let approved = post_cli(
        &cfg,
        &format!("/v1/items/{id}/approve"),
        json!({"base_sha": "fixture-base"}),
    );
    assert_eq!(
        approved.status,
        200,
        "{}",
        String::from_utf8_lossy(&approved.body)
    );
    let approved: Value = serde_json::from_slice(&approved.body).unwrap();
    assert_eq!(approved["state"], "awaiting_implementation");
    assert_eq!(approved["base_sha"], "fixture-base");
    let job_id = approved["job_ids"][0].as_str().unwrap().to_string();
    assert!(approved["job_ids"].as_array().unwrap().len() == 1);
    let (job_title, job_base, job_state): (String, String, String) = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT title, base_sha, state FROM jobs WHERE id = ?1",
            params![job_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(job_title, "Walk");
    assert_eq!(job_base, "fixture-base");
    assert_eq!(job_state, "queued");
    let item_base: String = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT base_sha FROM items WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(item_base, "fixture-base");
    let planned = keel_doc(
        &fs::read_to_string(cfg.docs_dir.join(&id).join("plan").join("r2.html")).unwrap(),
    );
    assert_eq!(planned["jobs"][0]["id"], job_id);
    assert_eq!(planned["jobs"][0]["title"], "Walk");
    assert_eq!(planned["state"], "awaiting_implementation");

    let tcp_drop = tcp_with(
        &cfg,
        "POST",
        &format!("/v1/items/{id}/drop"),
        Some(br#"{"force":true}"#),
        &[("x-keel-surface", "cli")],
    );
    assert_eq!(tcp_drop.status, 405);
    assert_eq!(item_state_of(&cfg, &id), "awaiting_implementation");
    let dropped = post_cli(
        &cfg,
        &format!("/v1/items/{id}/drop"),
        json!({"force": false}),
    );
    assert_eq!(
        dropped.status,
        200,
        "{}",
        String::from_utf8_lossy(&dropped.body)
    );
    assert_eq!(item_state_of(&cfg, &id), "dropped");
    let job_state: String = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT state FROM jobs WHERE id = ?1",
            params![job_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(job_state, "cancelled");

    let bare = post_item(&cfg, "No repo", "body");
    let bare_id = bare["id"].as_str().unwrap();
    let token = claim_role(&cfg, bare_id, "plan");
    let submitted = post(
        &cfg,
        &format!("/v1/items/{bare_id}/submit"),
        json!({"claim_token": token, "document": {"summary":"s","jobs":[{"title":"T","acceptance":""}]}}),
    );
    assert_eq!(
        submitted.status,
        200,
        "{}",
        String::from_utf8_lossy(&submitted.body)
    );
    let refused = post_cli(
        &cfg,
        &format!("/v1/items/{bare_id}/approve"),
        json!({"base_sha": "fixture-base"}),
    );
    assert_eq!(
        refused.status,
        409,
        "{}",
        String::from_utf8_lossy(&refused.body)
    );
    assert!(String::from_utf8_lossy(&refused.body).contains("repo"));

    let empty = api(
        &cfg,
        "POST",
        "/v1/items",
        Some(
            json!({
                "source": "cli",
                "title": "One leaf",
                "body": "",
                "repo": repo_s,
                "target_branch": "feat",
            })
            .to_string()
            .as_bytes(),
        ),
    );
    let empty: Value = serde_json::from_slice(&empty.body).unwrap();
    let empty_id = empty["id"].as_str().unwrap();
    let token = claim_role(&cfg, empty_id, "plan");
    let submitted = post(
        &cfg,
        &format!("/v1/items/{empty_id}/submit"),
        json!({"claim_token": token, "document": {"summary":"solo","jobs":[]}}),
    );
    assert_eq!(
        submitted.status,
        200,
        "{}",
        String::from_utf8_lossy(&submitted.body)
    );
    let approved = post_cli(
        &cfg,
        &format!("/v1/items/{empty_id}/approve"),
        json!({"base_sha": "fixture-empty"}),
    );
    assert_eq!(
        approved.status,
        200,
        "{}",
        String::from_utf8_lossy(&approved.body)
    );
    let approved: Value = serde_json::from_slice(&approved.body).unwrap();
    let leaf = approved["job_ids"][0].as_str().unwrap();
    let leaf_title: String = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT title FROM jobs WHERE id = ?1",
            params![leaf],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(leaf_title, "One leaf");

    let nested_item = post_item(&cfg, "Nested", "body");
    let nested_id = nested_item["id"].as_str().unwrap();
    let token = claim_role(&cfg, nested_id, "plan");
    let rejected = post(
        &cfg,
        &format!("/v1/items/{nested_id}/submit"),
        json!({
            "claim_token": token,
            "document": r#"{"summary":"s","jobs":[{"title":"t","subjobs":[{"title":"child","subjobs":[{"title":"no"}]}]}]}"#,
        }),
    );
    assert_eq!(
        rejected.status,
        409,
        "{}",
        String::from_utf8_lossy(&rejected.body)
    );
    assert!(String::from_utf8_lossy(&rejected.body).contains("depth 3"));
    assert_eq!(item_state_of(&cfg, nested_id), "planning");
    assert!(!cfg.docs_dir.join(nested_id).join("plan").exists());
    let accepted = post(
        &cfg,
        &format!("/v1/items/{nested_id}/submit"),
        json!({
            "claim_token": token,
            "document": r#"{"summary":"s","jobs":[{"title":"t","subjobs":[{"title":"child"}]}]}"#,
        }),
    );
    assert_eq!(
        accepted.status,
        200,
        "{}",
        String::from_utf8_lossy(&accepted.body)
    );
    assert_eq!(item_state_of(&cfg, nested_id), "awaiting_plan_review");
    let html =
        fs::read_to_string(cfg.docs_dir.join(nested_id).join("plan").join("r1.html")).unwrap();
    assert!(html.contains("child"));
    assert!(html.contains("container"));
    assert!(html.contains("class=\"sub\""));
    let doc = keel_doc(&html);
    assert!(doc["jobs"][1]["parent_id"].as_str() == Some("t"));

    let loose = post_item(&cfg, "Loose", "");
    let loose_id = loose["id"].as_str().unwrap().to_string();
    let noted = post(
        &cfg,
        &format!("/v1/items/{loose_id}/note"),
        json!({"text": "while inbox"}),
    );
    let noted: Value = serde_json::from_slice(&noted.body).unwrap();
    assert_eq!(noted["state"], "inbox");
    let bare_drop = post(
        &cfg,
        &format!("/v1/items/{loose_id}/drop"),
        json!({"force": false}),
    );
    assert_eq!(bare_drop.status, 400);
    let dropped = post_cli(
        &cfg,
        &format!("/v1/items/{loose_id}/drop"),
        json!({"force": false}),
    );
    assert_eq!(
        dropped.status,
        200,
        "{}",
        String::from_utf8_lossy(&dropped.body)
    );
    assert_eq!(item_state_of(&cfg, &loose_id), "dropped");

    let held = post_item(&cfg, "Held", "");
    let held_id = held["id"].as_str().unwrap();
    let _token = claim_role(&cfg, held_id, "plan");
    assert_eq!(item_state_of(&cfg, held_id), "planning");
    let refused = post_cli(
        &cfg,
        &format!("/v1/items/{held_id}/drop"),
        json!({"force": false}),
    );
    assert_eq!(
        refused.status,
        409,
        "{}",
        String::from_utf8_lossy(&refused.body)
    );
    assert_eq!(item_state_of(&cfg, held_id), "planning");
    let forced = post_cli(
        &cfg,
        &format!("/v1/items/{held_id}/drop"),
        json!({"force": true}),
    );
    assert_eq!(
        forced.status,
        200,
        "{}",
        String::from_utf8_lossy(&forced.body)
    );
    assert_eq!(item_state_of(&cfg, held_id), "dropped");
    let pid: Option<i64> = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT claim_pid FROM items WHERE id = ?1",
            params![held_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(pid.is_none());
    let job_note = post(
        &cfg,
        &format!("/v1/jobs/{job_id}/note"),
        json!({"text": "nope"}),
    );
    assert_eq!(job_note.status, 400);
    drop(running);
}

#[test]
fn drop_force_signals_spawned_groups_and_spares_the_rest() {
    use std::process::{Command, Stdio};

    fn alive(pid: i64) -> bool {
        crate::psinfo::still_running(pid)
    }

    struct KillChild(Option<std::process::Child>);
    impl Drop for KillChild {
        fn drop(&mut self) {
            if let Some(child) = self.0.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();

    let spawned = post_item(&cfg, "Spawned", "body");
    let spawned_id = spawned["id"].as_str().unwrap().to_string();
    let claimed = post(
        &cfg,
        &format!("/v1/items/{spawned_id}/claim"),
        json!({"role": "plan", "adapter": "cli", "spawn": true}),
    );
    assert_eq!(
        claimed.status,
        200,
        "{}",
        String::from_utf8_lossy(&claimed.body)
    );
    let spawned_pid: i64 = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT claim_pid FROM items WHERE id = ?1",
            params![spawned_id],
            |row| row.get(0),
        )
        .unwrap();
    let _spawned_guard = crate::proc::GroupGuard {
        pgid: Some(spawned_pid),
        pid: Some(spawned_pid),
    };
    assert!(alive(spawned_pid));
    let refused = post_cli(
        &cfg,
        &format!("/v1/items/{spawned_id}/drop"),
        json!({"force": false}),
    );
    assert_eq!(
        refused.status,
        409,
        "{}",
        String::from_utf8_lossy(&refused.body)
    );
    assert!(alive(spawned_pid), "non-force drop signaled the group");

    let ext = post_item(&cfg, "External", "body");
    let ext_id = ext["id"].as_str().unwrap().to_string();
    let ext_child = Command::new("sleep")
        .arg("300")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let ext_pid = i64::from(ext_child.id());
    let _ext = KillChild(Some(ext_child));
    let claimed = post(
        &cfg,
        &format!("/v1/items/{ext_id}/claim"),
        json!({"role": "plan", "adapter": "mcp", "pid": ext_pid}),
    );
    assert_eq!(
        claimed.status,
        200,
        "{}",
        String::from_utf8_lossy(&claimed.body)
    );
    let dropped = post_cli(
        &cfg,
        &format!("/v1/items/{ext_id}/drop"),
        json!({"force": true}),
    );
    assert_eq!(
        dropped.status,
        200,
        "{}",
        String::from_utf8_lossy(&dropped.body)
    );
    assert!(alive(ext_pid), "drop --force signaled an external pid");

    let reused = post_item(&cfg, "Reused", "body");
    let reused_id = reused["id"].as_str().unwrap().to_string();
    let claimed = post(
        &cfg,
        &format!("/v1/items/{reused_id}/claim"),
        json!({"role": "plan", "adapter": "cli", "spawn": true}),
    );
    assert_eq!(
        claimed.status,
        200,
        "{}",
        String::from_utf8_lossy(&claimed.body)
    );
    let reused_pid: i64 = open(&cfg.db_path)
        .unwrap()
        .query_row(
            "SELECT claim_pid FROM items WHERE id = ?1",
            params![reused_id],
            |row| row.get(0),
        )
        .unwrap();
    let _reused_guard = crate::proc::GroupGuard {
        pgid: Some(reused_pid),
        pid: Some(reused_pid),
    };
    open(&cfg.db_path)
        .unwrap()
        .execute(
            "UPDATE items SET claim_starttime = '1' WHERE id = ?1",
            params![reused_id],
        )
        .unwrap();
    let dropped = post_cli(
        &cfg,
        &format!("/v1/items/{reused_id}/drop"),
        json!({"force": true}),
    );
    assert_eq!(
        dropped.status,
        200,
        "{}",
        String::from_utf8_lossy(&dropped.body)
    );
    assert!(alive(reused_pid), "drop --force signaled a reused pid");

    let bare = post_item(&cfg, "Null pid", "body");
    let bare_id = bare["id"].as_str().unwrap().to_string();
    let claimed = post(
        &cfg,
        &format!("/v1/items/{bare_id}/claim"),
        json!({"role": "plan", "adapter": "cli"}),
    );
    assert_eq!(
        claimed.status,
        200,
        "{}",
        String::from_utf8_lossy(&claimed.body)
    );
    let dropped = post_cli(
        &cfg,
        &format!("/v1/items/{bare_id}/drop"),
        json!({"force": true}),
    );
    assert_eq!(
        dropped.status,
        200,
        "{}",
        String::from_utf8_lossy(&dropped.body)
    );
    assert_eq!(item_state_of(&cfg, &bare_id), "dropped");

    let dropped = post_cli(
        &cfg,
        &format!("/v1/items/{spawned_id}/drop"),
        json!({"force": true}),
    );
    assert_eq!(
        dropped.status,
        200,
        "{}",
        String::from_utf8_lossy(&dropped.body)
    );
    assert_eq!(item_state_of(&cfg, &spawned_id), "dropped");
    assert!(!alive(spawned_pid), "drop --force left the spawned group");
    drop(running);
}

fn keel_doc(html: &str) -> Value {
    let marker = "<script type=\"application/json\" id=\"keel-doc\">";
    let start = html.find(marker).unwrap() + marker.len();
    let end = html[start..].find("</script>").unwrap() + start;
    serde_json::from_str(&html[start..end]).unwrap()
}

#[cfg(target_os = "linux")]
fn loopback_only(port: u16) -> bool {
    let text = fs::read_to_string("/proc/net/tcp").unwrap();
    let suffix = format!(":{port:04X}");
    let mut found = false;
    for line in text.lines().skip(1) {
        let Some(local) = line.split_whitespace().nth(1) else {
            continue;
        };
        if local.ends_with(&suffix) {
            found = true;
            let ip = local.split(':').next().unwrap_or("");
            if ip != "0100007F" {
                return false;
            }
        }
    }
    found
}

fn typed_admin(cfg: &Config, request: keel_wire::AdminRequest) -> keel_wire::AdminResponse {
    let mut stream = UnixStream::connect(&cfg.socket_path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    keel_wire::write_message(&mut stream, keel_wire::TAG_ADMIN, 1, &request).unwrap();
    let (_header, reply): (keel_wire::Header, keel_wire::AdminResponse) =
        keel_wire::read_message(&mut stream, None).unwrap();
    reply
}

#[test]
fn typed_admin_frames_reach_the_hot_read_routes() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let created = post_item(&cfg, "Typed card", "body");
    let id = created["id"].as_str().unwrap().to_string();

    let status = typed_admin(&cfg, keel_wire::AdminRequest::Status);
    assert_eq!(status.status, 200, "{}", status.body);
    assert!(status.body.contains("counts"), "{}", status.body);

    let list = typed_admin(
        &cfg,
        keel_wire::AdminRequest::List {
            state: Some("inbox".into()),
        },
    );
    assert_eq!(list.status, 200, "{}", list.body);
    assert!(list.body.contains("Typed card"), "{}", list.body);

    let card = typed_admin(&cfg, keel_wire::AdminRequest::Card { id: id.clone() });
    assert_eq!(card.status, 200, "{}", card.body);
    assert!(card.body.contains("Typed card"), "{}", card.body);

    let queue = typed_admin(
        &cfg,
        keel_wire::AdminRequest::Queue {
            name: "plan-review".into(),
        },
    );
    assert_eq!(queue.status, 200, "{}", queue.body);

    let bad = typed_admin(
        &cfg,
        keel_wire::AdminRequest::Card {
            id: "../escape".into(),
        },
    );
    assert_eq!(bad.status, 404);
    drop(running);
}

#[test]
fn calendar_routes_add_list_link_done_and_delete() {
    let _rm = Rm(scratch_dir());
    let (cfg, running) = boot_at(&_rm.0).unwrap();
    let created = post(
        &cfg,
        "/v1/calendar",
        json!({
            "kind": "task",
            "title": "Dentist",
            "body": "",
            "date": "2026-12-18",
            "start_min": 540,
            "end_min": null,
            "done": false,
            "meta": "{}",
        }),
    );
    assert_eq!(created.status, 201);
    let id = serde_json::from_slice::<Value>(&created.body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let card = post_item(&cfg, "Linked card", "body");
    let item_id = card["id"].as_str().unwrap().to_string();
    let linked = post(
        &cfg,
        &format!("/v1/calendar/{id}/link"),
        json!({ "item_id": item_id }),
    );
    assert_eq!(linked.status, 200);

    let list = api(&cfg, "GET", "/v1/calendar?from=2026-12-01&to=2026-12-31", None);
    assert_eq!(list.status, 200);
    let entries: Value = serde_json::from_slice(&list.body).unwrap();
    assert_eq!(entries.as_array().unwrap().len(), 1);
    assert_eq!(entries[0]["title"], "Dentist");
    assert_eq!(entries[0]["links"][0]["title"], "Linked card");

    let done = post(&cfg, &format!("/v1/calendar/{id}/done"), json!({ "done": true }));
    assert_eq!(done.status, 200);
    let shown = api(&cfg, "GET", &format!("/v1/calendar/{id}"), None);
    let entry: Value = serde_json::from_slice(&shown.body).unwrap();
    assert_eq!(entry["done"], true);

    let deleted = api(&cfg, "DELETE", &format!("/v1/calendar/{id}"), None);
    assert_eq!(deleted.status, 200);
    let after = api(&cfg, "GET", "/v1/calendar?from=2026-12-01&to=2026-12-31", None);
    let entries: Value = serde_json::from_slice(&after.body).unwrap();
    assert_eq!(entries.as_array().unwrap().len(), 0);
    drop(running);
}

/// `netstat` local addresses look like `127.0.0.1.7431`.
#[cfg(target_os = "macos")]
fn loopback_only(port: u16) -> bool {
    let output = std::process::Command::new("/usr/sbin/netstat")
        .args(["-an", "-p", "tcp"])
        .output()
        .expect("netstat");
    let text = String::from_utf8_lossy(&output.stdout);
    let port = port.to_string();
    let mut found = false;
    for line in text.lines() {
        if !line.contains("LISTEN") {
            continue;
        }
        let Some(local) = line.split_whitespace().nth(3) else {
            continue;
        };
        let Some((ip, listed)) = local.rsplit_once('.') else {
            continue;
        };
        if listed == port {
            found = true;
            if ip != "127.0.0.1" {
                return false;
            }
        }
    }
    found
}

#[test]
fn tcp_wire_auth_handshake_and_admin_rejection() {
    let root = scratch_dir();
    let _rm = Rm(root.clone());
    let cfg = crate::config::isolated(&root, free_port());
    let mut cfg = cfg;
    cfg.remote.enabled = true;
    let wire_port = free_port();
    cfg.remote.wire_bind = Some(format!("127.0.0.1:{wire_port}"));
    cfg.remote.token = Some("test-token-0123456789".into());
    let running = Running::start(cfg.clone()).unwrap();
    let mut stream = TcpStream::connect(("127.0.0.1", wire_port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    keel_wire::write_message(
        &mut stream,
        keel_wire::TAG_AUTH,
        7,
        &keel_wire::AuthRequest {
            token: "test-token-0123456789".into(),
            client: "keel-test/0.1".into(),
        },
    )
    .unwrap();
    let (header, ok): (keel_wire::Header, keel_wire::AuthOk) =
        keel_wire::read_message(&mut stream, None).unwrap();
    assert_eq!(header.tag, keel_wire::TAG_AUTH_OK);
    assert_eq!(header.corr, 7);
    assert_eq!(ok.wire_version, keel_wire::VERSION);
    assert_eq!(ok.profile, "default");
    keel_wire::write_message(&mut stream, keel_wire::TAG_REQUEST, 8, &keel_wire::Request::Ping)
        .unwrap();
    let (_, pong): (keel_wire::Header, keel_wire::Response) =
        keel_wire::read_message(&mut stream, None).unwrap();
    assert_eq!(pong, keel_wire::Response::Pong);
    keel_wire::write_message(&mut stream, keel_wire::TAG_ADMIN, 9, &keel_wire::AdminRequest::Status)
        .unwrap();
    let (_, err): (keel_wire::Header, keel_wire::ProtoError) =
        keel_wire::read_message(&mut stream, None).unwrap();
    assert_eq!(err, keel_wire::ProtoError::UnknownTag(keel_wire::TAG_ADMIN));
    drop(stream);
    drop(running);
}

#[test]
fn tcp_wire_rejects_bad_token_old_version_and_oversize_auth() {
    let root = scratch_dir();
    let _rm = Rm(root.clone());
    let mut cfg = crate::config::isolated(&root, free_port());
    cfg.remote.enabled = true;
    let wire_port = free_port();
    cfg.remote.wire_bind = Some(format!("127.0.0.1:{wire_port}"));
    cfg.remote.token = Some("test-token-0123456789".into());
    let running = Running::start(cfg.clone()).unwrap();
    // Bad token.
    let mut stream = TcpStream::connect(("127.0.0.1", wire_port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    keel_wire::write_message(
        &mut stream,
        keel_wire::TAG_AUTH,
        1,
        &keel_wire::AuthRequest {
            token: "wrong".into(),
            client: "test".into(),
        },
    )
    .unwrap();
    let (_, err): (keel_wire::Header, keel_wire::ProtoError) =
        keel_wire::read_message(&mut stream, None).unwrap();
    assert_eq!(err, keel_wire::ProtoError::Unauthorized);
    drop(stream);
    // Wrong version.
    let mut stream = TcpStream::connect(("127.0.0.1", wire_port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut header = [0u8; keel_wire::HEADER_LEN];
    header[0..4].copy_from_slice(keel_wire::MAGIC);
    header[4] = keel_wire::VERSION + 1;
    header[5] = keel_wire::TAG_AUTH;
    stream.write_all(&header).unwrap();
    let (_, err): (keel_wire::Header, keel_wire::ProtoError) =
        keel_wire::read_message(&mut stream, None).unwrap();
    assert!(matches!(err, keel_wire::ProtoError::UnknownVersion(v) if v == keel_wire::VERSION + 1));
    drop(stream);
    // Oversize pre-auth payload.
    let mut stream = TcpStream::connect(("127.0.0.1", wire_port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut header = [0u8; keel_wire::HEADER_LEN];
    header[0..4].copy_from_slice(keel_wire::MAGIC);
    header[4] = keel_wire::VERSION;
    header[5] = keel_wire::TAG_AUTH;
    header[12..16].copy_from_slice(&((keel_wire::AUTH_FRAME_MAX as u32) + 1).to_le_bytes());
    stream.write_all(&header).unwrap();
    let (_, err): (keel_wire::Header, keel_wire::ProtoError) =
        keel_wire::read_message(&mut stream, None).unwrap();
    assert_eq!(
        err,
        keel_wire::ProtoError::TooLarge((keel_wire::AUTH_FRAME_MAX as u32) + 1)
    );
    drop(stream);
    drop(running);
}

#[test]
fn ota_endpoints_require_bearer_stream_apk_and_cache_metadata() {
    let root = scratch_dir();
    let _rm = Rm(root.clone());
    let mut cfg = crate::config::isolated(&root, free_port());
    cfg.remote.enabled = true;
    let wire_port = free_port();
    cfg.remote.wire_bind = Some(format!("127.0.0.1:{wire_port}"));
    let token = "test-token-0123456789";
    cfg.remote.token = Some(token.into());
    let apk = root.join("app-release.apk");
    fs::write(&apk, b"first-apk-bytes").unwrap();
    fs::write(
        root.join("output-metadata.json"),
        r#"{"elements":[{"versionCode":7,"versionName":"0.7.0","outputFile":"app-release.apk"}]}"#,
    )
    .unwrap();
    cfg.remote.apk = Some(apk.clone());
    let running = Running::start(cfg.clone()).unwrap();
    let no_auth = tcp(&cfg, "GET", "/v1/app/latest", None);
    assert_eq!(no_auth.status, 401);
    let bad_auth = tcp_with(
        &cfg,
        "GET",
        "/v1/app/latest",
        None,
        &[("Authorization", "Bearer wrong")],
    );
    assert_eq!(bad_auth.status, 401);
    let auth = format!("Bearer {token}");
    let latest = tcp_with(
        &cfg,
        "GET",
        "/v1/app/latest",
        None,
        &[("Authorization", auth.as_str())],
    );
    assert_eq!(latest.status, 200);
    let body: Value = serde_json::from_slice(&latest.body).unwrap();
    assert_eq!(body["available"], true);
    assert_eq!(body["versionCode"], 7);
    assert_eq!(body["versionName"], "0.7.0");
    assert_eq!(body["size"], 15);
    let expected_sha = crate::remote::sha256_file(&apk).unwrap();
    assert_eq!(body["sha256"], expected_sha);
    let download = tcp_with(
        &cfg,
        "GET",
        "/v1/app/apk",
        None,
        &[("Authorization", auth.as_str())],
    );
    assert_eq!(download.status, 200);
    assert_eq!(download.body, b"first-apk-bytes");
    // Rewrite with a newer file; cache must invalidate by mtime/size.
    fs::write(&apk, b"second-apk-is-longer").unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let latest2 = tcp_with(
        &cfg,
        "GET",
        "/v1/app/latest",
        None,
        &[("Authorization", auth.as_str())],
    );
    let body2: Value = serde_json::from_slice(&latest2.body).unwrap();
    assert_eq!(body2["size"], 20);
    assert_ne!(body2["sha256"], expected_sha);
    drop(running);
}

#[test]
fn remote_token_is_created_private_and_pairing_payload_has_expected_shape() {
    let root = scratch_dir();
    let _rm = Rm(root.clone());
    let mut cfg = crate::config::isolated(&root, free_port());
    cfg.remote.enabled = true;
    cfg.remote.host_name = Some("desk".into());
    cfg.remote.pair_wire = Some("tls://desk.ts.net:7432".into());
    cfg.remote.pair_ota = Some("https://desk.ts.net:8445".into());
    let token = crate::remote::load_or_create_token(&cfg).unwrap();
    assert_eq!(token.len(), 64);
    let path = crate::remote::token_path(&cfg);
    let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(crate::remote::load_or_create_token(&cfg).unwrap(), token);
    let payload = crate::remote::pairing_json(&cfg, &token);
    assert_eq!(payload["keel"], 1);
    assert_eq!(payload["name"], "desk");
    assert_eq!(payload["wire"], "tls://desk.ts.net:7432");
    assert_eq!(payload["ota"], "https://desk.ts.net:8445");
    assert_eq!(payload["token"], token);
    assert_eq!(crate::remote::ct_eq(b"abc", b"abc"), true);
    assert_eq!(crate::remote::ct_eq(b"abc", b"abd"), false);
    let mut bad = cfg.clone();
    bad.remote.token = Some("short".into());
    assert!(crate::remote::load_or_create_token(&bad).is_err());
    bad.remote.token = Some("bad token with spaces".into());
    assert!(crate::remote::load_or_create_token(&bad).is_err());
}

#[test]
fn artifacts_put_versions_serve_range_headers_and_link_cleanup() {
    let root = scratch_dir();
    let _rm = Rm(root.clone());
    let mut cfg = crate::config::isolated(&root, free_port());
    cfg.artifacts.enabled = true;
    cfg.artifacts.bind = None;
    cfg.artifacts.public_base = Some("https://art.example".into());
    let running = Running::start(cfg.clone()).unwrap();

    // Seed an item so links can be exercised.
    let created = post_item(&cfg, "Artifact card", "body");
    let item_id = created["id"].as_str().unwrap().to_string();

    let src = root.join("page-src");
    fs::create_dir_all(src.join("assets")).unwrap();
    fs::write(
        src.join("index.html"),
        "<!doctype html><html><head><title>Demo Page</title></head><body><h1>one</h1></body></html>",
    )
    .unwrap();
    fs::write(src.join("style.css"), "body{color:red}").unwrap();
    fs::write(src.join("assets/data.txt"), "0123456789abcdef").unwrap();

    let put = |body: Value| -> Value {
        crate::cli::daemon_json(&cfg, "POST", "/v1/artifacts", Some(body.to_string().into_bytes()))
            .unwrap()
    };
    let first = put(json!({
        "slug": "demo-page",
        "source_path": src.to_string_lossy(),
        "sandbox": "interactive",
        "item_id": item_id,
    }));
    assert_eq!(first["slug"], "demo-page");
    assert_eq!(first["rev"], 1);
    assert_eq!(first["title"], "Demo Page");
    assert_eq!(first["entry"], "index.html");
    assert_eq!(first["sandbox"], "interactive");
    assert_eq!(first["url"], "https://art.example/artifacts/demo-page/");
    assert_eq!(first["item_ids"][0], item_id);
    assert_eq!(first["files"].as_array().unwrap().len(), 3);

    // Listing and API.
    let index = tcp(&cfg, "GET", "/artifacts/", None);
    assert_eq!(index.status, 200);
    let index_text = String::from_utf8_lossy(&index.body);
    assert!(index_text.contains("Demo Page"), "{index_text}");
    let api = tcp(&cfg, "GET", "/api/artifacts", None);
    assert_eq!(api.status, 200);
    let api_body: Value = serde_json::from_slice(&api.body).unwrap();
    assert_eq!(api_body["count"], 1);
    assert_eq!(api_body["artifacts"][0]["slug"], "demo-page");
    let linked = crate::cli::daemon_json(
        &cfg,
        "GET",
        &format!("/v1/artifacts?item_id={item_id}"),
        None,
    )
    .unwrap();
    assert_eq!(linked["count"], 1);

    // Redirect, entry page, CSP sandbox on document origin, and HEAD.
    let redirect = tcp(&cfg, "GET", "/artifacts/demo-page", None);
    assert_eq!(redirect.status, 303);
    assert_eq!(
        redirect.extra.iter().find(|(k, _)| k == "Location").map(|(_, v)| v.as_str()),
        Some("/artifacts/demo-page/")
    );
    let page = tcp(&cfg, "GET", "/artifacts/demo-page/", None);
    assert_eq!(page.status, 200);
    assert!(page.content_type.starts_with("text/html"));
    let csp = page.extra.iter().find(|(k, _)| k == "Content-Security-Policy").unwrap().1.clone();
    assert!(csp.contains("sandbox"), "{csp}");
    assert!(!csp.contains("allow-same-origin"), "{csp}");
    assert!(String::from_utf8_lossy(&page.body).contains("<h1>one</h1>"));
    let (head_status, head_headers) = raw_head(&cfg, "/artifacts/demo-page/");
    assert_eq!(head_status, 200);
    assert!(head_headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("Cache-Control")));
    assert!(head_headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("Content-Length") && v == &page.body.len().to_string()));
    let css = tcp(&cfg, "GET", "/artifacts/demo-page/style.css", None);
    assert_eq!(css.status, 200);
    assert!(css.content_type.starts_with("text/css"));
    let bad_path = tcp(&cfg, "GET", "/artifacts/demo-page/../secret", None);
    assert_eq!(bad_path.status, 404);

    // Range + immutable revision caching.
    let range = tcp_with(
        &cfg,
        "GET",
        "/artifacts/demo-page/assets/data.txt",
        None,
        &[("Range", "bytes=4-7")],
    );
    assert_eq!(range.status, 206);
    assert_eq!(range.body, b"4567");
    assert_eq!(
        range.extra.iter().find(|(k, _)| k == "Content-Range").map(|(_, v)| v.as_str()),
        Some("bytes 4-7/16")
    );
    let bad_range = tcp_with(&cfg, "GET", "/artifacts/demo-page/assets/data.txt", None, &[("Range", "bytes=999-1000")]);
    assert_eq!(bad_range.status, 416);

    // Second revision keeps the old one pinned, and omitting sandbox preserves it.
    fs::write(
        src.join("index.html"),
        "<!doctype html><html><head><title>Demo Page</title></head><body><h1>two</h1></body></html>",
    )
    .unwrap();
    let second = put(json!({ "slug": "demo-page", "source_path": src.to_string_lossy() }));
    assert_eq!(second["rev"], 2);
    assert_eq!(second["sandbox"], "interactive");
    let current = tcp(&cfg, "GET", "/artifacts/demo-page/", None);
    assert!(String::from_utf8_lossy(&current.body).contains("<h1>two</h1>"));
    let old = tcp(&cfg, "GET", "/artifacts/demo-page/v/1/", None);
    assert_eq!(old.status, 200);
    assert!(String::from_utf8_lossy(&old.body).contains("<h1>one</h1>"));
    let cache = old.extra.iter().find(|(k, _)| k == "Cache-Control").unwrap().1.clone();
    assert!(cache.contains("immutable"), "{cache}");

    // Directory listing for a bundle without index.html, and /id alias.
    let files = root.join("files-src");
    fs::create_dir_all(files.join("sub")).unwrap();
    fs::write(files.join("a.txt"), "a").unwrap();
    fs::write(files.join("sub/b.md"), "# b").unwrap();
    let no_index = put(json!({ "slug": "plain-files", "source_path": files.to_string_lossy(), "sandbox": "strict" }));
    assert_eq!(no_index["entry"], "");
    let list = tcp(&cfg, "GET", "/artifacts/plain-files/", None);
    assert_eq!(list.status, 200);
    assert!(String::from_utf8_lossy(&list.body).contains("sub/"));
    let id_url = format!("/artifacts/id/{}/a.txt", no_index["id"].as_str().unwrap());
    let by_id = tcp(&cfg, "GET", &id_url, None);
    assert_eq!(by_id.status, 200);
    assert_eq!(by_id.body, b"a");

    // Link/unlink.
    let unlink = crate::cli::daemon_json(
        &cfg,
        "POST",
        "/v1/artifacts/demo-page/unlink",
        Some(json!({"item_id": item_id}).to_string().into_bytes()),
    )
    .unwrap();
    assert!(unlink["item_ids"].as_array().unwrap().is_empty());

    // Delete via CLI surface and confirm disk removal.
    let deleted = crate::cli::daemon_json(&cfg, "DELETE", "/v1/artifacts/plain-files", None).unwrap();
    assert_eq!(deleted["slug"], "plain-files");
    let gone = tcp(&cfg, "GET", "/artifacts/plain-files/", None);
    assert_eq!(gone.status, 404);
    assert!(!crate::artifacts::root(&cfg).join(no_index["id"].as_str().unwrap()).exists());
    drop(running);
}

#[test]
fn artifacts_dedicated_listener_is_isolated_and_read_only() {
    let root = scratch_dir();
    let _rm = Rm(root.clone());
    let mut cfg = crate::config::isolated(&root, free_port());
    let art_port = free_port();
    cfg.artifacts.enabled = true;
    cfg.artifacts.bind = Some(format!("127.0.0.1:{art_port}"));
    let running = Running::start(cfg.clone()).unwrap();
    let put = crate::cli::daemon_json(
        &cfg,
        "POST",
        "/v1/artifacts",
        Some(json!({
            "slug": "iso",
            "sandbox": "interactive",
            "filename": "index.html",
            "content": "<h1>isolated</h1>"
        }).to_string().into_bytes()),
    )
    .unwrap();
    assert_eq!(put["rev"], 1);
    let exchange = |method: &str, path: &str, body: Option<&[u8]>| -> http::Response {
        let mut stream = TcpStream::connect(("127.0.0.1", art_port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        http::exchange(&mut stream, method, path, body).unwrap()
    };
    let page = exchange("GET", "/artifacts/iso/", None);
    assert_eq!(page.status, 200);
    assert!(String::from_utf8_lossy(&page.body).contains("isolated"));
    let csp = page.extra.iter().find(|(k, _)| k == "Content-Security-Policy").unwrap().1.clone();
    assert!(!csp.contains("sandbox"), "dedicated interactive origin is isolated: {csp}");
    assert_eq!(exchange("GET", "/board", None).status, 404);
    assert_eq!(exchange("POST", "/board/inbox", Some(b"title=x")).status, 405);
    assert_eq!(exchange("GET", "/health", None).status, 200);
    assert_eq!(exchange("GET", "/api/artifacts", None).status, 200);
    drop(running);
    // After shutdown the port is released.
    assert!(TcpStream::connect(("127.0.0.1", art_port)).is_err());
}

#[test]
fn artifact_validation_rejects_bad_inputs() {
    assert!(crate::artifacts::valid_slug("good-slug-2"));
    assert!(!crate::artifacts::valid_slug("Bad"));
    assert!(!crate::artifacts::valid_slug("id"));
    assert!(!crate::artifacts::valid_slug("a--b"));
    assert!(crate::artifacts::validate_relpath("a/b.txt").is_ok());
    for bad in ["../x", "/abs", "a//b", "a/./b", "a\\b", ""] {
        assert!(crate::artifacts::validate_relpath(bad).is_err(), "{bad}");
    }

    let root = scratch_dir();
    let _rm = Rm(root.clone());
    let mut cfg = crate::config::isolated(&root, free_port());
    cfg.artifacts.enabled = true;
    cfg.artifacts.bind = None;
    let running = Running::start(cfg.clone()).unwrap();
    let put = |body: Value| {
        crate::cli::daemon_json(&cfg, "POST", "/v1/artifacts", Some(body.to_string().into_bytes()))
    };
    assert!(put(json!({"slug":"Bad Slug","source_path":root.join("nope").to_string_lossy()})).is_err());
    // A symlink inside the source is refused.
    let dir = root.join("symsrc");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("ok.txt"), "ok").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", dir.join("leak")).unwrap();
    let err = put(json!({"slug":"sym-src","source_path":dir.to_string_lossy()})).unwrap_err();
    assert!(err.to_string().contains("symlink"), "{err}");
    // Path traversal and oversized inline content are rejected.
    let err = put(json!({"slug":"trav","filename":"../x","content":"x"})).unwrap_err();
    assert!(err.to_string().contains("bad segment") || err.to_string().contains("relative"), "{err}");
    let err = put(json!({"slug":"big","filename":"x.txt","content":"x".repeat(26*1024*1024)})).unwrap_err();
    assert!(err.to_string().contains("409") || err.to_string().contains("too large") || err.to_string().contains("413"), "{err}");
    drop(running);
}

#[test]
fn wire_v8_firmware_manifest_chunks_set_project_and_downloader() {
    let root = scratch_dir();
    let _rm = Rm(root.clone());
    let mut cfg = crate::config::isolated(&root, free_port());
    let app_path = root.join("app.bin");
    let app_bytes: Vec<u8> = (0..150_000u32).map(|i| (i % 251) as u8).collect();
    fs::write(&app_path, &app_bytes).unwrap();
    let sdk = root.join("sdk");
    fs::create_dir_all(sdk.join("bin")).unwrap();
    fs::write(sdk.join("bin/boot_v1.7.bin"), b"boot").unwrap();
    fs::write(sdk.join("esp_init_data_default_v08.bin"), b"init").unwrap();
    fs::write(sdk.join("blank.bin"), b"blank").unwrap();
    cfg.firmware.targets.insert(
        "esp".into(),
        crate::config::FirmwareTarget {
            profile: "esp8266".into(),
            app: app_path.clone(),
            sdk_dir: Some(sdk.clone()),
            default_layout: "app".into(),
        },
    );
    cfg.firmware.default_target = Some("esp".into());
    cfg.firmware.targets.insert(
        "nosdk".into(),
        crate::config::FirmwareTarget {
            profile: "esp8266".into(),
            app: app_path.clone(),
            sdk_dir: None,
            default_layout: "full".into(),
        },
    );
    let running = Running::start(cfg.clone()).unwrap();
    let mut client = crate::wire_client::WireClient::connect_unix(&cfg.socket_path).unwrap();
    let manifest = match client
        .call(
            &keel_wire::Request::FirmwareManifest { target: None, layout: None },
            Duration::from_secs(5),
        )
        .unwrap()
    {
        keel_wire::Response::FirmwareManifest(snap) => snap,
        other => panic!("unexpected {other:?}"),
    };
    assert!(manifest.available, "{:?}", manifest.error);
    assert_eq!(manifest.target, "esp");
    assert_eq!(manifest.layout, "app");
    assert_eq!(manifest.available_targets, vec!["esp", "nosdk"]);
    assert_eq!(manifest.images.len(), 1);
    assert_eq!(manifest.images[0].id, "app");
    assert_eq!(manifest.images[0].offset, 0x1000);
    assert_eq!(manifest.images[0].size, app_bytes.len() as u64);

    let full = match client
        .call(
            &keel_wire::Request::FirmwareManifest {
                target: Some("esp".into()),
                layout: Some("full".into()),
            },
            Duration::from_secs(5),
        )
        .unwrap()
    {
        keel_wire::Response::FirmwareManifest(snap) => snap,
        other => panic!("unexpected {other:?}"),
    };
    assert!(full.available, "{:?}", full.error);
    let ids: Vec<&str> = full.images.iter().map(|image| image.id.as_str()).collect();
    assert_eq!(ids, vec!["boot", "app", "init-data", "blank-3fe000", "blank-3ff000"]);
    assert!(full.protected_ranges.iter().any(|range| range.label == "config store"));

    let first = match client
        .call(
            &keel_wire::Request::FirmwareImage {
                target: "esp".into(),
                id: "app".into(),
                offset: 0,
                max_len: 100_000,
            },
            Duration::from_secs(5),
        )
        .unwrap()
    {
        keel_wire::Response::FirmwareChunk(chunk) => chunk,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(first.offset, 0);
    assert_eq!(first.data.len(), 100_000);
    assert!(!first.eof);
    let second = match client
        .call(
            &keel_wire::Request::FirmwareImage {
                target: "esp".into(),
                id: "app".into(),
                offset: 100_000,
                max_len: keel_wire::FIRMWARE_CHUNK_MAX,
            },
            Duration::from_secs(5),
        )
        .unwrap()
    {
        keel_wire::Response::FirmwareChunk(chunk) => chunk,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(second.offset, 100_000);
    assert!(second.eof);
    let mut joined = first.data.clone();
    joined.extend_from_slice(&second.data);
    assert_eq!(joined, app_bytes);

    let nosdk = match client
        .call(
            &keel_wire::Request::FirmwareManifest {
                target: Some("nosdk".into()),
                layout: Some("full".into()),
            },
            Duration::from_secs(5),
        )
        .unwrap()
    {
        keel_wire::Response::FirmwareManifest(snap) => snap,
        other => panic!("unexpected {other:?}"),
    };
    assert!(!nosdk.available);
    assert!(nosdk.error.unwrap_or_default().contains("sdk_dir"));

    // Downloader streams chunks into a temp dir and verifies SHA-256.
    let temp = root.join("download");
    fs::create_dir_all(&temp).unwrap();
    let mut fetch = crate::flash::FirmwareWire::new(cfg.clone(), None, None, true);
    let fetched = fetch.manifest(Some("esp".into()), Some("app".into())).unwrap();
    let info = fetched.images.first().unwrap().clone();
    let path = fetch
        .download_image("esp", &info, &temp, &mut |_done, _total| {})
        .unwrap();
    assert_eq!(fs::read(&path).unwrap(), app_bytes);

    // Wire v8 admin parity: SetProject returns Done and updates the card.
    let created = post_item(&cfg, "wire v8 project", "body");
    let item_id = created["id"].as_str().unwrap().to_string();
    let done = client
        .call(
            &keel_wire::Request::SetProject {
                id: item_id.clone(),
                project: Some("pilot".into()),
            },
            Duration::from_secs(5),
        )
        .unwrap();
    assert!(matches!(done, keel_wire::Response::Done { .. }), "{done:?}");
    let item = api(&cfg, "GET", &format!("/v1/items/{item_id}"), None);
    let item: Value = serde_json::from_slice(&item.body).unwrap();
    assert_eq!(item["project"], "pilot");
    drop(running);
}

#[test]
fn remote_tcp_wire_auth_accepts_token_and_rejects_bad_token() {
    let root = scratch_dir();
    let _rm = Rm(root.clone());
    let mut cfg = crate::config::isolated(&root, free_port());
    cfg.remote.enabled = true;
    let wire_port = free_port();
    cfg.remote.wire_bind = Some(format!("127.0.0.1:{wire_port}"));
    cfg.remote.token = Some("test-token-0123456789".into());
    let running = Running::start(cfg.clone()).unwrap();
    let mut client = crate::wire_client::WireClient::connect_remote(
        &format!("tcp://127.0.0.1:{wire_port}"),
        "test-token-0123456789",
        "keel-test",
    )
    .unwrap();
    assert!(matches!(client.call(&keel_wire::Request::Ping, Duration::from_secs(3)).unwrap(), keel_wire::Response::Pong));
    let err = crate::wire_client::WireClient::connect_remote(
        &format!("tcp://127.0.0.1:{wire_port}"),
        "wrong-token-0123456789",
        "keel-test",
    )
    .unwrap_err();
    assert!(err.to_string().contains("unauthorized"), "{err}");
    drop(running);
}
