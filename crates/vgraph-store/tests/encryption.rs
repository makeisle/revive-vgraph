//! 저장 암호화(고객별 데이터 키) — 저장소 층 시험.
//!
//! 모킹 없음: 실제 SQLite(키를 건 SQLCipher) 파일을 임시 폴더에 만들고 디스크 바이트를 직접 읽어 확인한다.
//! 암호화가 필요한 시험은 `sqlcipher` 기능을 켠 빌드(`--features sqlcipher`)에서만 실행되고, 꺼진 빌드에서는
//! 반대 성질(키를 주면 평문으로 저장하지 않고 거부)을 확인하는 시험이 대신 돈다 — 두 빌드를 모두 돌려야
//! 모든 시험이 한 번씩 실행된다.

use base64::Engine as _;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use vgraph_core::canon::sha256;
use vgraph_store::sqlite::{
    DataKey, DataKeyError, SqliteBackend, DATA_KEY_LEN, ENCRYPTION_AVAILABLE,
};
use vgraph_store::*;

/// 디스크 어디에도 나오면 안 되는 고유 문자열(그래프 내용 대역).
const MARKER: &[u8] = b"VH2-PLAINTEXT-MARKER-7f3a9c";
const SQLITE_HEADER: &[u8] = b"SQLite format 3\0";

fn temp() -> (TempDir, PathBuf) {
    let d = TempDir::new().unwrap();
    let p = d.path().join("g.db");
    (d, p)
}

fn key(fill: u8) -> DataKey {
    DataKey::from_bytes([fill; DATA_KEY_LEN])
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// 그래프 파일 한 벌(`g.db`·`g.db-wal`·`g.db-shm`)의 이름과 바이트.
fn files_of(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().to_string();
        out.push((name, fs::read(e.path()).unwrap()));
    }
    out.sort();
    out
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// 마커를 담은 블롭과 마커를 이름에 담은 ref 하나를 쓴다.
fn write_marker(b: &SqliteBackend) {
    b.put_blob(&sha256(MARKER), MARKER).unwrap();
    b.cas_ref("main", None, &sha256(MARKER)).unwrap();
}

// ---------------------------------------------------------------- 키 읽기 (빌드와 무관)

#[test]
fn data_key_parses_standard_padded_base64_of_32_bytes() {
    let raw = [7u8; DATA_KEY_LEN];
    let parsed = DataKey::from_base64(&b64(&raw)).expect("정상 키");
    assert_eq!(
        parsed,
        DataKey::from_bytes(raw),
        "읽은 키가 원래 바이트와 같아야 한다"
    );
    // 다른 바이트는 다른 키다.
    assert_ne!(parsed, key(8));
}

#[test]
fn data_key_rejects_wrong_length_alphabet_padding_and_whitespace() {
    let good = b64(&[1u8; DATA_KEY_LEN]);
    let urlsafe = base64::engine::general_purpose::URL_SAFE.encode([0xfbu8; DATA_KEY_LEN]);
    assert!(
        urlsafe.contains('-') || urlsafe.contains('_'),
        "시험 전제: URL-safe 문자가 있어야 한다"
    );
    let cases: Vec<(&str, String)> = vec![
        ("31바이트", b64(&[1u8; 31])),
        ("33바이트", b64(&[1u8; 33])),
        ("0바이트", String::new()),
        ("패딩 없음", good.trim_end_matches('=').to_string()),
        ("URL-safe 문자", urlsafe),
        ("base64가 아님", "!!!!".repeat(11)),
        ("앞 공백", format!(" {good}")),
        ("뒤 줄바꿈", format!("{good}\n")),
        ("중간 공백", format!("{} {}", &good[..20], &good[20..])),
        ("NUL 포함", format!("{}\0", good)),
        ("키 두 개 이어붙임", format!("{good}{good}")),
    ];
    for (what, raw) in cases {
        assert_eq!(
            DataKey::from_base64(&raw).err(),
            Some(DataKeyError::Malformed),
            "{what}: 거부돼야 한다 (입력 길이 {})",
            raw.len()
        );
    }
}

#[test]
fn data_key_errors_and_debug_never_contain_the_input() {
    let good = b64(&[0xabu8; DATA_KEY_LEN]);
    // 한 글자만 깨뜨린 값이 오류 문구에 그대로 되돌아 나오면 안 된다.
    let broken = format!("{}!", &good[..good.len() - 1]);
    let err = DataKey::from_base64(&broken).unwrap_err();
    let shown = format!("{err} | {err:?}");
    assert!(
        !shown.contains(&good[..8]),
        "오류에 입력 조각이 있음: {shown}"
    );

    let k = DataKey::from_base64(&good).expect("정상 키");
    let dbg = format!("{k:?}");
    assert_eq!(dbg, "DataKey(<redacted>)");
    assert!(!dbg.contains(&good[..8]));
    let cs = format!("{:?}", k.check());
    assert_eq!(cs, "KeyCheck(<redacted>)");
}

#[test]
fn key_check_tells_keys_apart_and_is_stable() {
    assert!(key(1).check() == key(1).check(), "같은 키는 같은 검증값");
    assert!(key(1).check() != key(2).check(), "다른 키는 다른 검증값");
    // 키 한 바이트만 달라도 다르다 (영(0) 검증값 껍데기로는 통과할 수 없다).
    let mut a = [5u8; DATA_KEY_LEN];
    let b = a;
    a[31] ^= 1;
    assert!(DataKey::from_bytes(a).check() != DataKey::from_bytes(b).check());
}

// ---------------------------------------------------------------- 키 없는 열기 (이전 동작)

#[test]
fn open_without_key_is_plain_as_before() {
    let (d, p) = temp();
    {
        let b = SqliteBackend::open_keyed(&p, None).unwrap();
        write_marker(&b);
        assert_eq!(
            b.get_blob(&sha256(MARKER)).unwrap().as_deref(),
            Some(MARKER)
        );
    }
    let files = files_of(d.path());
    let main = files.iter().find(|(n, _)| n == "g.db").expect("g.db");
    assert!(
        main.1.starts_with(SQLITE_HEADER),
        "키 없는 파일은 평문 SQLite 형식 그대로"
    );
    assert!(
        files.iter().any(|(_, bytes)| contains(bytes, MARKER)),
        "키 없는 파일에는 내용이 평문으로 있다(기존 데이터 호환)"
    );
    // 이전 진입점 `open`과 같은 파일을 연다.
    let b = SqliteBackend::open(&p).unwrap();
    assert!(b.has_blob(&sha256(MARKER)).unwrap());
    assert_eq!(
        b.temp_store_mode().unwrap(),
        0,
        "키 없는 연결의 임시 저장 방식은 이전 그대로(기본값)"
    );
}

// ---------------------------------------------------------------- sqlcipher 꺼진 빌드

#[test]
fn encryption_available_matches_the_build() {
    assert_eq!(ENCRYPTION_AVAILABLE, cfg!(feature = "sqlcipher"));
}

#[test]
fn keyed_open_without_sqlcipher_is_refused_and_creates_no_file() {
    if ENCRYPTION_AVAILABLE {
        return; // 켜진 빌드에서는 해당 없음 — 아래 암호화 시험이 대신 돈다
    }
    let (d, p) = temp();
    let err = SqliteBackend::open_keyed(&p, Some(&key(9))).err();
    assert!(
        err.is_some(),
        "키를 받았는데 평문으로 열었다 — 조용한 평문 저장"
    );
    assert!(!p.exists(), "거부했는데 파일이 만들어졌다");
    assert!(files_of(d.path()).is_empty());
}

// ---------------------------------------------------------------- sqlcipher 켜진 빌드

#[test]
fn encrypted_files_hold_no_plaintext_even_in_the_wal() {
    if !ENCRYPTION_AVAILABLE {
        return;
    }
    let (d, p) = temp();
    let b = SqliteBackend::open_keyed(&p, Some(&key(3))).unwrap();
    write_marker(&b);
    // 연결이 열려 있는 동안(쓰기 내용이 -wal에 있을 수 있는 때)과 닫은 뒤 모두 본다.
    let open_files = files_of(d.path());
    assert!(
        open_files.iter().any(|(n, _)| n == "g.db"),
        "시험 전제: g.db가 있어야 한다"
    );
    for (name, bytes) in &open_files {
        assert!(
            !contains(bytes, MARKER),
            "[열린 동안] {name}에 평문 마커가 있음"
        );
        if name == "g.db" {
            assert!(
                !bytes.starts_with(SQLITE_HEADER),
                "[열린 동안] 평문 SQLite 머리말이 있음"
            );
        }
    }
    drop(b);
    for (name, bytes) in files_of(d.path()) {
        assert!(
            !contains(&bytes, MARKER),
            "[닫은 뒤] {name}에 평문 마커가 있음"
        );
        assert!(
            !contains(&bytes, b"CREATE TABLE") && !contains(&bytes, b"blobs"),
            "[닫은 뒤] {name}에 스키마 글자가 있음"
        );
    }
}

#[test]
fn same_key_reopens_and_reads_back() {
    if !ENCRYPTION_AVAILABLE {
        return;
    }
    let (_d, p) = temp();
    {
        let b = SqliteBackend::open_keyed(&p, Some(&key(4))).unwrap();
        write_marker(&b);
    }
    let b = SqliteBackend::open_keyed(&p, Some(&key(4))).unwrap();
    assert_eq!(
        b.get_blob(&sha256(MARKER)).unwrap().as_deref(),
        Some(MARKER)
    );
    assert_eq!(b.get_ref("main").unwrap(), Some(sha256(MARKER)));
}

#[test]
fn encrypted_file_refuses_no_key_and_other_key_without_changing_the_file() {
    if !ENCRYPTION_AVAILABLE {
        return;
    }
    let (d, p) = temp();
    {
        let b = SqliteBackend::open_keyed(&p, Some(&key(5))).unwrap();
        write_marker(&b);
    }
    let before = files_of(d.path());
    assert!(
        SqliteBackend::open_keyed(&p, None).is_err(),
        "키 없이 열렸다"
    );
    assert!(
        SqliteBackend::open(&p).is_err(),
        "이전 진입점 open으로 열렸다"
    );
    assert!(
        SqliteBackend::open_keyed(&p, Some(&key(6))).is_err(),
        "다른 키로 열렸다"
    );
    assert_eq!(files_of(d.path()), before, "실패한 열기가 파일을 바꿨다");
    // 맞는 키는 여전히 열린다.
    assert!(SqliteBackend::open_keyed(&p, Some(&key(5))).is_ok());
}

#[test]
fn plain_file_is_refused_when_opened_with_a_key() {
    if !ENCRYPTION_AVAILABLE {
        return;
    }
    let (d, p) = temp();
    {
        let b = SqliteBackend::open(&p).unwrap();
        write_marker(&b);
    }
    let before = files_of(d.path());
    assert!(
        SqliteBackend::open_keyed(&p, Some(&key(5))).is_err(),
        "평문 파일이 키로 열렸다 — 평문과 암호문이 섞인다"
    );
    assert_eq!(
        files_of(d.path()),
        before,
        "실패한 열기가 평문 파일을 바꿨다"
    );
}

#[test]
fn open_errors_carry_no_key_material_or_paths_content() {
    if !ENCRYPTION_AVAILABLE {
        return;
    }
    let (_d, p) = temp();
    {
        let b = SqliteBackend::open_keyed(&p, Some(&key(0xab))).unwrap();
        write_marker(&b);
    }
    let wrong = DataKey::from_bytes([0xcd; DATA_KEY_LEN]);
    let msg = SqliteBackend::open_keyed(&p, Some(&wrong))
        .err()
        .expect("거부")
        .to_string();
    let hex: String = "cd".repeat(DATA_KEY_LEN);
    let b64 = b64(&[0xcd; DATA_KEY_LEN]);
    for secret in [hex.as_str(), b64.as_str(), "x'"] {
        assert!(
            !msg.contains(secret),
            "오류 문구에 키 흔적 {secret:?}: {msg}"
        );
    }
}

/// 거부된 열기는 폴더에 어떤 파일도(0바이트·-wal·-shm 포함) 더하거나 지우지 않는다. 문구는 원인을 구분한다.
#[test]
#[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
fn rejected_opens_leave_no_new_files_and_say_why() {
    let (d, p) = temp();
    {
        let b = SqliteBackend::open_keyed(&p, Some(&key(5))).unwrap();
        write_marker(&b);
    }
    let names_before: Vec<String> = files_of(d.path()).into_iter().map(|(n, _)| n).collect();
    let no_key = SqliteBackend::open_keyed(&p, None)
        .err()
        .expect("키 없이 거부")
        .to_string();
    let wrong = SqliteBackend::open_keyed(&p, Some(&key(6)))
        .err()
        .expect("틀린 키 거부")
        .to_string();
    assert!(
        no_key.contains(vgraph_store::sqlite::KEY_REQUIRED_MSG),
        "키 없음 문구: {no_key}"
    );
    assert!(
        wrong.contains(vgraph_store::sqlite::KEY_REJECTED_MSG),
        "틀린 키 문구: {wrong}"
    );
    // 같은 폴더의 다른 이름(새 경로)으로 거부되는 열기도 흔적이 없어야 한다: 평문 파일을 키로 열기.
    let plain = d.path().join("plain.db");
    drop(SqliteBackend::open(&plain).unwrap());
    let before_plain: Vec<String> = files_of(d.path()).into_iter().map(|(n, _)| n).collect();
    assert!(SqliteBackend::open_keyed(&plain, Some(&key(5))).is_err());
    let after: Vec<String> = files_of(d.path()).into_iter().map(|(n, _)| n).collect();
    assert_eq!(after, before_plain, "거부된 열기가 파일을 더하거나 지웠다");
    assert!(names_before.iter().all(|n| after.contains(n)));
}

/// 키와 무관한 열기 실패(경로가 폴더 등)는 키 문구가 아니라 중립 문구이고 경로·키를 담지 않는다.
#[test]
#[cfg_attr(not(feature = "sqlcipher"), ignore = "sqlcipher 꺼진 빌드")]
fn open_failure_unrelated_to_keys_has_a_neutral_message() {
    let d = TempDir::new().unwrap();
    let dir_as_file = d.path().join("sub");
    fs::create_dir(&dir_as_file).unwrap();
    let msg = SqliteBackend::open_keyed(&dir_as_file, Some(&key(5)))
        .err()
        .expect("거부")
        .to_string();
    assert!(
        msg.contains("저장소를 열 수 없습니다"),
        "중립 문구가 아님: {msg}"
    );
    assert!(
        !msg.contains(vgraph_store::sqlite::KEY_REJECTED_MSG),
        "키 탓으로 오인시키는 문구: {msg}"
    );
    assert!(!msg.contains("sub"), "경로가 문구에 있음: {msg}");
    assert!(!msg.contains("x'") && !msg.contains(&"05".repeat(DATA_KEY_LEN)));
}

#[test]
fn encrypted_connections_keep_temporaries_in_memory() {
    if !ENCRYPTION_AVAILABLE {
        return;
    }
    let (_d, p) = temp();
    let b = SqliteBackend::open_keyed(&p, Some(&key(7))).unwrap();
    // PRAGMA temp_store: 2 = MEMORY. 0(기본)이면 큰 정렬·트랜잭션이 평문 임시 파일을 만들 수 있다.
    assert_eq!(b.temp_store_mode().unwrap(), 2);
}
