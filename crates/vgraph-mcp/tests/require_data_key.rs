//! 저장 암호화(고객별 데이터 키)와 `serve --require-data-key` 시험.
//!
//! 모킹 없음: 실제 엔진·임시 폴더(라이브러리 층)와 실제 실행 파일·임시 포트(HTTP 층)를 쓰고, 디스크 바이트를
//! 직접 읽어 평문이 남는지 본다. 암호화가 필요한 시험은 `sqlcipher` 기능을 켠 빌드에서만 의미가 있어
//! `need_cipher!()`로 시작한다(꺼진 빌드에서는 건너뛰고 그 사실을 출력한다). 꺼진 빌드에서는 반대 성질 —
//! 키를 받으면 평문으로 저장하지 않고 거부 — 을 보는 시험이 대신 돈다. 두 빌드를 모두 돌려야 한다:
//!   기능 켬: `cargo test -p vgraph-mcp -p vgraph-store --features vgraph-store/sqlcipher`
//!   기능 끔: `cargo test -p vgraph-mcp -p vgraph-store`
//!
//! 시험 이름 접두사: `lib_` = 라이브러리 층(`McpServer`·`Engine`), `http_` = 실제 실행 파일.

use serde_json::{json, Value as J};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;
use vgraph_core::{Props, SystemClock, SystemIdGen};
use vgraph_engine::engine::{DataKey, TenantContext, ENCRYPTION_AVAILABLE};
use vgraph_engine::{Engine, EngineOptions, FsProvider};
use vgraph_mcp::{Identity, McpConfig, McpServer, PathPolicy};

/// 디스크·응답·로그 어디에도 나오면 안 되는 고유 문자열(그래프 내용 대역).
const SECRET: &str = "VH2-SECRET-NOTE-5d2e81";
const SQLITE_HEADER: &[u8] = b"SQLite format 3\0";
/// 키 검증값의 도메인 분리 접두사(설계 고정값 — 구현이 이 값으로 SHA-256 한다).
const CHECK_DOMAIN: &[u8] = b"vgraph-data-key-check/v1";

macro_rules! need_cipher {
    () => {
        if !ENCRYPTION_AVAILABLE {
            eprintln!("건너뜀: sqlcipher 기능이 꺼진 빌드");
            return;
        }
    };
}

// ---------------------------------------------------------------- 키 재료

fn dk(fill: u8) -> DataKey {
    DataKey::from_bytes([fill; 32])
}

/// 표준 base64(패딩 포함). 시험이 별도 의존성 없이 키 헤더 값을 만들기 위한 것이다.
fn b64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |a, (i, b)| a | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn hexs(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn fingerprint(fill: u8) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(CHECK_DOMAIN);
    h.update([fill; 32]);
    h.finalize().to_vec()
}

/// 이 키를 알아볼 수 있는 모든 모양: 원시·16진·base64, 그리고 키 검증값의 같은 세 모양.
fn secrets_of(fill: u8) -> Vec<(String, Vec<u8>)> {
    let key = [fill; 32];
    let fp = fingerprint(fill);
    vec![
        (format!("키 원시 {fill:#x}"), key.to_vec()),
        (format!("키 hex {fill:#x}"), hexs(&key).into_bytes()),
        (format!("키 b64 {fill:#x}"), b64(&key).into_bytes()),
        (format!("검증값 원시 {fill:#x}"), fp.clone()),
        (format!("검증값 hex {fill:#x}"), hexs(&fp).into_bytes()),
        (format!("검증값 b64 {fill:#x}"), b64(&fp).into_bytes()),
    ]
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

// ---------------------------------------------------------------- 디스크 검사

fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(base, &p, out);
        } else if let Ok(bytes) = std::fs::read(&p) {
            let rel = p
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, bytes));
        }
    }
}

/// 데이터 폴더 전체(하위 폴더 포함)의 (상대 경로, 바이트).
fn disk(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut v = Vec::new();
    walk(root, root, &mut v);
    v.sort();
    v
}

fn names(root: &Path) -> Vec<String> {
    disk(root).into_iter().map(|(n, _)| n).collect()
}

fn graph_dbs(root: &Path) -> Vec<(String, Vec<u8>)> {
    disk(root)
        .into_iter()
        .filter(|(n, _)| n.ends_with(".db"))
        .collect()
}

/// 평문이 남지 않았는지: `-shm`(WAL 색인 — 내용이 아니라 쪽 번호·체크섬)과 이름 목록(`registry.*`)만 내용 검사에서
/// 빠지고, 키·검증값은 예외 없이 모든 파일에서 찾는다.
fn assert_no_plaintext(root: &Path, secrets: &[(String, Vec<u8>)], when: &str) {
    for (name, bytes) in disk(root) {
        for (what, needle) in secrets {
            assert!(
                !contains(&bytes, needle),
                "[{when}] {name}에 {what}이(가) 있음"
            );
        }
        let exempt = name.ends_with("-shm") || name.starts_with("registry.");
        if exempt {
            continue;
        }
        assert!(
            !contains(&bytes, SECRET.as_bytes()),
            "[{when}] {name}에 평문 내용({SECRET})이 있음"
        );
        if name.ends_with(".db") {
            assert!(
                !bytes.starts_with(SQLITE_HEADER),
                "[{when}] {name}이 평문 SQLite 형식"
            );
        }
        // 어느 파일이든 스키마 글자가 읽히면 암호화되지 않은 SQLite 쪽이 섞인 것이다.
        for schema_text in [&b"CREATE TABLE"[..], &b"embeddings"[..], &b"link_nodes"[..]] {
            assert!(
                !contains(&bytes, schema_text),
                "[{when}] {name}에 스키마 글자 {:?}가 있음",
                String::from_utf8_lossy(schema_text)
            );
        }
    }
}

// ---------------------------------------------------------------- 라이브러리 층 도우미

fn config(root: &Path) -> McpConfig {
    McpConfig {
        root: root.to_path_buf(),
        user: "local".into(),
        embedder: Some("toy".into()),
        embed: Default::default(),
    }
}

fn who(user: &str, key: Option<u8>) -> Identity {
    let id = Identity::new(user, None).expect("신원");
    match key {
        Some(fill) => id.with_data_key(dk(fill)),
        None => id,
    }
}

fn server(root: &Path, tenant: bool, require: bool) -> McpServer {
    let mut s = McpServer::new(config(root)).unwrap();
    if tenant {
        s = s.with_multi_tenant();
    }
    if require {
        s = s.with_require_data_key();
    }
    s
}

fn raw(srv: &McpServer, id: &Identity, name: &str, args: &J) -> (bool, String) {
    let resp = srv
        .handle_message_as(
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": name, "arguments": args } }),
            id,
        )
        .expect("response");
    let r = &resp["result"];
    let text = r["content"][0]["text"].as_str().unwrap_or("").to_string();
    (r["isError"].as_bool().unwrap_or(false), text)
}

fn call(srv: &McpServer, id: &Identity, name: &str, args: J) -> J {
    let (is_err, text) = raw(srv, id, name, &args);
    assert!(!is_err, "도구 오류({name}) {args}: {text}");
    serde_json::from_str(&text).unwrap_or(J::String(text))
}

fn node(slug: &str, props: J) -> J {
    json!({ "op": "add_node", "labels": ["Item"], "slug": slug, "props": props })
}

/// 그래프의 지금 머리 커밋(읽기 응답의 epoch). `vgraph_log`의 순서는 같은 초에 만든 커밋끼리 정해져 있지 않아 쓰지 않는다.
fn head_epoch(srv: &McpServer, id: &Identity, g: &str) -> String {
    call(srv, id, "vgraph_find", json!({ "graph": g, "limit": 1 }))["epoch"]
        .as_str()
        .expect("epoch")
        .to_string()
}

/// 모드별 (사용자, 그래프 이름): 공용A는 이름 공간 `t-{사용자}`, 조직 하나 전용(공용B)은 아무 이름.
fn mode(tenant: bool) -> (&'static str, &'static str) {
    if tenant {
        ("alice", "t-alice/mine")
    } else {
        ("owner", "acme/mine")
    }
}

/// 그래프를 만들고 SECRET을 담은 노드 하나를 커밋한다.
fn seed(srv: &McpServer, id: &Identity, g: &str) {
    call(srv, id, "vgraph_create", json!({ "name": g }));
    call(
        srv,
        id,
        "vgraph_edit",
        json!({ "graph": g, "ops": [node("n", json!({ "title": SECRET }))] }),
    );
    call(
        srv,
        id,
        "vgraph_commit",
        json!({ "graph": g, "message": "seed" }),
    );
}

/// 도구 20개를 그래프 `g`에 거는 호출 한 벌(유사 검색은 같은 도구의 다른 모드라 하나 더). 이름 → 인자.
fn twenty(g: &str) -> Vec<(&'static str, J)> {
    let doc = json!({ "format": "vgraph-json/1", "nodes": [], "edges": [] });
    vec![
        ("vgraph_list", json!({})),
        ("vgraph_create", json!({ "name": g })),
        ("vgraph_show", json!({ "addr": g })),
        (
            "vgraph_search",
            json!({ "graph": g, "mode": "prop", "key": "title", "value": "x" }),
        ),
        (
            "vgraph_search",
            json!({ "graph": g, "mode": "similar", "query": "note" }),
        ),
        (
            "vgraph_neighbors",
            json!({ "addr": format!("{g}#n"), "depth": 1 }),
        ),
        ("vgraph_find", json!({ "graph": g, "limit": 1 })),
        ("vgraph_scan", json!({ "graph": g, "kind": "nodes" })),
        ("vgraph_export", json!({ "graph": g })),
        ("vgraph_import", json!({ "graph": g, "document": doc })),
        (
            "vgraph_edit",
            json!({ "graph": g, "ops": [node("x", json!({ "v": 1 }))] }),
        ),
        ("vgraph_pending", json!({ "graph": g })),
        ("vgraph_commit", json!({ "graph": g, "message": "m" })),
        ("vgraph_discard", json!({ "graph": g })),
        ("vgraph_branch", json!({ "graph": g, "name": "dev" })),
        (
            "vgraph_merge",
            json!({ "graph": g, "src": "dev", "dst": "main" }),
        ),
        ("vgraph_log", json!({ "graph": g })),
        ("vgraph_diff", json!({ "from": g, "to": g })),
        ("vgraph_links", json!({ "graph": g, "action": "lockfile" })),
        ("vgraph_admin", json!({ "graph": g, "action": "gc_plan" })),
        ("vgraph_embed_pending", json!({ "graph": g })),
    ]
}

// ================================================================ 라이브러리 층 — 도구 20개

/// 키 없이·틀린 키로 도구 20개를 불렀을 때 거부되고 파일이 바뀌지 않는다 (같은 서버·재시작한 서버 모두).
fn tools_reject_missing_and_wrong_key(tenant: bool) {
    need_cipher!();
    let dir = TempDir::new().unwrap();
    let (user, g) = mode(tenant);
    let right = who(user, Some(0xa1));
    let head_of = |srv: &McpServer| head_epoch(srv, &right, g);
    // 같은 서버: 맞는 키로 열려 캐시된 그래프에도 다른 키·키 없음이 통하면 안 된다.
    let srv = server(dir.path(), tenant, true);
    seed(&srv, &right, g);
    let head = head_of(&srv);
    attempt_all(&srv, user, g, "같은 서버");
    assert_eq!(
        head_of(&srv),
        head,
        "같은 서버: 거부된 요청 뒤 머리가 달라졌다"
    );
    drop(srv); // 연결을 닫아 -wal·-shm을 정리한 상태를 기준으로 삼는다
    let names_before = names(dir.path());
    let dbs_before = graph_dbs(dir.path());
    // 재시작한 서버(캐시 없음) — 파일이 스스로 키를 요구해야 한다.
    let srv2 = server(dir.path(), tenant, true);
    attempt_all(&srv2, user, g, "재시작한 서버");
    drop(srv2);
    assert_eq!(
        names(dir.path()),
        names_before,
        "거부된 요청이 파일을 만들거나 지웠다"
    );
    assert_eq!(
        graph_dbs(dir.path()),
        dbs_before,
        "거부된 요청이 그래프 파일을 바꿨다"
    );
    let srv3 = server(dir.path(), tenant, true);
    assert_eq!(
        head_of(&srv3),
        head,
        "재시작 뒤 맞는 키로 본 머리가 달라졌다"
    );
}

fn attempt_all(srv: &McpServer, user: &str, g: &str, label: &str) {
    for (tool, args) in twenty(g) {
        let (err, text) = raw(srv, &who(user, None), tool, &args);
        assert!(
            err,
            "[{label}] {tool}: 키 없이 거부돼야 함 — 응답: {text}\n입력: {args}"
        );
        let (err, text) = raw(srv, &who(user, Some(0xb2)), tool, &args);
        if tool == "vgraph_list" {
            // 목록은 그래프를 열지 않는다 — 이름만 보이고 내용은 보이지 않는다.
            assert!(!err, "[{label}] vgraph_list(틀린 키): {text}");
            assert!(!text.contains(SECRET), "[{label}] 목록에 내용이 샘");
        } else {
            assert!(
                err,
                "[{label}] {tool}: 틀린 키로 거부돼야 함 — 응답: {text}\n입력: {args}"
            );
        }
        assert!(
            !text.contains(SECRET),
            "[{label}] {tool}: 응답에 평문 내용이 샘: {text}"
        );
    }
}

#[test]
#[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
fn lib_all_tools_reject_missing_or_wrong_key_multi_tenant() {
    tools_reject_missing_and_wrong_key(true);
}

#[test]
#[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
fn lib_all_tools_reject_missing_or_wrong_key_single_org() {
    tools_reject_missing_and_wrong_key(false);
}

/// 키가 없으면 그래프를 열기 전에 거부된다 — 빈 폴더에 어떤 파일도(그래프·레지스트리 포함) 생기지 않는다.
fn keyless_requests_leave_an_empty_root(tenant: bool) {
    let dir = TempDir::new().unwrap();
    let (user, g) = mode(tenant);
    let srv = server(dir.path(), tenant, true);
    for (tool, args) in twenty(g) {
        let (err, text) = raw(&srv, &who(user, None), tool, &args);
        assert!(err, "{tool}: 키 없이 거부돼야 함 — 응답: {text}");
    }
    assert_eq!(
        names(dir.path()),
        Vec::<String>::new(),
        "거부된 요청이 파일을 남겼다"
    );
}

#[test]
fn lib_keyless_requests_create_no_files_multi_tenant() {
    keyless_requests_leave_an_empty_root(true);
}

#[test]
fn lib_keyless_requests_create_no_files_single_org() {
    keyless_requests_leave_an_empty_root(false);
}

/// 소유자 검사가 키 검사보다 먼저다 — 남의 그래프에 내 키·틀린 키·키 없음으로 가도 "없는 그래프"와 같은 문구.
#[test]
#[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
fn lib_owner_check_comes_before_key_check_messages_are_identical() {
    need_cipher!();
    let dir = TempDir::new().unwrap();
    let srv = server(dir.path(), true, true);
    seed(&srv, &who("bob", Some(0xb0)), "t-bob/notes");
    for (label, key) in [
        ("내 키", Some(0xa0)),
        ("B의 키", Some(0xb0)),
        ("키 없음", None),
    ] {
        let alice = who("alice", key);
        for (tool, args) in twenty("t-bob/notes") {
            if tool == "vgraph_list" {
                continue;
            }
            let ghost_args: J =
                serde_json::from_str(&args.to_string().replace("notes", "ghost")).unwrap();
            let (e1, t1) = raw(&srv, &alice, tool, &args);
            let (e2, t2) = raw(&srv, &alice, tool, &ghost_args);
            assert!(
                e1 && e2,
                "[{label}] {tool}: 둘 다 거부돼야 함 — {t1} / {t2}"
            );
            assert_eq!(
                t1.replace("notes", "ghost"),
                t2,
                "[{label}] {tool}: 있는 그래프와 없는 그래프의 문구가 달라 존재가 샌다"
            );
        }
    }
}

/// 키·키 검증값은 응답 어디에도 나오지 않는다(맞는 키·틀린 키·키 없음 모두).
#[test]
#[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
fn lib_keys_and_check_values_never_appear_in_responses() {
    let dir = TempDir::new().unwrap();
    let srv = server(dir.path(), true, true);
    let mut secrets = secrets_of(0xab);
    secrets.extend(secrets_of(0xcd));
    let mut all = String::new();
    if ENCRYPTION_AVAILABLE {
        seed(&srv, &who("alice", Some(0xab)), "t-alice/mine");
        // 양성 대조: 맞는 키로 읽으면 실제 내용이 응답에 나온다 — 모든 호출이 거부돼서 비어 있는 것이 아님을 보인다.
        let shown = call(
            &srv,
            &who("alice", Some(0xab)),
            "vgraph_show",
            json!({ "addr": "t-alice/mine#n" }),
        );
        assert!(
            shown.to_string().contains(SECRET),
            "맞는 키의 읽기가 내용을 돌려주지 않음: {shown}"
        );
    }
    for key in [Some(0xab), Some(0xcd), None] {
        for (tool, args) in twenty("t-alice/mine") {
            let (_, text) = raw(&srv, &who("alice", key), tool, &args);
            all.push_str(&text);
        }
    }
    for (what, needle) in secrets {
        assert!(
            !contains(all.as_bytes(), &needle),
            "응답에 {what}이(가) 있음"
        );
    }
}

/// 열린 그래프 캐시가 있어도 다른 키는 열 수 없다 (같은 프로세스 · 이름 공간 제한이 없는 세션).
#[test]
#[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
fn lib_engine_cached_graph_rejects_other_key_and_no_key() {
    need_cipher!();
    let dir = TempDir::new().unwrap();
    let engine = |root: &Path| {
        Engine::open(
            Box::new(FsProvider::new(root).unwrap()),
            Arc::new(SystemIdGen),
            Arc::new(SystemClock),
            EngineOptions::default(),
        )
        .unwrap()
    };
    let eng = engine(dir.path());
    let sa = eng.session("u").with_data_key(dk(0xa1));
    let g = sa.create_graph("acme", "g").unwrap();
    let es = sa.edit(g, "main").unwrap();
    es.add_node(&["Item"], Some("n"), Props::new()).unwrap();
    sa.commit(&es, "seed").unwrap();
    assert!(sa.log(g, "main").is_ok());
    // 같은 엔진(캐시에 열린 그래프가 있음)
    assert!(
        eng.session("u")
            .with_data_key(dk(0xb2))
            .log(g, "main")
            .is_err(),
        "캐시된 그래프가 다른 키로 열림"
    );
    assert!(
        eng.session("u").log(g, "main").is_err(),
        "캐시된 그래프가 키 없이 열림"
    );
    assert!(
        eng.session("u")
            .with_data_key(dk(0xa1))
            .log(g, "main")
            .is_ok(),
        "실패한 시도가 맞는 키를 막음"
    );
    drop((sa, eng));
    // 재시작한 엔진
    let eng2 = engine(dir.path());
    assert!(eng2
        .session("u")
        .with_data_key(dk(0xb2))
        .log(g, "main")
        .is_err());
    assert!(eng2.session("u").log(g, "main").is_err());
    assert!(eng2
        .session("u")
        .with_data_key(dk(0xa1))
        .log(g, "main")
        .is_ok());
}

/// 사용자 A의 요청으로 사용자 B의 파일을 열 수 없다 — 이름 공간(VH1)과 키, 두 겹.
#[test]
#[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
fn lib_user_a_cannot_open_user_b_graph_even_by_name() {
    need_cipher!();
    let dir = TempDir::new().unwrap();
    let eng = Engine::open(
        Box::new(FsProvider::new(dir.path()).unwrap()),
        Arc::new(SystemIdGen),
        Arc::new(SystemClock),
        EngineOptions::default(),
    )
    .unwrap();
    let sb = eng.tenant_session(&TenantContext::new("bob").with_data_key(dk(0xb0)));
    let gb = sb.create_graph("t-bob", "g").unwrap();
    let es = sb.edit(gb, "main").unwrap();
    es.add_node(&["Item"], Some("n"), Props::new()).unwrap();
    sb.commit(&es, "b").unwrap();
    let sa = eng.tenant_session(&TenantContext::new("alice").with_data_key(dk(0xa0)));
    assert!(
        sa.log(gb, "main").is_err(),
        "A가 B의 그래프 ID로 이력을 읽음"
    );
    assert!(sa.create_graph("t-bob", "g").is_err());
    // 이름 공간 제한이 없는 세션이 A의 키로 와도(운영 실수 가정) 키가 막는다.
    assert!(eng
        .session("bob")
        .with_data_key(dk(0xa0))
        .log(gb, "main")
        .is_err());
}

/// 엔진 옵션 `require_data_key`: 키 없는 세션은 레지스트리·파일을 건드리기 전에 거부된다.
#[test]
fn lib_engine_require_data_key_refuses_keyless_sessions_before_touching_disk() {
    let dir = TempDir::new().unwrap();
    let eng = Engine::open(
        Box::new(FsProvider::new(dir.path()).unwrap()),
        Arc::new(SystemIdGen),
        Arc::new(SystemClock),
        EngineOptions {
            require_data_key: true,
            ..EngineOptions::default()
        },
    )
    .unwrap();
    assert!(
        eng.session("u").create_graph("acme", "g").is_err(),
        "키 없는 세션이 그래프를 만듦"
    );
    assert!(
        eng.tenant_session(&TenantContext::new("alice"))
            .create_graph("t-alice", "g")
            .is_err(),
        "키 없는 tenant 세션이 그래프를 만듦"
    );
    assert_eq!(
        names(dir.path()),
        Vec::<String>::new(),
        "거부했는데 파일·레지스트리가 남음"
    );
    assert!(
        !dir.path().join("registry.jsonl").exists(),
        "키 검사에서 거부된 생성이 registry.jsonl에 이름을 남김"
    );
    if ENCRYPTION_AVAILABLE {
        let s = eng.session("u").with_data_key(dk(0xa1));
        assert!(s.create_graph("acme", "g").is_ok());
    }
}

/// `Debug`는 어떤 타입에서도 키를 싣지 않는다.
#[test]
fn lib_debug_output_never_shows_keys() {
    let dir = TempDir::new().unwrap();
    let eng = Engine::open(
        Box::new(FsProvider::new(dir.path()).unwrap()),
        Arc::new(SystemIdGen),
        Arc::new(SystemClock),
        EngineOptions::default(),
    )
    .unwrap();
    let texts = [
        format!("{:?}", TenantContext::new("alice").with_data_key(dk(0xab))),
        format!("{:?}", who("alice", Some(0xab))),
        format!("{:?}", dk(0xab)),
        format!("{:?}", eng.session("alice").with_data_key(dk(0xab))),
        format!("{:?}", dk(0xab).check()),
    ];
    for t in &texts {
        for (what, needle) in secrets_of(0xab) {
            assert!(!contains(t.as_bytes(), &needle), "Debug에 {what}: {t}");
        }
        assert!(!t.contains("171"), "Debug에 키 바이트(십진수)가 있음: {t}"); // 0xab = 171
    }
    assert!(texts[0].contains("<redacted>") && texts[1].contains("<redacted>"));
    assert_eq!(who("alice", Some(0xab)), who("alice", Some(0xab)));
    assert_ne!(who("alice", Some(0xab)), who("alice", Some(0xcd)));
}

/// 두 모드: 플래그를 켜지 않아도 키를 준 요청은 암호화로 열고, 키 없는 요청은 이전처럼 평문으로 연다.
#[test]
fn lib_flag_off_keyless_stays_plain_and_keyed_is_encrypted() {
    let dir = TempDir::new().unwrap();
    let srv = server(dir.path(), true, false);
    let alice = who("alice", None);
    // (가) 키 없음: 이전 동작 그대로 — 평문 파일.
    seed(&srv, &alice, "t-alice/plain");
    let plain_on_disk = disk(dir.path())
        .iter()
        // 서버가 살아 있는 동안 쓴 내용은 `-wal`에 있을 수 있어 `.db`가 이름에 든 모든 파일을 본다.
        .any(|(n, b)| n.contains(".db") && contains(b, SECRET.as_bytes()));
    assert!(
        plain_on_disk,
        "키 없는 그래프는 이전처럼 평문이어야 한다(기존 데이터 호환)"
    );
    if !ENCRYPTION_AVAILABLE {
        // 꺼진 빌드: 키를 받으면 평문으로 저장하지 않고 거부하며 파일을 만들지 않는다.
        let before = names(dir.path());
        let registry_before = std::fs::read(dir.path().join("registry.jsonl")).unwrap();
        let (err, text) = raw(
            &srv,
            &who("alice", Some(0xa1)),
            "vgraph_create",
            &json!({ "name": "t-alice/enc" }),
        );
        assert!(
            err,
            "sqlcipher 없는 빌드가 키를 받고 평문으로 저장함: {text}"
        );
        assert_eq!(names(dir.path()), before);
        // 거부된 생성은 이름도 등록하지 않는다(등록 뒤에 거부하면 열 수 없는 이름이 레지스트리에 남는다).
        assert_eq!(
            std::fs::read(dir.path().join("registry.jsonl")).unwrap(),
            registry_before,
            "거부된 생성이 registry.jsonl을 바꿨다"
        );
        return;
    }
    // (나) 키 있음: 암호화.
    let keyed = who("alice", Some(0xa1));
    seed(&srv, &keyed, "t-alice/enc");
    assert_eq!(
        call(
            &srv,
            &keyed,
            "vgraph_find",
            json!({ "graph": "t-alice/enc", "limit": 5 })
        )["items"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    // (다) 서로 섞이지 않는다: 키 없이 암호화 그래프, 키로 평문 그래프.
    assert!(
        raw(
            &srv,
            &alice,
            "vgraph_log",
            &json!({ "graph": "t-alice/enc" })
        )
        .0
    );
    assert!(
        raw(
            &srv,
            &keyed,
            "vgraph_log",
            &json!({ "graph": "t-alice/plain" })
        )
        .0
    );
    // 평문 그래프 파일 하나, 암호화 그래프 파일 하나.
    let encrypted_dbs = disk(dir.path())
        .into_iter()
        .filter(|(n, b)| n.ends_with(".db") && !b.starts_with(SQLITE_HEADER))
        .count();
    assert_eq!(
        encrypted_dbs, 1,
        "암호화된 그래프 파일은 정확히 하나여야 한다"
    );
}

/// 서비스 전체 흐름 뒤 데이터 폴더 전체에 평문이 없다(`-shm`·`registry.*`는 이름 규칙대로 예외).
/// 벡터 색인(`<id>.vec.db`)과 그 `-wal`도 포함한다.
#[test]
#[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
fn lib_data_folder_has_no_plaintext_after_full_workflow() {
    need_cipher!();
    let dir = TempDir::new().unwrap();
    let (user, g) = ("alice", "t-alice/mine");
    let id = who(user, Some(0xab));
    let mut secrets = secrets_of(0xab);
    secrets.extend(secrets_of(0xcd));
    {
        let srv = server(dir.path(), true, true);
        seed(&srv, &id, g);
        call(
            &srv,
            &id,
            "vgraph_branch",
            json!({ "graph": g, "name": "dev" }),
        );
        call(
            &srv,
            &id,
            "vgraph_edit",
            json!({ "graph": "t-alice/mine@dev", "ops": [
                node("m", json!({ "title": format!("{SECRET} second") }))] }),
        );
        call(
            &srv,
            &id,
            "vgraph_commit",
            json!({ "graph": "t-alice/mine@dev", "message": format!("msg {SECRET}") }),
        );
        call(
            &srv,
            &id,
            "vgraph_merge",
            json!({ "graph": g, "src": "dev", "dst": "main" }),
        );
        call(&srv, &id, "vgraph_embed_pending", json!({ "graph": g }));
        let hits = call(
            &srv,
            &id,
            "vgraph_search",
            json!({ "graph": g, "mode": "similar", "query": "note", "k": 3 }),
        );
        assert!(
            hits["hits"].as_array().is_some_and(|h| !h.is_empty()),
            "유사 검색 결과가 비었다: {hits}"
        );
        call(&srv, &id, "vgraph_export", json!({ "graph": g }));
        // 서버(연결)가 살아 있는 동안 — 쓰기가 -wal에 있을 수 있는 때.
        assert!(
            names(dir.path()).iter().any(|n| n.ends_with(".vec.db")),
            "벡터 색인 파일이 없다(유사 검색 경로를 시험이 지나지 않음): {:?}",
            names(dir.path())
        );
        assert_no_plaintext(dir.path(), &secrets, "서버가 살아 있는 동안");
    }
    assert_no_plaintext(dir.path(), &secrets, "서버를 닫은 뒤");
}

/// 공용B의 키 건 그래프에서 gc_plan·validate가 실제로 동작한다 — 열지 못해 건너뛰거나 평문 경로로 우회하지 않는다.
#[test]
#[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
fn lib_gc_plan_and_validate_work_on_keyed_graphs_in_single_org_mode() {
    need_cipher!();
    let dir = TempDir::new().unwrap();
    let srv = server(dir.path(), false, true);
    let id = who("owner", Some(0xa1));
    seed(&srv, &id, "acme/g1");
    let c1 = head_epoch(&srv, &id, "acme/g1");
    // g2가 g1#n의 지금 버전(c1)을 핀으로 건다.
    call(&srv, &id, "vgraph_create", json!({ "name": "acme/g2" }));
    call(
        &srv,
        &id,
        "vgraph_edit",
        json!({ "graph": "acme/g2", "ops": [node("l", json!({ "to": { "$ref": "acme/g1#n" } }))] }),
    );
    call(
        &srv,
        &id,
        "vgraph_commit",
        json!({ "graph": "acme/g2", "message": "link" }),
    );
    // g1이 앞으로 간다.
    call(
        &srv,
        &id,
        "vgraph_edit",
        json!({ "graph": "acme/g1", "ops": [
        { "op": "set_prop", "node": "n", "key": "title", "value": "changed" }] }),
    );
    call(
        &srv,
        &id,
        "vgraph_commit",
        json!({ "graph": "acme/g1", "message": "second" }),
    );
    let c2 = head_epoch(&srv, &id, "acme/g1");
    assert_ne!(c1, c2);
    let plan = call(
        &srv,
        &id,
        "vgraph_admin",
        json!({ "graph": "acme/g1", "action": "gc_plan" }),
    );
    let roots: Vec<&str> = plan["roots"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(J::as_str)
        .collect();
    assert!(
        roots.contains(&c2.as_str()),
        "g1의 머리가 루트에 없음: {plan}"
    );
    assert!(
        roots.contains(&c1.as_str()),
        "g2가 건 핀(c1)이 루트에 없다 — 키 건 g2를 못 열어 건너뛰면 gc가 핀 걸린 블롭을 지운다: {plan}"
    );
    call(
        &srv,
        &id,
        "vgraph_admin",
        json!({ "graph": "acme/g1", "action": "set_schema",
        "schema": { "mode": "off", "node_classes": [], "edge_classes": [] } }),
    );
    let v = call(
        &srv,
        &id,
        "vgraph_admin",
        json!({ "graph": "acme/g1", "action": "validate" }),
    );
    assert!(v["issues"].is_array(), "validate 결과 형식: {v}");
    // 키가 없거나 틀리면 admin도 거부된다.
    for key in [None, Some(0xb2)] {
        let (err, text) = raw(
            &srv,
            &who("owner", key),
            "vgraph_admin",
            &json!({ "graph": "acme/g1", "action": "gc_plan" }),
        );
        assert!(err, "admin이 키 없이/틀린 키로 동작: {text}");
    }
}

/// gc는 다른 그래프를 이 세션의 키로 열 수 없으면 건너뛰지 않고 실패한다(핀을 놓친 계획으로 지우면 안 된다).
#[test]
#[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
fn lib_gc_plan_fails_closed_when_another_graph_cannot_be_opened_with_this_key() {
    need_cipher!();
    let dir = TempDir::new().unwrap();
    let eng = Engine::open(
        Box::new(FsProvider::new(dir.path()).unwrap()),
        Arc::new(SystemIdGen),
        Arc::new(SystemClock),
        EngineOptions::default(),
    )
    .unwrap();
    let s1 = eng.session("u").with_data_key(dk(0xa1));
    let g1 = s1.create_graph("acme", "g1").unwrap();
    let es = s1.edit(g1, "main").unwrap();
    es.add_node(&["Item"], Some("n"), Props::new()).unwrap();
    s1.commit(&es, "g1").unwrap();
    assert!(
        s1.gc_plan(g1).is_ok(),
        "다른 그래프가 없을 때 계획이 실패함"
    );
    // 다른 키로 만든 그래프가 레지스트리에 있다.
    let s2 = eng.session("u").with_data_key(dk(0xb2));
    s2.create_graph("acme", "g2").unwrap();
    assert!(
        s1.gc_plan(g1).is_err(),
        "g2를 열 수 없는데 gc 계획이 성공함 — g2가 g1에 건 핀을 놓친 계획이다"
    );
    assert!(s1.gc_run(g1).is_err(), "핀을 확인하지 못한 채 gc가 지움");
}

/// `--require-data-key`(공용B 포함)는 서버 경로(path) 내보내기·가져오기를 거부한다 — 평문 JSON이 서버 디스크에 남는 길.
#[test]
#[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
fn lib_require_data_key_rejects_server_path_export_and_import() {
    need_cipher!();
    let dir = TempDir::new().unwrap();
    let exchange = TempDir::new().unwrap();
    let id = who("owner", Some(0xa1));
    // 대조군: 플래그가 꺼진 서버는 path로 내보내고 가져올 수 있다(시험이 허공을 치지 않는다는 증거).
    {
        let off_root = TempDir::new().unwrap();
        let off = server(off_root.path(), false, false)
            .with_path_policy(PathPolicy::ExchangeDir(exchange.path().to_path_buf()));
        let plain = who("owner", None);
        seed(&off, &plain, "acme/mine");
        call(
            &off,
            &plain,
            "vgraph_export",
            json!({ "graph": "acme/mine", "path": "out.json" }),
        );
        assert!(
            exchange.path().join("out.json").exists(),
            "대조군이 파일을 쓰지 못함"
        );
        std::fs::remove_file(exchange.path().join("out.json")).unwrap();
    }
    let srv = server(dir.path(), false, true)
        .with_path_policy(PathPolicy::ExchangeDir(exchange.path().to_path_buf()));
    seed(&srv, &id, "acme/mine");
    let (err, text) = raw(
        &srv,
        &id,
        "vgraph_export",
        &json!({ "graph": "acme/mine", "path": "out.json" }),
    );
    assert!(err, "path 내보내기가 허용됨: {text}");
    assert!(
        !exchange.path().join("out.json").exists(),
        "평문 JSON이 교환 폴더에 남음"
    );
    std::fs::write(
        exchange.path().join("in.json"),
        r#"{"format":"vgraph-json/1","nodes":[],"edges":[]}"#,
    )
    .unwrap();
    let (err, text) = raw(
        &srv,
        &id,
        "vgraph_import",
        &json!({ "graph": "acme/other", "path": "in.json" }),
    );
    assert!(err, "path 가져오기가 허용됨: {text}");
    // 문서로 주고받는 것은 된다.
    call(&srv, &id, "vgraph_export", json!({ "graph": "acme/mine" }));
}

/// 벡터 경로 양성 시험: 맞는 키로 `embed_pending` 뒤 `similar`가 결과를 돌려주고(열린 연결을 재사용하는 두 번째
/// 호출도), 틀린 키·키 없음은 같은 서버에서 거부된다. 암호화한 색인 파일(`.vec.db`)이 실제로 만들어진다.
#[test]
#[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
fn lib_vector_path_works_with_the_right_key_and_refuses_others() {
    need_cipher!();
    let dir = TempDir::new().unwrap();
    let srv = server(dir.path(), true, true);
    let g = "t-alice/mine";
    let id = who("alice", Some(0xab));
    seed(&srv, &id, g);
    let done = call(&srv, &id, "vgraph_embed_pending", json!({ "graph": g }));
    assert!(
        done["embedded"].as_u64().unwrap_or(0) > 0,
        "임베딩 0건: {done}"
    );
    for round in 0..2 {
        let hits = call(
            &srv,
            &id,
            "vgraph_search",
            json!({ "graph": g, "mode": "similar", "query": "note", "k": 3 }),
        );
        assert!(
            hits["hits"].as_array().is_some_and(|h| !h.is_empty()),
            "{round}번째 유사 검색이 비었다: {hits}"
        );
    }
    assert!(names(dir.path()).iter().any(|n| n.ends_with(".vec.db")));
    for key in [Some(0xcd), None] {
        let (err, text) = raw(
            &srv,
            &who("alice", key),
            "vgraph_search",
            &json!({ "graph": g, "mode": "similar", "query": "note" }),
        );
        assert!(err, "유사 검색이 틀린 키·키 없음으로 동작: {text}");
        let (err, text) = raw(
            &srv,
            &who("alice", key),
            "vgraph_embed_pending",
            &json!({ "graph": g }),
        );
        assert!(err, "embed_pending이 틀린 키·키 없음으로 동작: {text}");
    }
}

/// 틀린 키로 목록을 부르는 것은 허용된 예외다(그래프를 열지 않는다). 그때 응답은 이름과 식별자뿐이고
/// 머리(커밋)·내용·개수 같은 그래프 내용은 없다.
#[test]
#[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
fn lib_list_with_a_wrong_key_shows_names_only() {
    need_cipher!();
    let dir = TempDir::new().unwrap();
    let srv = server(dir.path(), true, true);
    let right = who("alice", Some(0xab));
    seed(&srv, &right, "t-alice/mine");
    seed(&srv, &who("bob", Some(0xb0)), "t-bob/theirs");
    let head = head_epoch(&srv, &right, "t-alice/mine");
    // 양성 대조: 맞는 키의 목록은 머리를 보인다.
    let own = call(&srv, &right, "vgraph_list", json!({}));
    assert!(
        own.to_string().contains(&head),
        "맞는 키 목록에 머리가 없음: {own}"
    );
    let wrong = call(&srv, &who("alice", Some(0xcd)), "vgraph_list", json!({}));
    let graphs = wrong["graphs"].as_array().expect("graphs");
    assert_eq!(
        graphs.len(),
        1,
        "자기 이름 공간 그래프만 보여야 한다: {wrong}"
    );
    let obj = graphs[0].as_object().expect("항목은 객체");
    assert_eq!(obj["name"], "t-alice/mine");
    for (k, v) in obj {
        assert!(
            ["name", "id", "head"].contains(&k.as_str()),
            "이름 밖의 항목 {k}: {wrong}"
        );
        if k == "head" {
            assert!(v.is_null(), "틀린 키 목록에 머리가 있음: {wrong}");
        }
    }
    let text = wrong.to_string();
    assert!(
        !text.contains(&head) && !text.contains(SECRET),
        "목록이 내용을 샘: {text}"
    );
    assert!(!text.contains("t-bob"), "남의 이름이 보임: {text}");
}

/// 평문 환경의 gc는 이전과 같다: 열 수 없는 다른 그래프(키와 무관한 이유)는 그대로 건너뛰고, 정상 그래프가 건 핀은 반영된다.
/// 키 때문에 열 수 없는 경우만 실패한다는 범위(`lib_gc_plan_fails_closed_...`)의 반대쪽 경계다.
#[test]
fn lib_gc_plan_in_a_plain_environment_skips_unopenable_graphs_as_before() {
    let dir = TempDir::new().unwrap();
    let open = |root: &Path| {
        Engine::open(
            Box::new(FsProvider::new(root).unwrap()),
            Arc::new(SystemIdGen),
            Arc::new(SystemClock),
            EngineOptions::default(),
        )
        .unwrap()
    };
    let (g1, g3) = {
        let eng = open(dir.path());
        let s = eng.session("u");
        let g1 = s.create_graph("acme", "g1").unwrap();
        let es = s.edit(g1, "main").unwrap();
        es.add_node(&["Item"], Some("n"), Props::new()).unwrap();
        s.commit(&es, "g1").unwrap();
        let g3 = s.create_graph("acme", "g3").unwrap();
        (g1, g3)
    };
    // g3의 파일을 키와 무관하게 망가뜨린다(머리말보다 짧은 잔해).
    std::fs::write(dir.path().join(format!("{g3}.db")), b"junk").unwrap();
    for f in [format!("{g3}.db-wal"), format!("{g3}.db-shm")] {
        let _ = std::fs::remove_file(dir.path().join(f));
    }
    let eng = open(dir.path());
    let s = eng.session("u");
    let plan = s
        .gc_plan(g1)
        .expect("깨진 다른 그래프 때문에 평문 환경의 gc 계획이 실패함");
    assert!(!plan.roots.is_empty(), "g1의 머리가 루트에 없음");
}

// ================================================================ 성능 측정 (기본 실행에서 제외)
//
// 실행: `cargo test -p vgraph-mcp --release --features vgraph-mcp/sqlcipher --test require_data_key -- --ignored --nocapture measure_`
// 같은 코드·같은 도구 호출(`handle_message_as`, 도구 호출 하나의 전체 시간)로 평문(키 없음)과 암호화(키 있음)를 잰다.
// 암호화는 연결 캐시를 켠 기본 설정과 끈 설정(= 캐시를 만들기 전 코드의 동작)을 둘 다 잰다. 표본마다 절대 시간(ms)을
// 쌓아 최소·중앙·최대로 요약한다. 임베더는 toy(32차원)라 벡터 양은 "노드당 청크 수"로 키워 5천×384차원과 같은 바이트로 맞춘다.

#[derive(Clone, Copy)]
enum Variant {
    Plain,
    Keyed { cache: usize },
}

impl Variant {
    fn label(self) -> String {
        match self {
            Variant::Plain => "평문(키 없음)".into(),
            Variant::Keyed { cache: 0 } => "암호화·연결캐시 끔(이전 코드 동작)".into(),
            Variant::Keyed { cache } => format!("암호화·연결캐시 {cache}개"),
        }
    }
    fn identity(self) -> Identity {
        match self {
            Variant::Plain => who("owner", None),
            Variant::Keyed { .. } => who("owner", Some(0x5c)),
        }
    }
    fn server(self, root: &Path) -> McpServer {
        let s = server(root, false, false);
        match self {
            Variant::Plain => s,
            Variant::Keyed { cache } => s.with_vec_cache_limit(cache),
        }
    }
}

fn ms_since(t: std::time::Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn summary(mut v: Vec<f64>) -> String {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    format!(
        "최소 {:.2} / 중앙 {:.2} / 최대 {:.2} ms (표본 {})",
        v[0],
        v[v.len() / 2],
        v[v.len() - 1],
        v.len()
    )
}

/// 노드 `n`개(노드당 임베딩 청크 `chunks`개)를 가진 그래프를 만든다.
fn build_dataset(srv: &McpServer, id: &Identity, g: &str, n: usize, chunks: usize) {
    call(srv, id, "vgraph_create", json!({ "name": g }));
    for batch in 0..n / 100 {
        let ops: Vec<J> = (0..100)
            .map(|j| {
                let i = batch * 100 + j;
                let targets: Vec<String> = (0..chunks)
                    .map(|c| format!("note {i} part {c} alpha beta {}", i * 7 + c))
                    .collect();
                node(
                    &format!("n{i}"),
                    json!({ "title": format!("note {i}"), "body": format!("본문 {i} lorem ipsum {}", i % 97),
                            "embed_target": targets }),
                )
            })
            .collect();
        call(srv, id, "vgraph_edit", json!({ "graph": g, "ops": ops }));
        call(
            srv,
            id,
            "vgraph_commit",
            json!({ "graph": g, "message": format!("b{batch}") }),
        );
    }
}

fn measure_one(variant: Variant, n: usize, chunks: usize) {
    const G: &str = "acme/m";
    const WRITES: usize = 30;
    const READS: usize = 100;
    const COLDS: usize = 5;
    let dir = TempDir::new().unwrap();
    let id = variant.identity();
    let srv = variant.server(dir.path());
    build_dataset(&srv, &id, G, n, chunks);
    let t = std::time::Instant::now();
    let done = call(&srv, &id, "vgraph_embed_pending", json!({ "graph": G }));
    let embed_ms = ms_since(t);
    // 쓰기: 노드 10개 편집 + 커밋(도구 호출 둘의 합).
    let mut write = Vec::new();
    for i in 0..WRITES {
        let t = std::time::Instant::now();
        let ops: Vec<J> = (0..10)
            .map(|j| {
                node(
                    &format!("w{i}-{j}"),
                    json!({ "title": format!("w {i} {j}") }),
                )
            })
            .collect();
        call(&srv, &id, "vgraph_edit", json!({ "graph": G, "ops": ops }));
        call(
            &srv,
            &id,
            "vgraph_commit",
            json!({ "graph": G, "message": "w" }),
        );
        write.push(ms_since(t));
    }
    let mut find = Vec::new();
    for i in 0..READS {
        let t = std::time::Instant::now();
        call(
            &srv,
            &id,
            "vgraph_find",
            json!({ "graph": G, "text": format!("note {}", i % 50), "limit": 20 }),
        );
        find.push(ms_since(t));
    }
    // 유사 검색 도구 호출 하나 = 질의 임베딩 + 후보 읽기 + 점수. (큰 데이터에서 점수 계산이 시간 대부분이다.)
    let mut similar = Vec::new();
    for i in 0..READS {
        let t = std::time::Instant::now();
        call(
            &srv,
            &id,
            "vgraph_search",
            json!({ "graph": G, "mode": "similar", "query": format!("note {i} alpha"), "k": 5 }),
        );
        similar.push(ms_since(t));
    }
    drop(srv);
    // 콜드: 프로세스를 다시 띄운 것과 같은 상태(엔진·열린 연결 없음)의 첫 호출. 파일은 OS 캐시에 있다.
    let (mut cold_find, mut cold_similar) = (Vec::new(), Vec::new());
    for _ in 0..COLDS {
        let s = variant.server(dir.path());
        let t = std::time::Instant::now();
        call(
            &s,
            &id,
            "vgraph_find",
            json!({ "graph": G, "text": "note 1", "limit": 20 }),
        );
        cold_find.push(ms_since(t));
        drop(s);
        let s = variant.server(dir.path());
        let t = std::time::Instant::now();
        call(
            &s,
            &id,
            "vgraph_search",
            json!({ "graph": G, "mode": "similar", "query": "note 1 alpha", "k": 5 }),
        );
        cold_similar.push(ms_since(t));
    }
    eprintln!(
        "[{}] 노드 {n} × 청크 {chunks} (벡터 행 {}, 32차원 f32 {:.1} MB)\n  임베딩(embed_pending 1회, 임베더 시간 포함): {:.0} ms ({} 노드)\n  쓰기 편집+커밋: {}\n  find: {}\n  similar(정상 상태): {}\n  find(콜드 첫 호출): {}\n  similar(콜드 첫 호출): {}",
        variant.label(),
        n * chunks,
        (n * chunks * 32 * 4) as f64 / 1_048_576.0,
        embed_ms,
        done["embedded"],
        summary(write),
        summary(find),
        summary(similar),
        summary(cold_find),
        summary(cold_similar),
    );
}

#[test]
#[ignore = "성능 측정 — --release 로 `-- --ignored --nocapture measure_`"]
fn measure_plain_vs_encrypted_tool_latency() {
    need_cipher!();
    // 작은 데이터(청크 1) 와 5천×384차원과 같은 바이트(청크 12)를 둘 다 잰다.
    for &(n, chunks) in &[(2000usize, 1usize), (2000, 12)] {
        for variant in [
            Variant::Plain,
            Variant::Keyed { cache: 8 },
            Variant::Keyed { cache: 0 },
        ] {
            measure_one(variant, n, chunks);
        }
    }
}

// ================================================================ HTTP 층 — 실제 실행 파일

mod http {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::net::SocketAddr;
    use std::process::{Child, Command, Output, Stdio};
    use std::sync::{mpsc, Mutex};
    use std::time::{Duration, Instant};

    const BIN: &str = env!("CARGO_BIN_EXE_vgraph-mcp");
    const START_TIMEOUT: Duration = Duration::from_secs(30);
    const CLIENT_TIMEOUT: Duration = Duration::from_secs(20);
    const POLL: Duration = Duration::from_millis(50);
    const SESSION_HEADER: &str = "mcp-session-id";
    const USER_HEADER: &str = "X-Vgraph-User";
    const KEY_HEADER: &str = "X-Vgraph-Data-Key";
    const INVALID_REQUEST: i64 = -32600;

    struct Server {
        child: Child,
        addr: SocketAddr,
        /// 서버가 낸 표준 출력·오류 전부(로그 시험용).
        output: Arc<Mutex<String>>,
    }

    fn pump(
        stream: impl Read + Send + 'static,
        tx: Option<mpsc::Sender<SocketAddr>>,
        sink: Arc<Mutex<String>>,
    ) {
        std::thread::spawn(move || {
            let mut tx = tx;
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                if let (Some(t), Some(idx)) = (tx.as_ref(), line.find("http://")) {
                    let host = line[idx + 7..].split('/').next().unwrap_or("");
                    if let Ok(addr) = host.parse::<SocketAddr>() {
                        let _ = t.send(addr);
                        tx = None;
                    }
                }
                let mut s = sink.lock().unwrap();
                s.push_str(&line);
                s.push('\n');
            }
        });
    }

    enum Start {
        Up(Server),
        /// 기동을 거부하고 끝났다 — 출력 전부.
        Refused {
            output: String,
        },
    }

    impl Server {
        /// `args`는 `serve` 뒤에 그대로 붙는다(`--root`·`--listen`은 여기서 더한다).
        fn try_start(root: &Path, args: &[&str]) -> Start {
            let mut child = Command::new(BIN)
                .args(["serve", "--root"])
                .arg(root)
                .args(["--listen", "127.0.0.1:0"])
                .args(args)
                .env("RUST_LOG", "trace")
                .env("RUST_BACKTRACE", "full")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("serve 실행");
            let sink = Arc::new(Mutex::new(String::new()));
            let (tx, rx) = mpsc::channel();
            pump(child.stdout.take().unwrap(), Some(tx), Arc::clone(&sink));
            pump(child.stderr.take().unwrap(), None, Arc::clone(&sink));
            let started = Instant::now();
            loop {
                if let Ok(addr) = rx.try_recv() {
                    return Start::Up(Server {
                        child,
                        addr,
                        output: sink,
                    });
                }
                if let Ok(Some(_status)) = child.try_wait() {
                    std::thread::sleep(Duration::from_millis(200)); // 출력 펌프가 끝까지 읽도록
                    let output = sink.lock().unwrap().clone();
                    return Start::Refused { output };
                }
                if started.elapsed() > START_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("서버가 주소를 알리지도 끝나지도 않음");
                }
                std::thread::sleep(POLL);
            }
        }

        fn start(root: &Path, args: &[&str]) -> Server {
            match Self::try_start(root, args) {
                Start::Up(s) => s,
                Start::Refused { output } => panic!("서버가 기동을 거부함: {output}"),
            }
        }

        fn output(&self) -> String {
            self.output.lock().unwrap().clone()
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn p(path: &Path) -> &str {
        path.to_str().unwrap()
    }

    fn cli(args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("실행")
    }

    /// 칸 토큰 하나를 발급한다(`--tokens` 파일).
    fn cell_token(root: &Path) -> String {
        let out = cli(&["token", "add", "cell", "--root", p(root)]);
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// 모드별 기동 인자: 공용A = `--multi-tenant --require-data-key`, 공용B = `--require-data-key --user org1`.
    fn mode_args(tenant: bool, tokens: &str) -> Vec<String> {
        let mut v: Vec<String> = if tenant {
            vec!["--multi-tenant".into(), "--require-data-key".into()]
        } else {
            vec!["--require-data-key".into(), "--user".into(), "org1".into()]
        };
        v.extend(["--tokens".into(), tokens.into()]);
        v
    }

    fn start_mode(root: &Path, tenant: bool) -> (Server, String) {
        let token = cell_token(root);
        let file = root.join("tokens.jsonl");
        let args = mode_args(tenant, p(&file));
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        (Server::start(root, &refs), token)
    }

    struct Reply {
        status: u16,
        session: Option<String>,
        body: String,
    }

    fn send(addr: SocketAddr, headers: &[(&str, &str)], body: &J) -> Reply {
        let agent = ureq::AgentBuilder::new().timeout(CLIENT_TIMEOUT).build();
        let mut req = agent.request("POST", &format!("http://{addr}/mcp"));
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let res = req
            .set("content-type", "application/json")
            .send_string(&body.to_string());
        let resp = match res {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(e) => panic!("전송 실패: {e}"),
        };
        Reply {
            status: resp.status(),
            session: resp.header(SESSION_HEADER).map(String::from),
            body: resp.into_string().unwrap_or_default(),
        }
    }

    fn initialize() -> J {
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"require-data-key","version":"0"}}})
    }

    fn rpc_error_code(r: &Reply) -> Option<i64> {
        serde_json::from_str::<J>(&r.body).ok()?["error"]["code"].as_i64()
    }

    /// 칸 토큰 + (선택) 사용자 헤더 + (선택) 데이터 키 헤더.
    fn headers(
        token: Option<&str>,
        user: Option<&str>,
        key: Option<&str>,
    ) -> Vec<(String, String)> {
        let mut h = Vec::new();
        if let Some(t) = token {
            h.push(("Authorization".to_string(), format!("Bearer {t}")));
        }
        if let Some(u) = user {
            h.push((USER_HEADER.to_string(), u.to_string()));
        }
        if let Some(k) = key {
            h.push((KEY_HEADER.to_string(), k.to_string()));
        }
        h
    }

    fn as_refs(h: &[(String, String)]) -> Vec<(&str, &str)> {
        h.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
    }

    struct Client {
        addr: SocketAddr,
        headers: Vec<(String, String)>,
        session: String,
    }

    impl Client {
        fn connect(addr: SocketAddr, headers: Vec<(String, String)>) -> Client {
            let r = send(addr, &as_refs(&headers), &initialize());
            assert_eq!(r.status, 200, "initialize: {}", r.body);
            assert_eq!(rpc_error_code(&r), None, "initialize가 오류: {}", r.body);
            Client {
                addr,
                headers,
                session: r.session.expect("세션 ID"),
            }
        }

        fn tool(&self, name: &str, args: J) -> (bool, String) {
            let mut hs: Vec<(&str, &str)> = vec![(SESSION_HEADER, self.session.as_str())];
            hs.extend(as_refs(&self.headers));
            let r = send(
                self.addr,
                &hs,
                &json!({"jsonrpc":"2.0","id":7,"method":"tools/call",
                    "params":{"name":name,"arguments":args}}),
            );
            let v: J = serde_json::from_str(&r.body).unwrap_or(J::Null);
            if let Some(msg) = v["error"]["message"].as_str() {
                return (true, msg.to_string()); // JSON-RPC 수준 거부도 거부다
            }
            assert_eq!(r.status, 200, "{name}: {}", r.body);
            let text = v["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .to_string();
            (v["result"]["isError"].as_bool().unwrap_or(false), text)
        }

        fn call(&self, name: &str, args: J) -> J {
            let (e, t) = self.tool(name, args);
            assert!(!e, "도구 오류 {name}: {t}");
            serde_json::from_str(&t).unwrap_or(J::String(t))
        }
    }

    fn seed_http(c: &Client, g: &str) {
        c.call("vgraph_create", json!({ "name": g }));
        c.call(
            "vgraph_edit",
            json!({ "graph": g, "ops": [node("n", json!({ "title": SECRET }))] }),
        );
        c.call("vgraph_commit", json!({ "graph": g, "message": "seed" }));
    }

    // ------------------------------------------------ 기동

    /// 칸 토큰 없이는 어느 모드에서도 기동하지 않는다 — 헤더를 인증된 호출자가 보냈다고 믿을 근거가 없다.
    #[test]
    fn http_require_data_key_needs_a_cell_token_to_start() {
        for args in [
            vec!["--require-data-key"],
            vec!["--require-data-key", "--multi-tenant"],
            vec!["--require-data-key", "--user", "org1"],
        ] {
            let dir = TempDir::new().unwrap();
            match Server::try_start(dir.path(), &args) {
                Start::Refused { output } => {
                    if ENCRYPTION_AVAILABLE {
                        assert!(
                            output.contains("토큰"),
                            "{args:?}: 거부 사유가 토큰이 아님: {output}"
                        );
                    }
                }
                Start::Up(_) => panic!("{args:?}: 칸 토큰 없이 기동함"),
            }
        }
    }

    /// 꺼진 빌드에서는 `--require-data-key`가 기동 단계에서 거부된다(평문으로 저장하는 서버가 뜨지 않는다).
    #[test]
    #[cfg_attr(feature = "sqlcipher", ignore = "sqlcipher 꺼진 빌드 전용")]
    fn http_require_data_key_refuses_to_start_without_sqlcipher() {
        if ENCRYPTION_AVAILABLE {
            return;
        }
        for tenant in [true, false] {
            let dir = TempDir::new().unwrap();
            let token = cell_token(dir.path());
            let file = dir.path().join("tokens.jsonl");
            let args = mode_args(tenant, p(&file));
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let _ = token;
            match Server::try_start(dir.path(), &refs) {
                Start::Refused { output } => {
                    assert!(
                        output.contains("sqlcipher"),
                        "거부 사유에 sqlcipher가 없음: {output}"
                    )
                }
                Start::Up(_) => panic!("sqlcipher 없는 빌드가 --require-data-key로 기동함"),
            }
        }
    }

    // ------------------------------------------------ 헤더 규칙

    /// 두 모드 모두: 키 헤더가 없거나 틀리면 거부되고 그래프 파일이 만들어지지 않는다.
    fn header_rules(tenant: bool) {
        need_cipher!();
        let dir = TempDir::new().unwrap();
        let (srv, token) = start_mode(dir.path(), tenant);
        let user = tenant.then_some("alice");
        let good = b64(&[0xa1; 32]);
        let bad: Vec<(&str, Option<String>)> = vec![
            ("헤더 없음", None),
            ("base64 아님", Some("!!!!".repeat(11))),
            ("31바이트", Some(b64(&[1u8; 31]))),
            ("33바이트", Some(b64(&[1u8; 33]))),
            ("패딩 없음", Some(good.trim_end_matches('=').to_string())),
            ("빈 값", Some(String::new())),
        ];
        for (what, key) in &bad {
            let h = headers(Some(&token), user, key.as_deref());
            let r = send(srv.addr, &as_refs(&h), &initialize());
            assert_eq!(
                rpc_error_code(&r),
                Some(INVALID_REQUEST),
                "{what}: initialize가 거부돼야 함 — {} {}",
                r.status,
                r.body
            );
            assert!(r.session.is_none(), "{what}: 거부된 요청에 세션이 발급됨");
            if let Some(k) = key.as_deref().filter(|k| k.len() > 4) {
                assert!(
                    !r.body.contains(k),
                    "{what}: 응답이 잘못된 키 값을 되돌려 보냄"
                );
            }
        }
        // 이미 만든 세션에서 도구를 부를 때 헤더를 바꿔 보내도 같다.
        let c = Client::connect(srv.addr, headers(Some(&token), user, Some(&good)));
        for (what, key) in &bad {
            let c2 = Client {
                addr: c.addr,
                headers: headers(Some(&token), user, key.as_deref()),
                session: c.session.clone(),
            };
            let (err, text) = c2.tool(
                "vgraph_create",
                json!({ "name": if tenant { "t-alice/x" } else { "acme/x" } }),
            );
            assert!(err, "{what}: 도구 호출이 거부돼야 함: {text}");
        }
        assert!(
            graph_dbs(dir.path()).is_empty(),
            "거부된 요청이 그래프 파일을 만들었다: {:?}",
            names(dir.path())
        );
    }

    #[test]
    #[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
    fn http_header_rules_multi_tenant() {
        header_rules(true);
    }

    #[test]
    #[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
    fn http_header_rules_single_org() {
        header_rules(false);
    }

    /// Bearer 없는 요청의 키 헤더는 받지 않는다 — 토큰이 걸린 서버는 401, 토큰이 없는 서버는 헤더 자체를 거부한다.
    #[test]
    fn http_key_header_without_bearer_is_rejected() {
        let good = b64(&[0xa1; 32]);
        // (가) 토큰이 걸린 서버(플래그 꺼짐)
        let dir = TempDir::new().unwrap();
        let token = cell_token(dir.path());
        let file = dir.path().join("tokens.jsonl");
        let srv = Server::start(dir.path(), &["--user", "owner", "--tokens", p(&file)]);
        let h = headers(None, None, Some(&good));
        let r = send(srv.addr, &as_refs(&h), &initialize());
        assert_eq!(r.status, 401, "Bearer 없는 요청이 통과함: {}", r.body);
        let _ = token;
        drop(srv);
        // (나) 토큰이 없는 서버(플래그 꺼짐): 인증된 호출자를 확인할 수 없으니 키 헤더를 받지 않는다.
        let dir = TempDir::new().unwrap();
        let srv = Server::start(dir.path(), &["--user", "owner"]);
        let h = headers(None, None, Some(&good));
        let r = send(srv.addr, &as_refs(&h), &initialize());
        assert!(
            r.status == 401 || rpc_error_code(&r) == Some(INVALID_REQUEST),
            "인증 없는 서버가 키 헤더를 받음: {} {}",
            r.status,
            r.body
        );
        assert!(r.session.is_none());
        assert!(graph_dbs(dir.path()).is_empty());
        // 대조군: 키 헤더가 없으면 이전처럼 동작한다.
        let c = Client::connect(srv.addr, vec![]);
        c.call("vgraph_create", json!({ "name": "acme/plain" }));
    }

    /// 꺼진 빌드: 인증된 요청의 키 헤더도 평문으로 저장하지 않고 거부한다.
    #[test]
    #[cfg_attr(feature = "sqlcipher", ignore = "sqlcipher 꺼진 빌드 전용")]
    fn http_key_header_is_refused_by_a_build_without_sqlcipher() {
        if ENCRYPTION_AVAILABLE {
            return;
        }
        let dir = TempDir::new().unwrap();
        let token = cell_token(dir.path());
        let file = dir.path().join("tokens.jsonl");
        let srv = Server::start(dir.path(), &["--user", "owner", "--tokens", p(&file)]);
        let h = headers(Some(&token), None, Some(&b64(&[0xa1; 32])));
        let r = send(srv.addr, &as_refs(&h), &initialize());
        let denied = rpc_error_code(&r) == Some(INVALID_REQUEST);
        let c = if denied {
            None
        } else {
            Some(Client::connect(srv.addr, h))
        };
        if let Some(c) = c {
            let (err, text) = c.tool("vgraph_create", json!({ "name": "acme/enc" }));
            assert!(
                err,
                "sqlcipher 없는 빌드가 키를 받고 평문으로 저장함: {text}"
            );
        }
        assert!(graph_dbs(dir.path()).is_empty());
    }

    // ------------------------------------------------ 두 모드(플래그 꺼짐)

    /// 플래그를 켜지 않아도 인증된 요청의 키는 받아서 쓴다. 키 없는 요청은 이전과 똑같이 평문이다.
    #[test]
    #[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
    fn http_flag_off_authenticated_key_is_used_and_keyless_is_plain() {
        need_cipher!();
        let dir = TempDir::new().unwrap();
        let token = cell_token(dir.path());
        let file = dir.path().join("tokens.jsonl");
        let srv = Server::start(dir.path(), &["--user", "owner", "--tokens", p(&file)]);
        let key = b64(&[0xa1; 32]);
        let keyed = Client::connect(srv.addr, headers(Some(&token), None, Some(&key)));
        let plain = Client::connect(srv.addr, headers(Some(&token), None, None));
        seed_http(&keyed, "acme/enc");
        seed_http(&plain, "acme/plain");
        // 서로 섞이지 않는다.
        assert!(
            plain.tool("vgraph_log", json!({ "graph": "acme/enc" })).0,
            "키 없이 암호화 그래프가 열림"
        );
        assert!(
            keyed.tool("vgraph_log", json!({ "graph": "acme/plain" })).0,
            "키로 평문 그래프가 열림"
        );
        let dbs = graph_dbs(dir.path());
        let encrypted = dbs
            .iter()
            .filter(|(_, b)| !b.starts_with(SQLITE_HEADER))
            .count();
        assert_eq!(
            encrypted,
            1,
            "암호화 파일 하나, 평문 파일 하나여야 한다: {:?}",
            names(dir.path())
        );
        assert!(
            // 평문 그래프의 내용은 아직 `-wal`에 있을 수 있다(`.db`가 이름에 든 모든 파일을 본다).
            disk(dir.path())
                .iter()
                .any(|(n, b)| n.contains(".db") && contains(b, SECRET.as_bytes())),
            "키 없는 그래프는 이전처럼 평문이어야 한다"
        );
    }

    /// 플래그 꺼짐·키 없음: 이전과 똑같이 동작한다(회귀).
    #[test]
    fn http_flag_off_without_any_key_behaves_as_before() {
        let dir = TempDir::new().unwrap();
        let srv = Server::start(dir.path(), &["--user", "owner"]);
        let c = Client::connect(srv.addr, vec![]);
        seed_http(&c, "acme/plain");
        let found = c.call("vgraph_show", json!({ "addr": "acme/plain#n" }));
        assert!(found.to_string().contains(SECRET), "{found}");
        assert!(graph_dbs(dir.path())
            .iter()
            .any(|(_, b)| b.starts_with(SQLITE_HEADER)));
    }

    // ------------------------------------------------ 암호화 왕복

    /// 두 모드 모두: 키로 쓰고 읽고, 다른 키·키 없음은 거부되고, 디스크에 평문이 없다. 공용A는 사용자 사이도 막힌다.
    fn encrypted_roundtrip(tenant: bool) {
        need_cipher!();
        let dir = TempDir::new().unwrap();
        let (srv, token) = start_mode(dir.path(), tenant);
        let (ka, kb) = (b64(&[0xa1; 32]), b64(&[0xb2; 32]));
        let (user_a, g) = if tenant {
            (Some("alice"), "t-alice/mine")
        } else {
            (None, "acme/mine")
        };
        let alice = Client::connect(srv.addr, headers(Some(&token), user_a, Some(&ka)));
        seed_http(&alice, g);
        let found = alice.call("vgraph_show", json!({ "addr": format!("{g}#n") }));
        assert!(
            found.to_string().contains(SECRET),
            "맞는 키로 읽지 못함: {found}"
        );
        // 다른 키(형식은 맞음).
        let other = Client::connect(srv.addr, headers(Some(&token), user_a, Some(&kb)));
        let (err, text) = other.tool("vgraph_find", json!({ "graph": g, "limit": 5 }));
        assert!(err, "다른 키로 읽힘: {text}");
        assert!(!text.contains(SECRET));
        if tenant {
            let bob = Client::connect(srv.addr, headers(Some(&token), Some("bob"), Some(&kb)));
            let (err, text) = bob.tool("vgraph_find", json!({ "graph": g, "limit": 5 }));
            assert!(err, "B가 A의 그래프를 읽음: {text}");
            let (err, _) = bob.tool("vgraph_find", json!({ "graph": "t-bob/ghost", "limit": 5 }));
            assert!(err);
        }
        assert_no_plaintext(
            dir.path(),
            &[secrets_of(0xa1), secrets_of(0xb2)].concat(),
            "서버가 살아 있는 동안",
        );
        drop(alice);
        drop(srv);
        assert_no_plaintext(
            dir.path(),
            &[secrets_of(0xa1), secrets_of(0xb2)].concat(),
            "서버를 끈 뒤",
        );
    }

    #[test]
    #[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
    fn http_encrypted_roundtrip_multi_tenant() {
        encrypted_roundtrip(true);
    }

    #[test]
    #[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
    fn http_encrypted_roundtrip_single_org() {
        encrypted_roundtrip(false);
    }

    /// 가장 상세한 환경 설정(RUST_LOG=trace·전체 백트레이스)으로 띄워도 서버 출력·데이터 폴더에 키·검증값·잘못된
    /// 헤더 값이 없다. (서버에는 별도의 로그 수준 옵션이 없고 출력은 표준 출력·오류 하나뿐이다 — `--detach`의 로그 파일도
    /// 같은 출력을 담는다.)
    #[test]
    #[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
    fn http_logs_and_state_files_never_contain_key_material() {
        need_cipher!();
        let dir = TempDir::new().unwrap();
        let (srv, token) = start_mode(dir.path(), true);
        let key = b64(&[0xab; 32]);
        let junk = "ZZ-NOT-A-KEY-9f31";
        let c = Client::connect(srv.addr, headers(Some(&token), Some("alice"), Some(&key)));
        seed_http(&c, "t-alice/mine");
        // 양성 대조: 맞는 키의 호출은 실제로 성공해 내용을 돌려준다(전부 거부되어 "샌 것이 없는" 공허한 통과를 막는다).
        let (is_err, shown) = c.tool("vgraph_show", json!({ "addr": "t-alice/mine#n" }));
        assert!(
            !is_err && shown.contains(SECRET),
            "맞는 키로 읽지 못함: {shown}"
        );
        // 잘못된 값·틀린 키·키 없음으로 오류 경로를 일부러 밟는다.
        for bad in [junk.to_string(), b64(&[0xcd; 32]), b64(&[1u8; 31])] {
            let h = headers(Some(&token), Some("alice"), Some(&bad));
            let r = send(srv.addr, &as_refs(&h), &initialize());
            let _ = r;
            let c2 = Client {
                addr: srv.addr,
                headers: h,
                session: c.session.clone(),
            };
            let _ = c2.tool("vgraph_find", json!({ "graph": "t-alice/mine" }));
        }
        let _ = Client {
            addr: srv.addr,
            headers: headers(Some(&token), Some("alice"), None),
            session: c.session.clone(),
        }
        .tool("vgraph_find", json!({ "graph": "t-alice/mine" }));
        std::thread::sleep(Duration::from_millis(300)); // 출력 펌프가 읽도록
        let out = srv.output();
        let mut secrets = secrets_of(0xab);
        secrets.extend(secrets_of(0xcd));
        secrets.push(("잘못된 헤더 값".into(), junk.as_bytes().to_vec()));
        secrets.push(("31바이트 키 값".into(), b64(&[1u8; 31]).into_bytes()));
        for (what, needle) in &secrets {
            assert!(
                !contains(out.as_bytes(), needle),
                "서버 출력에 {what}: {out}"
            );
        }
        assert_no_plaintext(dir.path(), &secrets, "로그·상태 파일 포함 데이터 폴더");
    }
}
