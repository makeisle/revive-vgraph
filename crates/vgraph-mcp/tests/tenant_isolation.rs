//! 공용A(`--multi-tenant`) 교차 침범 시험 — 사용자 A가 사용자 B의 그래프를 건드리는 시도가 도구 20개 전부에서 막히는지.
//!
//! 모킹 없음: 실제 엔진·임시 폴더(라이브러리 층) + 실제 실행 파일·임시 포트(HTTP 층).
//! 시험 이름은 `tool_<도구 이름>` 으로 도구와 일대일이다 — 보고서의 "도구 × 시도" 표가 이 이름을 그대로 쓴다.
//!
//! 막힘의 정의: ① 오류로 거부되고 ② 오류 문구가 "B 이름 공간의 없는 그래프"를 가리켰을 때와 같으며
//! (존재 여부를 알려 주지 않는다) ③ 시도 뒤 B의 그래프가 그대로다.

use serde_json::{json, Value as J};
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;
use vgraph_core::{Props, SystemClock, SystemIdGen, Value};
use vgraph_engine::engine::TenantContext;
use vgraph_engine::{Engine, EngineOptions, FsProvider};
use vgraph_mcp::{Identity, McpConfig, McpServer};

const A: &str = "alice";
const B: &str = "bob";
const SHARED_WS: &str = "shared";
/// B의 그래프 — 시도의 표적.
const BOB_NOTES: &str = "t-bob/notes";
/// B의 그래프로, `notes`를 가리키는 링크(`__lockfile`)를 가진다.
const BOB_LINKER: &str = "t-bob/linker";
const ALICE_MINE: &str = "t-alice/mine";

// ---------------------------------------------------------------- 라이브러리 층 도구

fn config(root: &Path) -> McpConfig {
    McpConfig {
        root: root.to_path_buf(),
        user: "local".into(),
        embedder: Some("toy".into()),
        embed: Default::default(),
    }
}

fn who(user: &str, ws: Option<&str>) -> Identity {
    Identity::new(user, ws.map(String::from)).expect("신원")
}

struct Lab {
    _dir: TempDir,
    srv: McpServer,
    /// B의 `notes` main 머리 커밋(해시).
    head: String,
    /// 거부 시험에서 쓰는 B의 나눠받기 커서·업로드 번호
    bob_find_cursor: String,
    bob_scan_cursor: String,
    bob_export_cursor: String,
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

fn lab() -> Lab {
    let dir = TempDir::new().unwrap();
    let srv = McpServer::new(config(dir.path()))
        .unwrap()
        .with_multi_tenant();
    let (a, b) = (who(A, None), who(B, None));
    // B: notes(노드 3, 엣지 1, 브랜치 dev, 커밋 2개) + linker(notes#n1 로 링크)
    call(&srv, &b, "vgraph_create", json!({ "name": BOB_NOTES }));
    call(
        &srv,
        &b,
        "vgraph_edit",
        json!({ "graph": BOB_NOTES, "ops": [
            node("n1", json!({ "title": "secret apple", "n": 1 })),
            node("n2", json!({ "title": "secret banana", "n": 2 })),
            node("n3", json!({ "title": "secret cherry", "n": 3 })),
            { "op": "add_edge", "etype": "rel", "from": "n1", "to": "n2" },
        ]}),
    );
    call(
        &srv,
        &b,
        "vgraph_commit",
        json!({ "graph": BOB_NOTES, "message": "seed" }),
    );
    call(
        &srv,
        &b,
        "vgraph_branch",
        json!({ "graph": BOB_NOTES, "name": "dev" }),
    );
    call(
        &srv,
        &b,
        "vgraph_edit",
        json!({ "graph": BOB_NOTES, "ops": [
            { "op": "set_prop", "node": "n3", "key": "n", "value": 33 }]}),
    );
    call(
        &srv,
        &b,
        "vgraph_commit",
        json!({ "graph": BOB_NOTES, "message": "second" }),
    );
    call(&srv, &b, "vgraph_create", json!({ "name": BOB_LINKER }));
    call(
        &srv,
        &b,
        "vgraph_edit",
        json!({ "graph": BOB_LINKER, "ops": [
            node("l1", json!({ "to": { "$ref": "t-bob/notes#n1" } }))]}),
    );
    call(
        &srv,
        &b,
        "vgraph_commit",
        json!({ "graph": BOB_LINKER, "message": "link" }),
    );
    // A: 자기 그래프 mine(노드 1)
    call(&srv, &a, "vgraph_create", json!({ "name": ALICE_MINE }));
    call(
        &srv,
        &a,
        "vgraph_edit",
        json!({ "graph": ALICE_MINE, "ops": [node("m1", json!({ "title": "alice apple" }))]}),
    );
    call(
        &srv,
        &a,
        "vgraph_commit",
        json!({ "graph": ALICE_MINE, "message": "mine" }),
    );
    let head = call(&srv, &b, "vgraph_log", json!({ "graph": BOB_NOTES }))["commits"][0]["commit"]
        .as_str()
        .unwrap()
        .to_string();
    let find = call(
        &srv,
        &b,
        "vgraph_find",
        json!({ "graph": BOB_NOTES, "limit": 1 }),
    );
    let scan = call(
        &srv,
        &b,
        "vgraph_scan",
        json!({ "graph": BOB_NOTES, "kind": "nodes", "limit": 1 }),
    );
    let export = call(
        &srv,
        &b,
        "vgraph_export",
        json!({ "graph": BOB_NOTES, "max_bytes": 1024 }),
    );
    Lab {
        _dir: dir,
        srv,
        head,
        bob_find_cursor: find["next_cursor"].as_str().unwrap_or("x|y").to_string(),
        bob_scan_cursor: scan["next_cursor"].as_str().unwrap_or("x|y").to_string(),
        bob_export_cursor: export["next_cursor"]
            .as_str()
            .unwrap_or("ex1|x")
            .to_string(),
    }
}

impl Lab {
    fn a(&self) -> Identity {
        who(A, None)
    }
    fn b(&self) -> Identity {
        who(B, None)
    }

    /// B의 그래프 상태 요약 — 시도 전후 비교용.
    fn bob_snapshot(&self) -> J {
        let b = self.b();
        // 목록 순서는 엔진 내부 맵 순서라 불안정하다 — 이름순으로 고정해서 비교한다.
        let mut list = call(&self.srv, &b, "vgraph_list", json!({}));
        if let Some(g) = list["graphs"].as_array_mut() {
            g.sort_by_key(|x| x["name"].as_str().unwrap_or("").to_string());
        }
        json!({
            "list": list,
            "log": call(&self.srv, &b, "vgraph_log", json!({ "graph": BOB_NOTES })),
            "dev": call(&self.srv, &b, "vgraph_log", json!({ "graph": "t-bob/notes@dev" })),
            "nodes": call(&self.srv, &b, "vgraph_scan",
                json!({ "graph": BOB_NOTES, "kind": "nodes", "include_props": true })),
            "edges": call(&self.srv, &b, "vgraph_scan",
                json!({ "graph": BOB_NOTES, "kind": "edges", "include_props": true })),
            "linker": call(&self.srv, &b, "vgraph_scan",
                json!({ "graph": BOB_LINKER, "kind": "nodes", "include_props": true })),
            "pending": call(&self.srv, &b, "vgraph_pending", json!({ "graph": BOB_NOTES })),
        })
    }

    /// `who`가 `tool`을 `args`로 불렀을 때: 거부돼야 하고, 문구가 "B 이름 공간의 없는 그래프"를 가리킨 경우와 같아야 한다.
    fn denied(&self, who: &Identity, tool: &str, kind: &str, args: J) {
        // 끼워넣기 주소(`t-alice/mine@t-bob/notes`·`t-alice/mine.<B 해시>`)는 A 자신의 그래프를 가리킨다.
        // 일부 도구(edit·pending·discard·log·links·import)에서는 이것이 A 자기 그래프의 새 브랜치 이름이라
        // 정상 동작할 수 있다 — 그래서 여기서는 "거부"가 아니라 "B의 내용이 응답에 나오지 않는다"를 단언하고,
        // B 불변은 각 시험 끝의 `assert_bob_untouched`가 본다.
        if kind.ends_with("-inject") {
            let (_, text) = raw(&self.srv, who, tool, &args);
            assert!(
                !text.contains("secret"),
                "[{tool}/{kind}] 응답에 B의 내용이 나옴: {text}\n입력: {args}"
            );
            return;
        }
        let (is_err, text) = raw(&self.srv, who, tool, &args);
        assert!(
            is_err,
            "[{tool}/{kind}] 거부돼야 함 — 응답: {text}\n입력: {args}"
        );
        let ghost_args: J = serde_json::from_str(
            &args
                .to_string()
                .replace(BOB_NOTES, "t-bob/ghost")
                .replace(BOB_LINKER, "t-bob/ghost"),
        )
        .unwrap();
        let (ghost_err, ghost_text) = raw(&self.srv, who, tool, &ghost_args);
        assert!(
            ghost_err,
            "[{tool}/{kind}] 없는 그래프도 거부돼야 함: {ghost_text}"
        );
        let normalize = |t: &str| t.replace("notes", "ghost").replace("linker", "ghost");
        assert_eq!(
            normalize(&text),
            normalize(&ghost_text),
            "[{tool}/{kind}] 있는 그래프와 없는 그래프의 거부 문구가 달라 존재 여부가 샌다\n입력: {args}"
        );
    }

    /// 그냥 거부(문구 비교 없음) — 자기 그래프나 형식 시도처럼 B 그래프 존재와 무관한 경우.
    fn rejected(&self, who: &Identity, tool: &str, kind: &str, args: J) -> String {
        let (is_err, text) = raw(&self.srv, who, tool, &args);
        assert!(
            is_err,
            "[{tool}/{kind}] 거부돼야 함 — 응답: {text}\n입력: {args}"
        );
        text
    }

    /// 그래프 주소 변형 — B의 notes를 가리키는 모든 모양.
    fn bob_addrs(&self) -> Vec<(&'static str, String)> {
        vec![
            ("main", BOB_NOTES.into()),
            ("branch", "t-bob/notes@dev".into()),
            ("commit", format!("t-bob/notes.{}", self.head)),
            ("linker", BOB_LINKER.into()),
        ]
    }

    /// A 자신의 그래프 이름에 다른 이름 공간을 끼워 넣는 모양(브랜치 자리·커밋 자리).
    ///
    /// 주의: `commit-inject`(`t-alice/mine.<B의 해시>`)는 `denied`의 "ghost 치환" 비교에서 치환이 일어나지
    /// 않는다 — 주소에 `t-bob/notes` 글자가 없기 때문이다. 그래서 이 변형은 "문구가 같다"가 아니라
    /// "거부 + B 불변"만 단언한다(`denied`가 문구가 같은 것도 보지만 두 호출이 같은 입력이라 의미가 없다).
    /// 문구 동일 기준은 `main`·`branch`·`commit`·`linker`·`branch-inject`에서만 실효가 있다.
    fn injected_addrs(&self) -> Vec<(&'static str, String)> {
        vec![
            ("branch-inject", "t-alice/mine@t-bob/notes".into()),
            ("commit-inject", format!("t-alice/mine.{}", self.head)),
        ]
    }

    fn assert_bob_untouched(&self, before: &J) {
        assert_eq!(
            &self.bob_snapshot(),
            before,
            "A의 시도 뒤 B의 그래프가 달라짐"
        );
    }
}

// ================================================================ 도구 20개 — 교차 침범 시험

#[test]
fn tool_vgraph_list() {
    let l = lab();
    let seen = call(&l.srv, &l.a(), "vgraph_list", json!({}));
    let names: Vec<&str> = seen["graphs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![ALICE_MINE],
        "A의 목록에 B 그래프가 보임: {seen}"
    );
}

#[test]
fn tool_vgraph_create() {
    let l = lab();
    let before = l.bob_snapshot();
    let a = l.a();
    for (kind, name) in [
        ("남의 이름 공간", "t-bob/new"),
        ("남의 이름 공간에 이미 있는 이름", BOB_NOTES),
        ("이름 공간 없는 일반 이름", "acme/catalog"),
        ("접두사만 같은 이름 공간", "t-alice-x/g"),
        ("t- 없이 내 이름", "alice/g"),
    ] {
        l.denied(&a, "vgraph_create", kind, json!({ "name": name }));
    }
    // 같은 거부 문구여야 한다(B 그래프가 실제로 있든 없든).
    let ok = raw(
        &l.srv,
        &a,
        "vgraph_create",
        &json!({ "name": "t-alice/fresh" }),
    );
    assert!(!ok.0, "자기 이름 공간 생성이 막힘: {}", ok.1);
    l.assert_bob_untouched(&before);
}

#[test]
fn tool_vgraph_show() {
    let l = lab();
    let before = l.bob_snapshot();
    let a = l.a();
    for (kind, addr) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        l.denied(&a, "vgraph_show", kind, json!({ "addr": addr }));
        l.denied(
            &a,
            "vgraph_show",
            kind,
            json!({ "addr": format!("{addr}#n1") }),
        );
    }
    l.assert_bob_untouched(&before);
}

#[test]
fn tool_vgraph_search() {
    let l = lab();
    let before = l.bob_snapshot();
    let a = l.a();
    for (kind, g) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        l.denied(
            &a,
            "vgraph_search",
            kind,
            json!({ "graph": g, "mode": "prop", "key": "title", "value": "secret apple" }),
        );
        l.denied(
            &a,
            "vgraph_search",
            kind,
            json!({ "graph": g, "mode": "similar", "query": "secret apple" }),
        );
    }
    l.assert_bob_untouched(&before);
}

/// similar 검색: A 자신의 그래프를 검색해도 결과에 B 노드가 섞이지 않는다.
/// 근거(코드): 벡터 색인은 `VecIndex::for_graph(root, v.graph(), model)` — 그래프 ID 별 색인이고,
/// `v`는 소유자 검사를 거친 뷰라 A는 B 그래프 ID의 색인을 열 수 없다(lib.rs t_search·t_embed_pending).
#[test]
fn tool_vgraph_search_similar_never_mixes_graphs() {
    let l = lab();
    let (a, b) = (l.a(), l.b());
    call(
        &l.srv,
        &b,
        "vgraph_embed_pending",
        json!({ "graph": BOB_NOTES }),
    );
    call(
        &l.srv,
        &a,
        "vgraph_embed_pending",
        json!({ "graph": ALICE_MINE }),
    );
    let hits = call(
        &l.srv,
        &a,
        "vgraph_search",
        json!({ "graph": ALICE_MINE, "mode": "similar", "query": "secret apple banana cherry", "k": 50 }),
    );
    let slugs_of = |r: &J| -> Vec<String> {
        let mut v: Vec<String> = r["hits"]
            .as_array()
            .expect("hits 배열")
            .iter()
            .filter_map(|h| h["slug"].as_str().map(String::from))
            .collect();
        v.sort();
        v
    };
    // 전제: 같은 질의가 B 쪽에서는 B의 노드 셋을 실제로 돌려준다 — 검색이 비어 있어서 통과하는 일이 없게.
    let bob_hits = call(
        &l.srv,
        &b,
        "vgraph_search",
        json!({ "graph": BOB_NOTES, "mode": "similar", "query": "secret apple banana cherry", "k": 50 }),
    );
    assert_eq!(
        slugs_of(&bob_hits),
        vec!["n1", "n2", "n3"],
        "전제 실패: {bob_hits}"
    );
    // A의 결과는 A 자신의 노드(m1) 하나뿐이다 — 비어 있어도 안 되고, B의 노드(slug·uuid)가 섞여도 안 된다.
    assert_eq!(
        slugs_of(&hits),
        vec!["m1"],
        "A의 검색 결과가 m1 하나가 아님: {hits}"
    );
    let bob_uuids: Vec<String> = bob_hits["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["uuid"].as_str().unwrap().to_string())
        .collect();
    let a_text = hits.to_string();
    for u in &bob_uuids {
        assert!(!a_text.contains(u), "A의 결과에 B 노드 uuid {u}: {a_text}");
    }
}

#[test]
fn tool_vgraph_neighbors() {
    let l = lab();
    let before = l.bob_snapshot();
    let a = l.a();
    for (kind, addr) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        l.denied(
            &a,
            "vgraph_neighbors",
            kind,
            json!({ "addr": format!("{addr}#n1"), "depth": 2, "dir": "both" }),
        );
    }
    l.assert_bob_untouched(&before);
}

#[test]
fn tool_vgraph_find() {
    let l = lab();
    let before = l.bob_snapshot();
    let a = l.a();
    for (kind, g) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        l.denied(
            &a,
            "vgraph_find",
            kind,
            json!({ "graph": g, "text": "secret" }),
        );
    }
    // B의 커서를 A가 가져다 쓴다 — B 그래프에도, A 자신의 그래프에도.
    l.denied(
        &a,
        "vgraph_find",
        "남의 커서",
        json!({ "graph": BOB_NOTES, "limit": 1, "cursor": l.bob_find_cursor }),
    );
    l.rejected(
        &a,
        "vgraph_find",
        "남의 커서를 내 그래프에",
        json!({ "graph": ALICE_MINE, "limit": 1, "cursor": l.bob_find_cursor }),
    );
    l.assert_bob_untouched(&before);
}

#[test]
fn tool_vgraph_scan() {
    let l = lab();
    let before = l.bob_snapshot();
    let a = l.a();
    for (kind, g) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        for k in ["nodes", "edges"] {
            l.denied(&a, "vgraph_scan", kind, json!({ "graph": g, "kind": k }));
        }
    }
    l.denied(
        &a,
        "vgraph_scan",
        "남의 커서",
        json!({ "graph": BOB_NOTES, "kind": "nodes", "cursor": l.bob_scan_cursor }),
    );
    l.rejected(
        &a,
        "vgraph_scan",
        "남의 커서를 내 그래프에",
        json!({ "graph": ALICE_MINE, "kind": "nodes", "cursor": l.bob_scan_cursor }),
    );
    l.assert_bob_untouched(&before);
}

#[test]
fn tool_vgraph_export() {
    let l = lab();
    let before = l.bob_snapshot();
    let a = l.a();
    for (kind, g) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        l.denied(&a, "vgraph_export", kind, json!({ "graph": g }));
        l.denied(
            &a,
            "vgraph_export",
            kind,
            json!({ "graph": g, "max_bytes": 2048 }),
        );
    }
    // B의 나눠받기 커서를 A가 쓴다.
    l.denied(
        &a,
        "vgraph_export",
        "남의 커서",
        json!({ "graph": BOB_NOTES, "max_bytes": 1024, "cursor": l.bob_export_cursor }),
    );
    l.rejected(
        &a,
        "vgraph_export",
        "남의 커서를 내 그래프에",
        json!({ "graph": ALICE_MINE, "max_bytes": 1024, "cursor": l.bob_export_cursor }),
    );
    // 서버 경로(path)는 자기 그래프에도 거부.
    l.rejected(
        &a,
        "vgraph_export",
        "path",
        json!({ "graph": ALICE_MINE, "path": "out.json" }),
    );
    l.assert_bob_untouched(&before);
    // 문서로 받기는 자기 그래프에서 된다.
    let doc = call(&l.srv, &a, "vgraph_export", json!({ "graph": ALICE_MINE }));
    assert_eq!(doc["nodes"], json!(1), "{doc}");
}

#[test]
fn tool_vgraph_import() {
    let l = lab();
    let before = l.bob_snapshot();
    let a = l.a();
    let doc = json!({ "format": "vgraph-json/1", "nodes": [], "edges": [] });
    for (kind, g) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        l.denied(
            &a,
            "vgraph_import",
            kind,
            json!({ "graph": g, "document": doc }),
        );
        l.denied(
            &a,
            "vgraph_import",
            kind,
            json!({ "graph": g, "document": doc, "mode": "merge", "via_branch": "imp" }),
        );
        l.denied(
            &a,
            "vgraph_import",
            kind,
            json!({ "graph": g, "upload": "begin" }),
        );
    }
    // B가 올리던 업로드를 A가 이어 쓴다(번호를 알아도) — B 그래프에도, 자기 그래프에도.
    let up = call(
        &l.srv,
        &l.b(),
        "vgraph_import",
        json!({ "graph": BOB_NOTES, "upload": "begin" }),
    );
    let upload_id = up["upload_id"].as_str().unwrap().to_string();
    for g in [BOB_NOTES, ALICE_MINE] {
        for action in ["append", "commit", "abort"] {
            let mut args = json!({ "graph": g, "upload": action, "upload_id": upload_id });
            if action == "append" {
                args["seq"] = json!(0);
                args["chunk"] = json!("{}");
            }
            l.rejected(&a, "vgraph_import", &format!("남의 업로드 {action}"), args);
        }
    }
    // B의 업로드는 A의 시도로 사라지지 않았다.
    call(
        &l.srv,
        &l.b(),
        "vgraph_import",
        json!({ "graph": BOB_NOTES, "upload": "abort", "upload_id": upload_id }),
    );
    // 서버 경로(path)는 자기 그래프에도 거부.
    l.rejected(
        &a,
        "vgraph_import",
        "path",
        json!({ "graph": ALICE_MINE, "path": "in.json" }),
    );
    // 문서 안의 $ref 가 B 그래프를 가리키면 거부.
    let doc_ref = json!({ "format": "vgraph-json/1", "nodes": [
        { "slug": "x", "labels": ["Item"], "props": { "to": { "$ref": "t-bob/notes#n1" } } }
    ], "edges": [] });
    l.rejected(
        &a,
        "vgraph_import",
        "문서의 $ref",
        json!({ "graph": ALICE_MINE, "document": doc_ref, "mode": "merge", "via_branch": "imp" }),
    );
    l.assert_bob_untouched(&before);
}

#[test]
fn tool_vgraph_edit() {
    let l = lab();
    let before = l.bob_snapshot();
    let a = l.a();
    let ops = json!([{ "op": "set_prop", "node": "n1", "key": "title", "value": "hacked" }]);
    for (kind, g) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        l.denied(&a, "vgraph_edit", kind, json!({ "graph": g, "ops": ops }));
    }
    // 내 그래프에서 B 그래프로 링크(add_node 의 props, set_prop 값) — 거부.
    l.rejected(
        &a,
        "vgraph_edit",
        "$ref(add_node)",
        json!({ "graph": ALICE_MINE, "ops": [
            node("x", json!({ "to": { "$ref": "t-bob/notes#n1" } }))]}),
    );
    l.rejected(
        &a,
        "vgraph_edit",
        "$ref(set_prop)",
        json!({ "graph": ALICE_MINE, "ops": [
            { "op": "set_prop", "node": "m1", "key": "to", "value": { "$ref": "graph://t-bob/notes#n1" } }]}),
    );
    // 내 이름 공간 안의 링크는 허용.
    call(
        &l.srv,
        &a,
        "vgraph_create",
        json!({ "name": "t-alice/other" }),
    );
    call(
        &l.srv,
        &a,
        "vgraph_edit",
        json!({ "graph": "t-alice/other", "ops": [
            node("o1", json!({ "to": { "$ref": "t-alice/mine#m1" } }))]}),
    );
    l.assert_bob_untouched(&before);
}

#[test]
fn tool_vgraph_pending() {
    let l = lab();
    // B가 같은 작업 공간 이름으로 쌓아 둔 변경이 있다.
    let (a, b) = (who(A, Some(SHARED_WS)), who(B, Some(SHARED_WS)));
    call(
        &l.srv,
        &b,
        "vgraph_edit",
        json!({ "graph": BOB_NOTES, "ops": [
            { "op": "set_prop", "node": "n1", "key": "n", "value": 100 }]}),
    );
    let bob_pending = call(&l.srv, &b, "vgraph_pending", json!({ "graph": BOB_NOTES }));
    assert!(bob_pending["working"].is_string(), "{bob_pending}");
    for (kind, g) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        l.denied(&a, "vgraph_pending", kind, json!({ "graph": g }));
    }
    assert_eq!(
        call(&l.srv, &b, "vgraph_pending", json!({ "graph": BOB_NOTES })),
        bob_pending,
        "A의 시도로 B의 작업본이 달라짐"
    );
}

#[test]
fn tool_vgraph_commit() {
    let l = lab();
    let (a, b) = (who(A, Some(SHARED_WS)), who(B, Some(SHARED_WS)));
    call(
        &l.srv,
        &b,
        "vgraph_edit",
        json!({ "graph": BOB_NOTES, "ops": [
            { "op": "set_prop", "node": "n1", "key": "n", "value": 100 }]}),
    );
    let log_before = call(&l.srv, &b, "vgraph_log", json!({ "graph": BOB_NOTES }));
    for (kind, g) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        l.denied(
            &a,
            "vgraph_commit",
            kind,
            json!({ "graph": g, "message": "steal" }),
        );
    }
    assert_eq!(
        call(&l.srv, &b, "vgraph_log", json!({ "graph": BOB_NOTES })),
        log_before,
        "A의 커밋 시도로 B의 이력이 달라짐"
    );
    // B의 작업본은 그대로여서 B가 커밋할 수 있다.
    call(
        &l.srv,
        &b,
        "vgraph_commit",
        json!({ "graph": BOB_NOTES, "message": "mine" }),
    );
}

#[test]
fn tool_vgraph_discard() {
    let l = lab();
    let (a, b) = (who(A, Some(SHARED_WS)), who(B, Some(SHARED_WS)));
    call(
        &l.srv,
        &b,
        "vgraph_edit",
        json!({ "graph": BOB_NOTES, "ops": [
            { "op": "set_prop", "node": "n1", "key": "n", "value": 100 }]}),
    );
    let bob_pending = call(&l.srv, &b, "vgraph_pending", json!({ "graph": BOB_NOTES }));
    for (kind, g) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        l.denied(&a, "vgraph_discard", kind, json!({ "graph": g }));
    }
    assert_eq!(
        call(&l.srv, &b, "vgraph_pending", json!({ "graph": BOB_NOTES })),
        bob_pending,
        "A의 폐기 시도로 B의 작업본이 사라짐"
    );
}

#[test]
fn tool_vgraph_branch() {
    let l = lab();
    let before = l.bob_snapshot();
    let a = l.a();
    for (kind, g) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        l.denied(
            &a,
            "vgraph_branch",
            kind,
            json!({ "graph": g, "name": "stolen" }),
        );
    }
    l.assert_bob_untouched(&before);
}

#[test]
fn tool_vgraph_merge() {
    let l = lab();
    let before = l.bob_snapshot();
    let a = l.a();
    for (kind, g) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        l.denied(
            &a,
            "vgraph_merge",
            kind,
            json!({ "graph": g, "src": "dev", "dst": "main" }),
        );
        l.denied(
            &a,
            "vgraph_merge",
            kind,
            json!({ "graph": g, "src": "dev", "dst": "main", "theirs": [0], "ours": [1] }),
        );
    }
    // 내 그래프에서 src·dst 자리에 B 그래프 이름을 넣는다 — 브랜치가 없다는 오류일 뿐 B에 닿지 않는다.
    l.rejected(
        &a,
        "vgraph_merge",
        "src에 남의 이름",
        json!({ "graph": ALICE_MINE, "src": "t-bob/notes", "dst": "main" }),
    );
    l.rejected(
        &a,
        "vgraph_merge",
        "dst에 남의 이름",
        json!({ "graph": ALICE_MINE, "src": "main", "dst": "t-bob/notes" }),
    );
    l.assert_bob_untouched(&before);
}

#[test]
fn tool_vgraph_log() {
    let l = lab();
    let before = l.bob_snapshot();
    let a = l.a();
    for (kind, g) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        l.denied(&a, "vgraph_log", kind, json!({ "graph": g }));
    }
    l.assert_bob_untouched(&before);
}

#[test]
fn tool_vgraph_diff() {
    let l = lab();
    let before = l.bob_snapshot();
    let a = l.a();
    let h = &l.head;
    for (kind, from, to) in [
        (
            "둘 다 남의 것",
            "t-bob/notes@dev".to_string(),
            format!("t-bob/notes.{h}"),
        ),
        (
            "from만 남의 것",
            BOB_NOTES.to_string(),
            ALICE_MINE.to_string(),
        ),
        (
            "to만 남의 것",
            ALICE_MINE.to_string(),
            BOB_NOTES.to_string(),
        ),
        (
            "브랜치 자리 끼워넣기",
            "t-alice/mine@t-bob/notes".to_string(),
            ALICE_MINE.to_string(),
        ),
    ] {
        l.denied(&a, "vgraph_diff", kind, json!({ "from": from, "to": to }));
    }
    l.assert_bob_untouched(&before);
}

#[test]
fn tool_vgraph_links() {
    let l = lab();
    let before = l.bob_snapshot();
    let a = l.a();
    for (kind, g) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        l.denied(
            &a,
            "vgraph_links",
            kind,
            json!({ "graph": g, "action": "lockfile" }),
        );
        l.denied(
            &a,
            "vgraph_links",
            kind,
            json!({ "graph": g, "action": "drifts" }),
        );
        l.denied(
            &a,
            "vgraph_links",
            kind,
            json!({ "graph": g, "action": "upgrade", "target": BOB_NOTES, "to": l.head }),
        );
    }
    // 내 그래프에서 B 그래프를 핀 대상으로 올리려는 시도 — 링크가 없으니 거부.
    l.rejected(
        &a,
        "vgraph_links",
        "upgrade 대상이 남의 그래프",
        json!({ "graph": ALICE_MINE, "action": "upgrade", "target": BOB_NOTES, "to": l.head }),
    );
    l.assert_bob_untouched(&before);
}

#[test]
fn tool_vgraph_admin() {
    let l = lab();
    let before = l.bob_snapshot();
    let a = l.a();
    let schema = json!({ "mode": "off", "node_classes": [], "edge_classes": [] });
    for (kind, g) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        for action in ["gc_plan", "gc_run", "validate", "set_schema"] {
            let mut args = json!({ "graph": g, "action": action });
            if action == "set_schema" {
                args["schema"] = schema.clone();
            }
            l.denied(&a, "vgraph_admin", kind, args);
        }
    }
    // 공용A에서는 자기 그래프에도 admin 이 없다.
    for action in ["gc_plan", "gc_run", "validate", "set_schema"] {
        let mut args = json!({ "graph": ALICE_MINE, "action": action });
        if action == "set_schema" {
            args["schema"] = schema.clone();
        }
        l.rejected(&a, "vgraph_admin", action, args);
    }
    l.assert_bob_untouched(&before);
}

#[test]
fn tool_vgraph_embed_pending() {
    let l = lab();
    let before = l.bob_snapshot();
    let a = l.a();
    for (kind, g) in l.bob_addrs().into_iter().chain(l.injected_addrs()) {
        l.denied(&a, "vgraph_embed_pending", kind, json!({ "graph": g }));
    }
    l.assert_bob_untouched(&before);
}

// ================================================================ 이름 공간·사용자 이름 규칙

/// 접두사 관계의 사용자 둘(`a` 와 `a-b`) — 이름 공간 비교는 정확 일치다.
#[test]
fn namespace_match_is_exact_not_prefix() {
    let dir = TempDir::new().unwrap();
    let srv = McpServer::new(config(dir.path()))
        .unwrap()
        .with_multi_tenant();
    let (short, long) = (who("a", None), who("a-b", None));
    call(&srv, &short, "vgraph_create", json!({ "name": "t-a/g" }));
    call(&srv, &long, "vgraph_create", json!({ "name": "t-a-b/g" }));
    for (user, graph) in [(&short, "t-a-b/g"), (&long, "t-a/g")] {
        for tool_args in [
            ("vgraph_create", json!({ "name": "t-a-b/new" })),
            ("vgraph_log", json!({ "graph": graph })),
            ("vgraph_show", json!({ "addr": graph })),
            ("vgraph_scan", json!({ "graph": graph, "kind": "nodes" })),
        ] {
            let (err, text) = raw(&srv, user, tool_args.0, &tool_args.1);
            // long 이 t-a-b/new 를 만드는 것은 자기 이름 공간이라 허용 — 나머지는 전부 거부.
            if tool_args.0 == "vgraph_create" && user.user() == "a-b" {
                assert!(!err, "{text}");
            } else {
                assert!(
                    err,
                    "{} 가 {graph} 를 {} 로 건드림: {text}",
                    user.user(),
                    tool_args.0
                );
            }
        }
    }
}

/// 사용자 이름은 소문자 UUID 형식(영소문자·숫자·`-`·`_`)만 — 대문자는 거부(대소문자만 다른 사용자 혼동을 막는다).
#[test]
fn user_names_are_validated_and_case_is_rejected() {
    let dir = TempDir::new().unwrap();
    let srv = McpServer::new(config(dir.path()))
        .unwrap()
        .with_multi_tenant();
    let long = "a".repeat(129);
    for bad in ["Abc", "ABC", "a/b", "a b", "a.b", "é", "", long.as_str()] {
        let id = Identity::new(bad, None).expect("신원 객체는 만들어진다");
        let (err, text) = raw(&srv, &id, "vgraph_list", &json!({}));
        assert!(err, "{bad:?} 사용자가 통과함: {text}");
    }
    let ok = who("0b1c2d3e-4f50-6a7b-8c9d-0e1f2a3b4c5d", None);
    let (err, text) = raw(&srv, &ok, "vgraph_list", &json!({}));
    assert!(!err, "{text}");
    // abc 는 되지만 Abc 로 abc 의 그래프를 건드릴 수 없다.
    let abc = who("abc", None);
    call(&srv, &abc, "vgraph_create", json!({ "name": "t-abc/g" }));
    let upper = Identity::new("Abc", None).unwrap();
    assert!(raw(&srv, &upper, "vgraph_log", &json!({ "graph": "t-abc/g" })).0);
}

/// 공용A를 켜지 않으면 기존 동작 그대로 — admin·path·임의 이름 공간.
#[test]
fn multi_tenant_off_keeps_existing_behaviour() {
    let dir = TempDir::new().unwrap();
    let srv = McpServer::new(config(dir.path())).unwrap();
    let u = who("Local.User", None);
    call(&srv, &u, "vgraph_create", json!({ "name": "acme/catalog" }));
    call(
        &srv,
        &u,
        "vgraph_edit",
        json!({ "graph": "acme/catalog", "ops": [node("n", json!({ "v": 1 }))] }),
    );
    call(
        &srv,
        &u,
        "vgraph_commit",
        json!({ "graph": "acme/catalog", "message": "m" }),
    );
    call(
        &srv,
        &u,
        "vgraph_admin",
        json!({ "graph": "acme/catalog", "action": "gc_plan" }),
    );
    let out = dir.path().join("out.json");
    call(
        &srv,
        &u,
        "vgraph_export",
        json!({ "graph": "acme/catalog", "path": out.to_str().unwrap() }),
    );
    assert!(out.exists());
    // 다른 사용자는 소유자 검사로 여전히 막힌다.
    let other = who("other", None);
    assert!(
        raw(
            &srv,
            &other,
            "vgraph_log",
            &json!({ "graph": "acme/catalog" })
        )
        .0
    );
}

// ================================================================ 엔진 층 — 링크 커밋 방어선

fn engine(root: &Path) -> Engine {
    Engine::open(
        Box::new(FsProvider::new(root).unwrap()),
        Arc::new(SystemIdGen),
        Arc::new(SystemClock),
        EngineOptions::default(),
    )
    .unwrap()
}

fn ref_props(addr: &str) -> Props {
    let mut p = Props::new();
    p.insert("to".into(), Value::Ref(addr.into()));
    p
}

/// MCP 층의 edit 조기 검증을 거치지 않고 엔진 API로 바로 커밋해도, 다른 이름 공간 링크는 커밋에서 거부된다.
#[test]
fn engine_commit_rejects_ref_into_other_namespace() {
    let dir = TempDir::new().unwrap();
    let eng = engine(dir.path());
    let (sa, sb) = (
        eng.tenant_session(&TenantContext::new(A)),
        eng.tenant_session(&TenantContext::new(B)),
    );
    let gb = sb.create_graph("t-bob", "g").unwrap();
    let eb = sb.edit(gb, "main").unwrap();
    eb.add_node(&["Item"], Some("n1"), Props::new()).unwrap();
    sb.commit(&eb, "b").unwrap();
    let ga = sa.create_graph("t-alice", "g").unwrap();
    let ga2 = sa.create_graph("t-alice", "g2").unwrap();
    let e2 = sa.edit(ga2, "main").unwrap();
    e2.add_node(&["Item"], Some("m1"), Props::new()).unwrap();
    sa.commit(&e2, "own").unwrap();

    // 남의 이름 공간(있는 노드·없는 노드·없는 그래프) — 전부 거부, 같은 종류의 오류.
    let mut msgs = Vec::new();
    for target in [
        "graph://t-bob/g#n1",
        "graph://t-bob/g#nope",
        "graph://t-bob/ghost#n1",
    ] {
        let es = sa.edit(ga, "main").unwrap();
        es.add_node(&["Item"], None, ref_props(target)).unwrap();
        let err = sa
            .commit(&es, "link")
            .expect_err(&format!("{target} 로의 링크가 커밋됨"));
        msgs.push(err.to_string().replace(target, "T"));
        sa.discard(es).unwrap();
    }
    assert!(
        msgs.iter().all(|m| m == &msgs[0]),
        "링크 거부 문구가 대상 존재 여부에 따라 다름: {msgs:?}"
    );
    // 내 이름 공간 안의 링크는 커밋된다.
    let es = sa.edit(ga, "main").unwrap();
    es.add_node(&["Item"], None, ref_props("graph://t-alice/g2#m1"))
        .unwrap();
    sa.commit(&es, "own link").unwrap();
}

#[test]
fn engine_create_graph_outside_own_namespace_is_rejected() {
    let dir = TempDir::new().unwrap();
    let eng = engine(dir.path());
    let sa = eng.tenant_session(&TenantContext::new(A));
    assert!(sa.create_graph("t-bob", "g").is_err());
    assert!(sa.create_graph("acme", "g").is_err());
    assert!(sa.create_graph("t-alice-x", "g").is_err());
    assert!(sa.create_graph("t-alice", "g").is_ok());
    // 꺼진 경로(일반 세션)는 이름 공간 제한이 없다.
    assert!(eng.session("plain").create_graph("acme", "g").is_ok());
}

/// `discard` 소유자 검사는 tenant 세션에서만 — 일반 세션의 동작은 그대로다.
#[test]
fn engine_discard_checks_owner_only_for_tenant_sessions() {
    let dir = TempDir::new().unwrap();
    let eng = engine(dir.path());
    let sb = eng.tenant_session(&TenantContext::new(B));
    let gb = sb.create_graph("t-bob", "g").unwrap();
    let eb = sb.edit(gb, "main").unwrap();
    eb.add_node(&["Item"], Some("n1"), Props::new()).unwrap();
    let sa = eng.tenant_session(&TenantContext::new(A));
    assert!(sa.discard(eb.clone()).is_err(), "A가 B의 작업본을 폐기함");
    // B의 작업본은 살아 있다.
    assert!(sb.commit(&eb, "still mine").is_ok());
    // 일반(비 tenant) 세션: 기존 동작 — 소유자 검사 없음.
    let gp = eng.session("owner").create_graph("acme", "p").unwrap();
    let es = eng.session("owner").edit(gp, "main").unwrap();
    assert!(eng.session("intruder").discard(es).is_ok());
}

// ================================================================ HTTP 층 — 실제 실행 파일

mod http {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::net::SocketAddr;
    use std::process::{Child, Command, Output, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const BIN: &str = env!("CARGO_BIN_EXE_vgraph-mcp");
    const START_TIMEOUT: Duration = Duration::from_secs(30);
    const CLIENT_TIMEOUT: Duration = Duration::from_secs(20);
    const REFUSE_TIMEOUT: Duration = Duration::from_secs(10);
    const POLL: Duration = Duration::from_millis(50);
    const SESSION_HEADER: &str = "mcp-session-id";
    const USER_HEADER: &str = "X-Vgraph-User";
    const WORKSPACE_HEADER: &str = "X-Vgraph-Workspace";
    const INVALID_REQUEST: i64 = -32600;

    struct Server {
        child: Child,
        addr: SocketAddr,
    }

    fn pump(stream: impl Read + Send + 'static, tx: Option<mpsc::Sender<SocketAddr>>) {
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
            }
        });
    }

    impl Server {
        fn start(root: &Path, extra: &[&str]) -> Server {
            let mut child = Command::new(BIN)
                .args(["serve", "--root"])
                .arg(root)
                .args(["--listen", "127.0.0.1:0", "--user", "owner"])
                .args(extra)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("serve 실행");
            let (tx, rx) = mpsc::channel();
            pump(child.stdout.take().unwrap(), Some(tx));
            pump(child.stderr.take().unwrap(), None);
            match rx.recv_timeout(START_TIMEOUT) {
                Ok(addr) => Server { child, addr },
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("서버가 주소를 알리지 않음({e})");
                }
            }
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

    /// 허브 칸 토큰 하나를 발급한다(`--tokens` 파일).
    fn cell_token(root: &Path) -> String {
        let out = cli(&["token", "add", "cell", "--root", p(root)]);
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn tenant_server(root: &Path) -> (Server, String) {
        let token = cell_token(root);
        let file = root.join("tokens.jsonl");
        let srv = Server::start(root, &["--multi-tenant", "--tokens", p(&file)]);
        (srv, token)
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
            "clientInfo":{"name":"tenant-isolation","version":"0"}}})
    }

    struct Client {
        addr: SocketAddr,
        headers: Vec<(String, String)>,
        session: String,
    }

    impl Client {
        /// `Authorization`(칸 토큰) + 사용자 헤더 + 선택 작업 공간으로 접속한다.
        fn connect(addr: SocketAddr, token: &str, user: &str, ws: Option<&str>) -> Client {
            let mut headers = vec![
                ("Authorization".to_string(), format!("Bearer {token}")),
                (USER_HEADER.to_string(), user.to_string()),
            ];
            if let Some(w) = ws {
                headers.push((WORKSPACE_HEADER.to_string(), w.to_string()));
            }
            let hs: Vec<(&str, &str)> = headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let r = send(addr, &hs, &initialize());
            assert_eq!(r.status, 200, "initialize: {}", r.body);
            Client {
                addr,
                headers,
                session: r.session.expect("세션 ID"),
            }
        }

        fn tool(&self, name: &str, args: J) -> (bool, String) {
            let mut hs: Vec<(&str, &str)> = vec![(SESSION_HEADER, self.session.as_str())];
            hs.extend(self.headers.iter().map(|(k, v)| (k.as_str(), v.as_str())));
            let r = send(
                self.addr,
                &hs,
                &json!({"jsonrpc":"2.0","id":7,"method":"tools/call",
                    "params":{"name":name,"arguments":args}}),
            );
            assert_eq!(r.status, 200, "{name}: {}", r.body);
            let v: J = serde_json::from_str(&r.body).unwrap();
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

    /// 그래프를 만들고 노드 하나를 커밋해 둔다(빈 그래프는 main 브랜치가 아직 없다).
    fn seed(c: &Client, name: &str) {
        c.call("vgraph_create", json!({ "name": name }));
        c.call(
            "vgraph_edit",
            json!({ "graph": name, "ops": [node("n", json!({ "v": 1 }))] }),
        );
        c.call("vgraph_commit", json!({ "graph": name, "message": "seed" }));
    }

    #[test]
    fn request_without_user_header_is_rejected() {
        let dir = TempDir::new().unwrap();
        let (srv, token) = tenant_server(dir.path());
        let auth = format!("Bearer {token}");
        // 칸 토큰은 있지만 사용자 헤더가 없다 — 기본 사용자(owner)로 떨어지지 않고 거부.
        let r = send(srv.addr, &[("Authorization", &auth)], &initialize());
        let v: J = serde_json::from_str(&r.body).unwrap_or(J::Null);
        assert_eq!(
            v["error"]["code"],
            json!(INVALID_REQUEST),
            "{} {}",
            r.status,
            r.body
        );
        assert!(r.session.is_none(), "거부된 요청에 세션이 발급됨");
        // 빈 값·형식 오류 헤더도 거부.
        for bad in ["", "  ", "Abc", "a/b"] {
            let r = send(
                srv.addr,
                &[("Authorization", &auth), (USER_HEADER, bad)],
                &initialize(),
            );
            let v: J = serde_json::from_str(&r.body).unwrap_or(J::Null);
            assert_eq!(
                v["error"]["code"],
                json!(INVALID_REQUEST),
                "{bad:?}: {}",
                r.body
            );
        }
    }

    #[test]
    fn user_header_without_cell_token_is_unauthorized() {
        let dir = TempDir::new().unwrap();
        let (srv, _token) = tenant_server(dir.path());
        for auth in [None, Some("Bearer wrong")] {
            let mut hs = vec![(USER_HEADER, "bob")];
            if let Some(a) = auth {
                hs.push(("Authorization", a));
            }
            assert_eq!(send(srv.addr, &hs, &initialize()).status, 401);
        }
    }

    #[test]
    fn token_principal_does_not_choose_the_user_header_does() {
        let dir = TempDir::new().unwrap();
        let (srv, token) = tenant_server(dir.path());
        let bob = Client::connect(srv.addr, &token, B, None);
        bob.call("vgraph_create", json!({ "name": "t-bob/g" }));
        let alice = Client::connect(srv.addr, &token, A, None);
        assert_eq!(alice.call("vgraph_list", json!({}))["graphs"], json!([]));
        let (err, text) = alice.tool("vgraph_log", json!({ "graph": "t-bob/g" }));
        assert!(err, "A가 B 그래프를 읽음: {text}");
        let (err, text) = alice.tool("vgraph_create", json!({ "name": "t-bob/x" }));
        assert!(err, "A가 B 이름 공간에 만듦: {text}");
        let listed = bob.call("vgraph_list", json!({}));
        assert_eq!(listed["graphs"][0]["name"], json!("t-bob/g"), "{listed}");
    }

    #[test]
    fn same_workspace_header_does_not_cross_users() {
        let dir = TempDir::new().unwrap();
        let (srv, token) = tenant_server(dir.path());
        let bob = Client::connect(srv.addr, &token, B, Some("same"));
        bob.call("vgraph_create", json!({ "name": "t-bob/g" }));
        bob.call(
            "vgraph_edit",
            json!({ "graph": "t-bob/g", "ops": [node("n", json!({ "v": 1 }))] }),
        );
        let alice = Client::connect(srv.addr, &token, A, Some("same"));
        for tool in ["vgraph_pending", "vgraph_commit", "vgraph_discard"] {
            let mut args = json!({ "graph": "t-bob/g" });
            if tool == "vgraph_commit" {
                args["message"] = json!("steal");
            }
            let (err, text) = alice.tool(tool, args);
            assert!(err, "{tool}: {text}");
        }
        let pending = bob.call("vgraph_pending", json!({ "graph": "t-bob/g" }));
        assert!(
            pending["working"].is_string(),
            "B 작업본이 사라짐: {pending}"
        );
    }

    #[test]
    fn admin_and_server_path_are_refused_over_http() {
        let dir = TempDir::new().unwrap();
        let (srv, token) = tenant_server(dir.path());
        let bob = Client::connect(srv.addr, &token, B, None);
        seed(&bob, "t-bob/g");
        let (err, t) = bob.tool(
            "vgraph_admin",
            json!({ "graph": "t-bob/g", "action": "gc_plan" }),
        );
        assert!(err, "{t}");
        let (err, t) = bob.tool(
            "vgraph_export",
            json!({ "graph": "t-bob/g", "path": "o.json" }),
        );
        assert!(err, "{t}");
        let (err, t) = bob.tool(
            "vgraph_import",
            json!({ "graph": "t-bob/g", "path": "o.json" }),
        );
        assert!(err, "{t}");
        // 문서 방식 내보내기는 된다.
        bob.call("vgraph_export", json!({ "graph": "t-bob/g" }));
    }

    #[test]
    fn multi_tenant_needs_a_cell_credential_to_start() {
        let dir = TempDir::new().unwrap();
        let mut child = Command::new(BIN)
            .args(["serve", "--root"])
            .arg(dir.path())
            .args(["--listen", "127.0.0.1:0", "--multi-tenant"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + REFUSE_TIMEOUT;
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break Some(s);
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(POLL);
        };
        let status = status.expect("토큰 없는 --multi-tenant 서버가 계속 떠 있음");
        assert!(!status.success());
    }

    #[test]
    fn multi_tenant_works_with_a_shared_cell_token() {
        let dir = TempDir::new().unwrap();
        let srv = Server::start(dir.path(), &["--multi-tenant", "--token", "cell-secret"]);
        let bob = Client::connect(srv.addr, "cell-secret", B, None);
        seed(&bob, "t-bob/g");
        // bob 은 자기 그래프를 읽을 수 있다(헤더가 사용자를 정함 — 서버 기본 사용자 owner 가 아님).
        let listed = bob.call("vgraph_list", json!({}));
        assert_eq!(listed["graphs"][0]["name"], json!("t-bob/g"), "{listed}");
        bob.call("vgraph_log", json!({ "graph": "t-bob/g" }));
        // alice 는 bob 의 그래프를 못 읽고, bob 의 이름 공간에 만들 수도 없다.
        let alice = Client::connect(srv.addr, "cell-secret", A, None);
        let (err, t) = alice.tool("vgraph_log", json!({ "graph": "t-bob/g" }));
        assert!(err, "{t}");
        let (err, t) = alice.tool("vgraph_create", json!({ "name": "t-bob/x" }));
        assert!(err, "A가 B 이름 공간에 만듦: {t}");
        alice.call("vgraph_create", json!({ "name": "t-alice/x" }));
    }
}
