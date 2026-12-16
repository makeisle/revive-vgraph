//! SQLite 백엔드 (계획 D6: rusqlite bundled, 그래프당 파일 1개, WAL 모드).

use crate::api::*;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use smol_str::SmolStr;
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use vgraph_core::{Hash256, Uuid, WorkingId};

/// 격리된 작업본의 `owner` 앞에 붙는 표지. 사용자 이름에 쓰일 수 없는 문자(레코드 구분자)를
/// 포함해 실제 소유자와 겹치지 않는다. 격리는 `owner` 값만 바꾸고 스키마는 그대로 둔다.
const QUARANTINE_PREFIX: &str = "\u{1e}quarantined\u{1e}";

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS blobs      ( hash TEXT PRIMARY KEY, bytes BLOB NOT NULL );
CREATE TABLE IF NOT EXISTS refs       ( branch TEXT PRIMARY KEY, head TEXT NOT NULL );
CREATE TABLE IF NOT EXISTS payloads   ( hash TEXT PRIMARY KEY, props TEXT NOT NULL );
CREATE TABLE IF NOT EXISTS link_nodes ( branch TEXT NOT NULL, uuid TEXT NOT NULL,
    labels TEXT NOT NULL, slug TEXT, payload TEXT NOT NULL, PRIMARY KEY(branch, uuid) );
CREATE TABLE IF NOT EXISTS link_edges ( branch TEXT NOT NULL, uuid TEXT NOT NULL,
    etype TEXT NOT NULL, from_uuid TEXT NOT NULL, to_uuid TEXT NOT NULL,
    payload TEXT NOT NULL, PRIMARY KEY(branch, uuid) );
CREATE TABLE IF NOT EXISTS link_adj   ( branch TEXT NOT NULL, uuid TEXT NOT NULL,
    adj BLOB NOT NULL, PRIMARY KEY(branch, uuid) );
CREATE TABLE IF NOT EXISTS watermarks ( branch TEXT PRIMARY KEY, applied_commit TEXT NOT NULL );
CREATE TABLE IF NOT EXISTS working    ( temp_id TEXT NOT NULL, seq INTEGER NOT NULL,
    owner TEXT NOT NULL, op TEXT NOT NULL, PRIMARY KEY(temp_id, seq) );
"#;

/// 이 빌드가 저장 암호화(SQLCipher)를 할 수 있는가. 꺼진 빌드에서 키를 받으면 평문으로 저장하지 않고 거부한다.
pub const ENCRYPTION_AVAILABLE: bool = cfg!(feature = "sqlcipher");

/// 데이터 키의 바이트 수(AES-256).
pub const DATA_KEY_LEN: usize = 32;

/// 데이터 키를 읽지 못했다. 문구에 입력값을 담지 않는다.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DataKeyError {
    #[error("데이터 키는 base64(표준·패딩 포함)로 인코딩한 32바이트여야 합니다")]
    Malformed,
}

/// 고객별 데이터 키. 메모리에만 두고(드롭 때 지움) `Debug`에는 값을 싣지 않는다.
#[derive(Clone)]
pub struct DataKey(zeroize::Zeroizing<[u8; DATA_KEY_LEN]>);

impl DataKey {
    pub fn from_bytes(bytes: [u8; DATA_KEY_LEN]) -> Self {
        DataKey(zeroize::Zeroizing::new(bytes))
    }

    /// 헤더 값(base64 32바이트)을 엄격하게 읽는다: 표준 알파벳·패딩 필수·공백 없음·정확히 32바이트.
    /// 어떤 거부에서도 입력값을 오류에 담지 않는다. 디코딩 중간 버퍼도 지운다.
    pub fn from_base64(raw: &str) -> Result<Self, DataKeyError> {
        use base64::Engine as _;
        /// 32바이트의 표준 base64(패딩 포함) 길이.
        const ENCODED_LEN: usize = 44;
        if raw.len() != ENCODED_LEN {
            return Err(DataKeyError::Malformed); // 디코딩 전에 막아 긴 입력으로 일을 시키지 못하게 한다
        }
        // 44글자는 최대 33바이트로 풀린다.
        let mut buf = zeroize::Zeroizing::new([0u8; ENCODED_LEN / 4 * 3]);
        let n = base64::engine::general_purpose::STANDARD
            .decode_slice(raw.as_bytes(), &mut buf[..])
            .map_err(|_| DataKeyError::Malformed)?;
        if n != DATA_KEY_LEN {
            return Err(DataKeyError::Malformed);
        }
        let mut key = [0u8; DATA_KEY_LEN];
        key.copy_from_slice(&buf[..DATA_KEY_LEN]);
        let parsed = DataKey::from_bytes(key);
        zeroize::Zeroize::zeroize(&mut key);
        Ok(parsed)
    }

    /// 열린 그래프가 어떤 키로 열렸는지 비교하는 검증값(키 자체가 아니다). 메모리 전용.
    /// `SHA-256("vgraph-data-key-check/v1" || 키)` — 도메인을 분리해 다른 용도의 해시와 겹치지 않는다.
    pub fn check(&self) -> KeyCheck {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(KEY_CHECK_DOMAIN);
        h.update(self.0.as_slice());
        KeyCheck(h.finalize().into())
    }
}

/// 키 검증값의 도메인 분리 접두사.
const KEY_CHECK_DOMAIN: &[u8] = b"vgraph-data-key-check/v1";

/// 키가 맞지 않아 열지 못했을 때의 문구(틀린 키·평문 파일을 키로 연 경우). 키·검증값·파일 내용을 담지 않는다.
/// 엔진이 "키 때문에 열 수 없음"을 알아보는 기준이기도 하다(`StoreError::Backend`의 문자열과 같으면).
pub const KEY_REJECTED_MSG: &str = "데이터 키가 맞지 않아 저장소를 열 수 없습니다";
/// 암호화된 파일을 키 없이 열려 했을 때의 문구.
pub const KEY_REQUIRED_MSG: &str = "이 저장소는 암호화돼 있어 데이터 키가 필요합니다";
/// 키와 무관한 열기 실패(권한·경로 등)의 문구. 경로·키를 담지 않는다.
const OPEN_FAILED_MSG: &str = "저장소를 열 수 없습니다";

use KEY_REJECTED_MSG as KEY_REJECTED;

/// 파일이 SQLCipher 로 암호화된 것처럼 보이는가: 내용이 있고 평문 SQLite 머리말이 아니다.
/// (깨진 평문 파일도 여기 걸릴 수 있다 — 어느 쪽이든 키 없이는 열 수 없다는 점은 같다.)
fn looks_encrypted(path: &Path) -> bool {
    use std::io::Read;
    const PLAIN_HEADER: &[u8; 16] = b"SQLite format 3\0";
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = [0u8; 16];
    matches!(f.read(&mut head), Ok(16)) && &head != PLAIN_HEADER
}

impl std::fmt::Debug for DataKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DataKey(<redacted>)")
    }
}

impl PartialEq for DataKey {
    fn eq(&self, other: &Self) -> bool {
        use subtle::ConstantTimeEq;
        self.0.as_slice().ct_eq(other.0.as_slice()).into()
    }
}
impl Eq for DataKey {}

/// 키 검증값. 로그·`Debug`·오류 문구·디스크 어디에도 내보내지 않는다.
pub struct KeyCheck([u8; 32]);

impl std::fmt::Debug for KeyCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyCheck(<redacted>)")
    }
}

impl PartialEq for KeyCheck {
    fn eq(&self, other: &Self) -> bool {
        use subtle::ConstantTimeEq;
        self.0.ct_eq(&other.0).into()
    }
}
impl Eq for KeyCheck {}

/// 새 경로에서 거부된 열기가 남긴 빈 파일(과 -wal/-shm)을 지운다.
fn remove_new_files(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let mut p = path.as_os_str().to_owned();
        p.push(suffix);
        let _ = std::fs::remove_file(std::path::PathBuf::from(p));
    }
}

/// 키를 건 SQLite 연결을 연다(그래프 파일과 벡터 색인 파일이 같은 길을 쓴다). 스키마·WAL 설정은 하지 않는다.
/// `sqlcipher` 기능이 꺼진 빌드는 파일을 만들기 전에 거부한다. 거부된 열기가 새 파일을 남기지 않게 하는 것은
/// 부르는 쪽 몫이 아니다 — 이 함수가 이미 있던 파일이 아니면 지운다.
pub fn open_encrypted_connection(path: &Path, key: &DataKey) -> StoreResult<Connection> {
    if !ENCRYPTION_AVAILABLE {
        return Err(StoreError::Backend(
            "이 실행 파일은 저장 암호화(sqlcipher)를 지원하지 않아 데이터 키를 쓸 수 없습니다"
                .into(),
        ));
    }
    let existed = path.exists();
    let conn = Connection::open(path).map_err(|_| StoreError::Backend(OPEN_FAILED_MSG.into()))?;
    if let Err(e) = SqliteBackend::apply_key(&conn, key) {
        drop(conn);
        if !existed {
            remove_new_files(path);
        }
        return Err(e);
    }
    Ok(conn)
}

pub struct SqliteBackend {
    conn: Mutex<Connection>,
    subs: Mutex<Vec<Sender<RefEvent>>>,
}

impl SqliteBackend {
    /// 키로 연다. `None`이면 `open`과 같다(평문).
    ///
    /// 키가 있으면 SQLCipher 원시 키(`x'<hex>'`, 키 유도 없음)로 걸고 곧바로 읽어 맞는지 확인한다.
    /// 틀리거나 없는 키·평문 파일은 파일을 바꾸지 않고 거부한다. 암호화 연결은 임시 저장을 메모리에 둔다.
    /// `sqlcipher` 기능이 꺼진 빌드는 키를 받으면 평문으로 저장하지 않고 파일을 만들기 전에 거부한다.
    pub fn open_keyed(path: &Path, key: Option<&DataKey>) -> StoreResult<Self> {
        let Some(key) = key else {
            // 키 없는 경로는 `open`과 같다. 실패했는데 파일이 암호화된 모양이면 "키 필요"로 알린다.
            return Self::open(path).map_err(|e| {
                if looks_encrypted(path) {
                    StoreError::Backend(KEY_REQUIRED_MSG.into())
                } else {
                    e
                }
            });
        };
        let existed = path.exists();
        let opened = open_encrypted_connection(path, key).and_then(Self::finish_open);
        if opened.is_err() && !existed {
            remove_new_files(path);
        }
        opened
    }

    #[cfg(feature = "sqlcipher")]
    fn apply_key(conn: &Connection, key: &DataKey) -> StoreResult<()> {
        // x'<64 hex>' — 따옴표 문자열·SQL 조립 없이 지우는 버퍼에서 바로 SQLCipher 에 넘긴다.
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut spec = zeroize::Zeroizing::new([0u8; 2 + DATA_KEY_LEN * 2 + 1]);
        spec[0] = b'x';
        spec[1] = b'\'';
        for (i, b) in key.0.iter().enumerate() {
            spec[2 + i * 2] = HEX[usize::from(b >> 4)];
            spec[3 + i * 2] = HEX[usize::from(b & 0x0f)];
        }
        spec[2 + DATA_KEY_LEN * 2] = b'\'';
        let len = i32::try_from(spec.len()).expect("고정 길이");
        // SAFETY: `handle`은 `conn`이 살아 있는 동안 유효하고, `spec`은 `len` 바이트를 담은 버퍼다.
        // `sqlite3_key`는 호출 중에만 읽고 SQLCipher 가 안쪽에 자기 사본을 만든다.
        let rc = unsafe { rusqlite::ffi::sqlite3_key(conn.handle(), spec.as_ptr().cast(), len) };
        if rc != rusqlite::ffi::SQLITE_OK {
            return Err(StoreError::Backend(KEY_REJECTED.into()));
        }
        // SQLCipher 가 아니면(= 키를 조용히 무시하는 일반 SQLite) 평문으로 저장될 수 있으니 거부한다.
        let version: Option<String> = conn
            .query_row("PRAGMA cipher_version", [], |r| r.get(0))
            .optional()
            .map_err(|_| StoreError::Backend(KEY_REJECTED.into()))?;
        if version.is_none_or(|v| v.is_empty()) {
            return Err(StoreError::Backend(KEY_REJECTED.into()));
        }
        // 임시 정렬·트랜잭션 파일이 평문으로 디스크에 남지 않게 한다. 메모리 보안(기본 켬)은 그대로 둔다.
        conn.execute_batch("PRAGMA temp_store = MEMORY; PRAGMA cipher_memory_security = ON;")
            .map_err(|_| StoreError::Backend(KEY_REJECTED.into()))?;
        // 첫 읽기로 키가 맞는지 확인한다(틀리면 여기서 실패하고 파일은 그대로다).
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
            r.get::<_, i64>(0)
        })
        .map_err(|_| StoreError::Backend(KEY_REJECTED.into()))?;
        Ok(())
    }

    #[cfg(not(feature = "sqlcipher"))]
    fn apply_key(_conn: &Connection, _key: &DataKey) -> StoreResult<()> {
        Err(StoreError::Backend(KEY_REJECTED.into()))
    }

    /// 이 연결의 `PRAGMA temp_store`(0 기본·1 파일·2 메모리). 암호화한 연결은 임시 파일을 쓰지 않아야 한다.
    pub fn temp_store_mode(&self) -> StoreResult<i64> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row("PRAGMA temp_store", [], |r| r.get(0))?)
    }

    pub fn open(path: &Path) -> StoreResult<Self> {
        Self::finish_open(Connection::open(path)?)
    }

    fn finish_open(conn: Connection) -> StoreResult<Self> {
        // WAL 모드 (반환 row 소비)
        let _mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        conn.execute_batch(SCHEMA)?;
        Ok(SqliteBackend {
            conn: Mutex::new(conn),
            subs: Mutex::new(Vec::new()),
        })
    }

    fn notify(&self, ev: RefEvent) {
        self.subs
            .lock()
            .unwrap()
            .retain(|s| s.send(ev.clone()).is_ok());
    }
}

fn parse_hash(s: &str) -> StoreResult<Hash256> {
    s.parse()
        .map_err(|e| StoreError::Backend(format!("bad hash in db: {e}")))
}

fn parse_uuid(s: &str) -> StoreResult<Uuid> {
    s.parse()
        .map_err(|e| StoreError::Backend(format!("bad uuid in db: {e:?}")))
}

fn labels_to_json(labels: &[SmolStr]) -> String {
    serde_json::to_string(&labels.iter().map(|l| l.as_str()).collect::<Vec<_>>())
        .expect("labels json")
}

fn labels_from_json(s: &str) -> StoreResult<Vec<SmolStr>> {
    let v: Vec<String> = serde_json::from_str(s).map_err(|e| StoreError::Backend(e.to_string()))?;
    Ok(v.into_iter().map(SmolStr::from).collect())
}

impl BlobStore for SqliteBackend {
    fn put_blob(&self, hash: &Hash256, bytes: &[u8]) -> StoreResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO blobs(hash, bytes) VALUES(?1, ?2)",
            params![hash.to_string(), bytes],
        )?;
        Ok(())
    }

    fn get_blob(&self, hash: &Hash256) -> StoreResult<Option<Vec<u8>>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn
            .query_row(
                "SELECT bytes FROM blobs WHERE hash=?1",
                params![hash.to_string()],
                |r| r.get(0),
            )
            .optional()?)
    }

    fn has_blob(&self, hash: &Hash256) -> StoreResult<bool> {
        Ok(self.get_blob(hash)?.is_some())
    }

    fn list_blobs(&self) -> StoreResult<Vec<Hash256>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT hash FROM blobs ORDER BY hash")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(parse_hash(&row?)?);
        }
        Ok(out)
    }

    fn delete_blob(&self, hash: &Hash256) -> StoreResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM blobs WHERE hash=?1", params![hash.to_string()])?;
        Ok(())
    }
}

impl RefStore for SqliteBackend {
    fn cas_ref(
        &self,
        branch: &str,
        expect: Option<&Hash256>,
        new: &Hash256,
    ) -> StoreResult<CasOutcome> {
        let outcome = {
            let mut conn = self.conn.lock().unwrap();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let cur: Option<String> = tx
                .query_row(
                    "SELECT head FROM refs WHERE branch=?1",
                    params![branch],
                    |r| r.get(0),
                )
                .optional()?;
            let cur_h = match &cur {
                Some(s) => Some(parse_hash(s)?),
                None => None,
            };
            if cur_h.as_ref() != expect {
                return Ok(CasOutcome::Conflict { actual: cur_h });
            }
            tx.execute(
                "INSERT INTO refs(branch, head) VALUES(?1, ?2)
                 ON CONFLICT(branch) DO UPDATE SET head=?2",
                params![branch, new.to_string()],
            )?;
            tx.commit()?;
            RefEvent {
                branch: branch.to_string(),
                from: cur_h,
                to: *new,
            }
        };
        self.notify(outcome);
        Ok(CasOutcome::Committed)
    }

    fn get_ref(&self, branch: &str) -> StoreResult<Option<Hash256>> {
        let conn = self.conn.lock().unwrap();
        let cur: Option<String> = conn
            .query_row(
                "SELECT head FROM refs WHERE branch=?1",
                params![branch],
                |r| r.get(0),
            )
            .optional()?;
        cur.as_deref().map(parse_hash).transpose()
    }

    fn list_refs(&self) -> StoreResult<Vec<(String, Hash256)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT branch, head FROM refs ORDER BY branch")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (b, h) = row?;
            out.push((b, parse_hash(&h)?));
        }
        Ok(out)
    }
}

impl PayloadStore for SqliteBackend {
    fn put_payload(&self, hash: &Hash256, props_json: &str) -> StoreResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO payloads(hash, props) VALUES(?1, ?2)",
            params![hash.to_string(), props_json],
        )?;
        Ok(())
    }

    fn get_payload(&self, hash: &Hash256) -> StoreResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn
            .query_row(
                "SELECT props FROM payloads WHERE hash=?1",
                params![hash.to_string()],
                |r| r.get(0),
            )
            .optional()?)
    }

    fn scan_index(&self, key: &str, value_json: &str) -> StoreResult<Vec<Hash256>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT hash FROM payloads
             WHERE json_extract(props, '$.' || ?1) = json_extract(?2, '$')
             ORDER BY hash",
        )?;
        let rows = stmt.query_map(params![key, value_json], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(parse_hash(&row?)?);
        }
        Ok(out)
    }

    fn list_payloads(&self) -> StoreResult<Vec<Hash256>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT hash FROM payloads ORDER BY hash")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(parse_hash(&row?)?);
        }
        Ok(out)
    }

    fn delete_payload(&self, hash: &Hash256) -> StoreResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM payloads WHERE hash=?1",
            params![hash.to_string()],
        )?;
        Ok(())
    }
}

impl HeadProvision for SqliteBackend {
    fn upsert_head(&self, branch: &str, rows: &LinkRows) -> StoreResult<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for n in &rows.upsert_nodes {
            tx.execute(
                "INSERT INTO link_nodes(branch, uuid, labels, slug, payload)
                 VALUES(?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(branch, uuid) DO UPDATE SET labels=?3, slug=?4, payload=?5",
                params![
                    branch,
                    n.uuid.to_string(),
                    labels_to_json(&n.labels),
                    n.slug.as_deref(),
                    n.payload.to_string()
                ],
            )?;
        }
        for u in &rows.remove_nodes {
            tx.execute(
                "DELETE FROM link_nodes WHERE branch=?1 AND uuid=?2",
                params![branch, u.to_string()],
            )?;
        }
        for e in &rows.upsert_edges {
            tx.execute(
                "INSERT INTO link_edges(branch, uuid, etype, from_uuid, to_uuid, payload)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(branch, uuid) DO UPDATE SET etype=?3, from_uuid=?4, to_uuid=?5, payload=?6",
                params![
                    branch,
                    e.uuid.to_string(),
                    e.etype.as_str(),
                    e.from.to_string(),
                    e.to.to_string(),
                    e.payload.to_string()
                ],
            )?;
        }
        for u in &rows.remove_edges {
            tx.execute(
                "DELETE FROM link_edges WHERE branch=?1 AND uuid=?2",
                params![branch, u.to_string()],
            )?;
        }
        for (u, adj) in &rows.adjacency {
            tx.execute(
                "INSERT INTO link_adj(branch, uuid, adj) VALUES(?1, ?2, ?3)
                 ON CONFLICT(branch, uuid) DO UPDATE SET adj=?3",
                params![branch, u.to_string(), adj],
            )?;
        }
        for u in &rows.remove_adjacency {
            tx.execute(
                "DELETE FROM link_adj WHERE branch=?1 AND uuid=?2",
                params![branch, u.to_string()],
            )?;
        }
        tx.execute(
            "INSERT INTO watermarks(branch, applied_commit) VALUES(?1, ?2)
             ON CONFLICT(branch) DO UPDATE SET applied_commit=?2",
            params![branch, rows.watermark.to_string()],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn scan_nodes(&self, branch: &str) -> StoreResult<Vec<NodeRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT uuid, labels, slug, payload FROM link_nodes WHERE branch=?1 ORDER BY uuid",
        )?;
        let rows = stmt.query_map(params![branch], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (uuid, labels, slug, payload) = row?;
            out.push(NodeRow {
                uuid: parse_uuid(&uuid)?,
                labels: labels_from_json(&labels)?,
                slug: slug.map(SmolStr::from),
                payload: parse_hash(&payload)?,
            });
        }
        Ok(out)
    }

    fn scan_edges(&self, branch: &str) -> StoreResult<Vec<EdgeRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT uuid, etype, from_uuid, to_uuid, payload FROM link_edges
             WHERE branch=?1 ORDER BY uuid",
        )?;
        let rows = stmt.query_map(params![branch], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (uuid, etype, from, to, payload) = row?;
            out.push(EdgeRow {
                uuid: parse_uuid(&uuid)?,
                etype: SmolStr::from(etype),
                from: parse_uuid(&from)?,
                to: parse_uuid(&to)?,
                payload: parse_hash(&payload)?,
            });
        }
        Ok(out)
    }

    fn adjacency(&self, branch: &str, uuid: Uuid) -> StoreResult<Option<Vec<u8>>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn
            .query_row(
                "SELECT adj FROM link_adj WHERE branch=?1 AND uuid=?2",
                params![branch, uuid.to_string()],
                |r| r.get(0),
            )
            .optional()?)
    }

    fn watermark(&self, branch: &str) -> StoreResult<Option<Hash256>> {
        let conn = self.conn.lock().unwrap();
        let s: Option<String> = conn
            .query_row(
                "SELECT applied_commit FROM watermarks WHERE branch=?1",
                params![branch],
                |r| r.get(0),
            )
            .optional()?;
        s.as_deref().map(parse_hash).transpose()
    }

    fn set_watermark(&self, branch: &str, commit: &Hash256) -> StoreResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO watermarks(branch, applied_commit) VALUES(?1, ?2)
             ON CONFLICT(branch) DO UPDATE SET applied_commit=?2",
            params![branch, commit.to_string()],
        )?;
        Ok(())
    }

    fn reset_derived(&self) -> StoreResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            "DELETE FROM link_nodes; DELETE FROM link_edges;
             DELETE FROM link_adj; DELETE FROM watermarks;",
        )?;
        Ok(())
    }
}

impl WalStore for SqliteBackend {
    fn append_wal(&self, w: WorkingId, owner: &str, op_json: &str) -> StoreResult<u64> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let seq: u64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM working WHERE temp_id=?1",
            params![w.to_string()],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO working(temp_id, seq, owner, op) VALUES(?1, ?2, ?3, ?4)",
            params![w.to_string(), seq, owner, op_json],
        )?;
        tx.commit()?;
        Ok(seq)
    }

    fn read_wal(&self, w: WorkingId) -> StoreResult<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT op FROM working WHERE temp_id=?1 ORDER BY seq")?;
        let rows = stmt.query_map(params![w.to_string()], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn list_wals(&self, owner: &str) -> StoreResult<Vec<WorkingId>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT DISTINCT temp_id FROM working WHERE owner=?1 ORDER BY temp_id")?;
        let rows = stmt.query_map(params![owner], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let s = row?;
            out.push(
                s.parse::<WorkingId>()
                    .map_err(|e| StoreError::Backend(format!("bad working id: {e:?}")))?,
            );
        }
        Ok(out)
    }

    fn drop_wal(&self, w: WorkingId) -> StoreResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM working WHERE temp_id=?1",
            params![w.to_string()],
        )?;
        Ok(())
    }

    fn quarantine_wal(&self, w: WorkingId) -> StoreResult<bool> {
        // owner 열 값 앞에 표지를 붙인다. 소유자별 목록(`owner=?`)에서 빠지고 행은 그대로 남는다.
        // 이미 격리된 행은 건드리지 않는다(멱등).
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE working SET owner = ?1 || owner WHERE temp_id=?2 AND substr(owner, 1, length(?1)) <> ?1",
            params![QUARANTINE_PREFIX, w.to_string()],
        )?;
        Ok(changed > 0)
    }
}

impl RefWatch for SqliteBackend {
    fn subscribe(&self) -> Receiver<RefEvent> {
        let (tx, rx) = channel();
        self.subs.lock().unwrap().push(tx);
        rx
    }
}

impl StorageBackend for SqliteBackend {
    fn stats(&self) -> StoreResult<StorageStats> {
        let conn = self.conn.lock().unwrap();
        let blobs: u64 = conn.query_row("SELECT COUNT(*) FROM blobs", [], |r| r.get(0))?;
        let payload_rows: u64 =
            conn.query_row("SELECT COUNT(*) FROM payloads", [], |r| r.get(0))?;
        Ok(StorageStats {
            blobs,
            payload_rows,
        })
    }
}
