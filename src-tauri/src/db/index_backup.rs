//! 색인 백업·복원 (이슈 #54).
//!
//! 백업: DB 는 `VACUUM INTO` 로 일관된 스냅샷을 만든다(WAL 에만 있는 내용도 포함, 라이브 WAL DB 를
//! 그대로 복사하면 깨진 사본이 나온다). 벡터 파일(`vectors.usearch`·`vectors.map`)은 저장 직후
//! 복사한다. 마지막에 파일별 크기·SHA-256 을 담은 manifest.json 을 쓴다(없으면 미완성 백업).
//!
//! 복원은 두 단계다.
//! 1. 지금: 백업을 데이터 폴더 아래 `index-restore/` 로 복사하고 해시를 다시 검증한 뒤 `READY` 표식.
//! 2. 다음 시작(DB 를 열기 전): 라이브 파일을 `.bak` 으로 비켜 두고 준비된 파일을 옮긴 뒤 DB 를
//!    열어 확인한다. 성공하면 `.bak` 을 지우고, 실패하면 `.bak` 을 되돌린다.
//!
//! 실행 중에 바꾸지 않는 이유: 커넥션 풀·벡터 인덱스(mmap)·감시·워커가 파일을 쥐고 있어 안전하게
//! 다 내려놓을 지점이 없다. 시작 직후는 아무것도 열리기 전이라 파일 교체가 단순하다.

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

/// AppContainer 가 쓰는 파일 이름과 같아야 한다 (`application::container::AppContainer::new`).
pub const DB_FILE: &str = "docufinder.db";
pub const VECTOR_FILE: &str = "vectors.usearch";
pub const VECTOR_MAP_FILE: &str = "vectors.map";

const MANIFEST_FILE: &str = "manifest.json";
const MANIFEST_FORMAT: u32 = 1;
const STAGING_DIR: &str = "index-restore";
const READY_MARK: &str = "READY";
const SWAPPING_MARK: &str = "SWAPPING";
const MOVED_OUT_MARK: &str = "MOVED_OUT";

/// 백업에 들어갈 수 있는 파일 — manifest 의 이름은 이 중 하나여야 한다(경로 조작 차단).
const BACKUP_FILES: [&str; 3] = [DB_FILE, VECTOR_FILE, VECTOR_MAP_FILE];

/// 복원 때 `.bak` 으로 비켜 두는 라이브 파일. WAL·SHM 을 남겨 두면 옛 WAL 이 새 DB 위에 재생돼
/// DB 가 깨지므로 반드시 함께 옮긴다.
const LIVE_FILES: [&str; 5] = [
    DB_FILE,
    "docufinder.db-wal",
    "docufinder.db-shm",
    VECTOR_FILE,
    VECTOR_MAP_FILE,
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestFile {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupManifest {
    pub format: u32,
    pub app_version: String,
    pub schema_version: i32,
    /// RFC 3339 (로컬 시각 + 오프셋)
    pub created_at: String,
    /// 백업 시점의 감시 폴더 — 다른 PC 에서 경로를 다시 잡을 때 안내용
    pub watched_folders: Vec<String>,
    pub files: Vec<ManifestFile>,
}

fn bak_path(data_dir: &Path, name: &str) -> PathBuf {
    data_dir.join(format!("{name}.bak"))
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn read_schema_version(conn: &Connection) -> rusqlite::Result<i32> {
    conn.query_row("SELECT version FROM schema_version WHERE id = 1", [], |r| {
        r.get(0)
    })
}

fn read_manifest(dir: &Path) -> Result<BackupManifest, String> {
    let text = std::fs::read_to_string(dir.join(MANIFEST_FILE)).map_err(|_| {
        "백업 정보 파일(manifest.json)이 없습니다. 백업 폴더를 다시 골라 주세요.".to_string()
    })?;
    serde_json::from_str(&text).map_err(|e| format!("백업 정보 파일을 읽을 수 없습니다: {e}"))
}

fn write_manifest(dir: &Path, manifest: &BackupManifest) -> Result<(), String> {
    let json = serde_json::to_string_pretty(manifest).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!("{MANIFEST_FILE}.tmp"));
    std::fs::write(&tmp, json).map_err(|e| format!("백업 정보 파일 쓰기 실패: {e}"))?;
    std::fs::rename(&tmp, dir.join(MANIFEST_FILE))
        .map_err(|e| format!("백업 정보 파일 쓰기 실패: {e}"))
}

/// 색인을 `dest_parent/Anything-index-YYYYMMDD-HHMMSS/` 에 백업한다.
///
/// 순서: DB 스냅샷 → `flush_vectors`(메모리 벡터를 디스크에 저장) → 벡터 파일 복사.
/// 벡터가 DB 보다 새 쪽이 안전하다: DB 에 없는 청크의 벡터는 시작 때 정리되지만, 반대로 DB 가
/// "임베딩 완료"라 적었는데 벡터가 빠지면 다시 임베딩되지 않는다.
/// 호출자는 인덱싱·벡터 워커가 멈춰 있고 감시가 일시정지된 상태에서 부른다.
pub fn create_backup(
    db_path: &Path,
    vector_index_path: &Path,
    dest_parent: &Path,
    flush_vectors: impl FnOnce(),
) -> Result<(PathBuf, BackupManifest), String> {
    if !dest_parent.is_dir() {
        return Err(format!("백업할 폴더가 없습니다: {}", dest_parent.display()));
    }
    let dir = dest_parent.join(format!(
        "Anything-index-{}",
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    ));
    std::fs::create_dir(&dir).map_err(|e| format!("백업 폴더를 만들 수 없습니다: {e}"))?;

    let result = write_backup_into(&dir, db_path, vector_index_path, flush_vectors);
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    result.map(|m| (dir, m))
}

fn write_backup_into(
    dir: &Path,
    db_path: &Path,
    vector_index_path: &Path,
    flush_vectors: impl FnOnce(),
) -> Result<BackupManifest, String> {
    let db_out = dir.join(DB_FILE);
    {
        let conn = Connection::open(db_path).map_err(|e| format!("DB 열기 실패: {e}"))?;
        conn.busy_timeout(std::time::Duration::from_secs(30))
            .map_err(|e| e.to_string())?;
        conn.execute(
            "VACUUM INTO ?1",
            rusqlite::params![db_out.to_string_lossy()],
        )
        .map_err(|e| format!("DB 스냅샷 실패: {e}"))?;
    }
    // 사본은 WAL 없는 단일 파일로 둔다 — 백업 폴더에 -wal/-shm 이 생기지 않게
    let (schema_version, watched_folders) = {
        let snap = Connection::open(&db_out).map_err(|e| format!("DB 사본 열기 실패: {e}"))?;
        snap.execute_batch("PRAGMA journal_mode = DELETE;")
            .map_err(|e| format!("DB 사본 정리 실패: {e}"))?;
        let v = read_schema_version(&snap).map_err(|e| format!("DB 사본 확인 실패: {e}"))?;
        let w = super::get_watched_folders(&snap).map_err(|e| format!("DB 사본 확인 실패: {e}"))?;
        (v, w)
    };

    flush_vectors();
    let map_path = vector_index_path.with_extension("map");
    let mut names = vec![DB_FILE];
    // 두 파일은 짝이 맞아야 쓸 수 있다 — 하나만 있으면 둘 다 넣지 않는다(복원 뒤 다시 임베딩)
    if vector_index_path.is_file() && map_path.is_file() {
        std::fs::copy(vector_index_path, dir.join(VECTOR_FILE))
            .map_err(|e| format!("벡터 파일 복사 실패: {e}"))?;
        std::fs::copy(&map_path, dir.join(VECTOR_MAP_FILE))
            .map_err(|e| format!("벡터 파일 복사 실패: {e}"))?;
        names.extend([VECTOR_FILE, VECTOR_MAP_FILE]);
    }

    let mut files = Vec::new();
    for name in names {
        let p = dir.join(name);
        let size = std::fs::metadata(&p).map_err(|e| e.to_string())?.len();
        let sha256 = sha256_file(&p).map_err(|e| format!("해시 계산 실패: {e}"))?;
        files.push(ManifestFile {
            name: name.to_string(),
            size,
            sha256,
        });
    }
    let manifest = BackupManifest {
        format: MANIFEST_FORMAT,
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        schema_version,
        created_at: chrono::Local::now().to_rfc3339(),
        watched_folders,
        files,
    };
    write_manifest(dir, &manifest)?;
    Ok(manifest)
}

fn validate_manifest(m: &BackupManifest) -> Result<(), String> {
    if m.format != MANIFEST_FORMAT {
        return Err(format!("지원하지 않는 백업 형식입니다 (형식 {})", m.format));
    }
    if m.schema_version > super::CURRENT_SCHEMA_VERSION {
        return Err(format!(
            "더 새 버전 앱(v{})에서 만든 백업입니다. 앱을 업데이트한 뒤 복원하세요.",
            m.app_version
        ));
    }
    let mut seen = Vec::new();
    for f in &m.files {
        if !BACKUP_FILES.contains(&f.name.as_str()) || seen.contains(&f.name.as_str()) {
            return Err(format!(
                "백업 정보에 알 수 없는 파일이 있습니다: {}",
                f.name
            ));
        }
        seen.push(f.name.as_str());
    }
    if !seen.contains(&DB_FILE) {
        return Err("백업에 DB 파일이 없습니다".to_string());
    }
    if seen.contains(&VECTOR_FILE) != seen.contains(&VECTOR_MAP_FILE) {
        return Err("백업의 벡터 파일 짝이 맞지 않습니다".to_string());
    }
    Ok(())
}

fn staging_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(STAGING_DIR)
}

/// 백업을 검증해 데이터 폴더 아래로 복사해 둔다. 실제 교체는 다음 시작 때 `apply_staged_restore`.
/// 이미 준비된 복원이 있으면 새 것으로 바꾼다. 라이브 색인은 건드리지 않는다.
pub fn stage_restore(backup_dir: &Path, data_dir: &Path) -> Result<BackupManifest, String> {
    let manifest = read_manifest(backup_dir)?;
    validate_manifest(&manifest)?;

    let staging = staging_dir(data_dir);
    if staging.exists() {
        std::fs::remove_dir_all(&staging)
            .map_err(|e| format!("이전 복원 준비 파일을 지울 수 없습니다: {e}"))?;
    }
    std::fs::create_dir_all(&staging).map_err(|e| format!("복원 준비 폴더 생성 실패: {e}"))?;

    let result = (|| -> Result<(), String> {
        for f in &manifest.files {
            let src = backup_dir.join(&f.name);
            let dst = staging.join(&f.name);
            std::fs::copy(&src, &dst).map_err(|e| format!("{} 복사 실패: {e}", f.name))?;
            // 복사본을 검증하면 원본 손상과 복사 중 손상을 한 번에 잡는다
            let size = std::fs::metadata(&dst).map_err(|e| e.to_string())?.len();
            let hash = sha256_file(&dst).map_err(|e| format!("해시 계산 실패: {e}"))?;
            if size != f.size || hash != f.sha256 {
                return Err(format!(
                    "{} 파일이 백업 때와 다릅니다. 백업이 손상됐을 수 있습니다.",
                    f.name
                ));
            }
        }
        let conn =
            Connection::open_with_flags(staging.join(DB_FILE), OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|e| format!("백업 DB 를 열 수 없습니다: {e}"))?;
        read_schema_version(&conn).map_err(|e| format!("백업 DB 확인 실패: {e}"))?;
        drop(conn);
        write_manifest(&staging, &manifest)?;
        std::fs::write(staging.join(READY_MARK), b"")
            .map_err(|e| format!("복원 준비 표식 쓰기 실패: {e}"))
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e);
    }
    Ok(manifest)
}

/// 다음 시작 때 적용될 복원이 준비돼 있으면 그 백업 정보.
pub fn pending_restore(data_dir: &Path) -> Option<BackupManifest> {
    let staging = staging_dir(data_dir);
    if !staging.join(READY_MARK).exists() {
        return None;
    }
    read_manifest(&staging).ok()
}

/// 준비해 둔 복원을 취소한다. 지운 게 있으면 true.
pub fn cancel_restore(data_dir: &Path) -> std::io::Result<bool> {
    let staging = staging_dir(data_dir);
    if !staging.exists() {
        return Ok(false);
    }
    std::fs::remove_dir_all(&staging)?;
    Ok(true)
}

/// 앱 시작 때 DB 를 열기 전에 부른다. 준비된 복원이 없으면 `Ok(None)`.
///
/// 단계를 표식 파일로 남겨, 중간에 꺼져도 다음 시작에서 이어 가거나 되돌릴 수 있다.
/// - SWAPPING 없음: 지난 실패가 남긴 `.bak` 을 지우고 SWAPPING 표식
/// - MOVED_OUT 없음: 라이브 파일을 `.bak` 으로(이미 옮긴 것은 건너뜀) → MOVED_OUT 표식
/// - 준비 파일을 라이브 위치로 옮기고 크기·DB 열기 확인
/// - 성공: `.bak`·준비 폴더 삭제 / 실패: `.bak` 되돌리기
pub fn apply_staged_restore(data_dir: &Path) -> Result<Option<BackupManifest>, String> {
    let staging = staging_dir(data_dir);
    if !staging.exists() {
        return Ok(None);
    }
    if !staging.join(READY_MARK).exists() {
        // 복사하다 만 준비 폴더 — 쓸 수 없으니 치운다
        let _ = std::fs::remove_dir_all(&staging);
        return Ok(None);
    }
    let manifest = read_manifest(&staging)?;
    validate_manifest(&manifest)?;

    match swap_in(data_dir, &staging, &manifest) {
        Ok(()) => {
            for name in LIVE_FILES {
                let bak = bak_path(data_dir, name);
                if bak.exists() {
                    if let Err(e) = std::fs::remove_file(&bak) {
                        tracing::warn!("[restore] 이전 파일 {:?} 삭제 실패: {}", bak, e);
                    }
                }
            }
            // 옛 벡터 저장 중간 산출물 — 새 색인과 짝이 아니다
            for name in ["vectors.usearch.tmp", "vectors.map.tmp"] {
                let _ = std::fs::remove_file(data_dir.join(name));
            }
            let _ = std::fs::remove_dir_all(&staging);
            tracing::info!("[restore] 색인 복원 완료 (백업 {})", manifest.created_at);
            Ok(Some(manifest))
        }
        Err(e) => {
            tracing::error!("[restore] 색인 복원 실패, 이전 색인으로 되돌림: {}", e);
            match roll_back(data_dir, &staging) {
                Ok(()) => {
                    let _ = std::fs::remove_dir_all(&staging);
                    Err(format!("색인 복원에 실패해 이전 색인을 그대로 씁니다. {e}"))
                }
                // 되돌리기도 실패하면 표식을 남겨 다음 시작에서 다시 시도한다
                Err(e2) => Err(format!("색인 복원 실패: {e}. 되돌리기 실패: {e2}")),
            }
        }
    }
}

fn swap_in(data_dir: &Path, staging: &Path, manifest: &BackupManifest) -> Result<(), String> {
    if !staging.join(SWAPPING_MARK).exists() {
        for name in LIVE_FILES {
            let bak = bak_path(data_dir, name);
            if bak.exists() {
                std::fs::remove_file(&bak).map_err(|e| format!("{name}.bak 삭제 실패: {e}"))?;
            }
        }
        std::fs::write(staging.join(SWAPPING_MARK), b"").map_err(|e| e.to_string())?;
    }
    if !staging.join(MOVED_OUT_MARK).exists() {
        for name in LIVE_FILES {
            let live = data_dir.join(name);
            if live.exists() {
                std::fs::rename(&live, bak_path(data_dir, name))
                    .map_err(|e| format!("{name} 비켜 두기 실패: {e}"))?;
            }
        }
        std::fs::write(staging.join(MOVED_OUT_MARK), b"").map_err(|e| e.to_string())?;
    }
    for f in &manifest.files {
        let src = staging.join(&f.name);
        if src.exists() {
            std::fs::rename(&src, data_dir.join(&f.name))
                .map_err(|e| format!("{} 옮기기 실패: {e}", f.name))?;
        }
    }
    for f in &manifest.files {
        let size = std::fs::metadata(data_dir.join(&f.name))
            .map_err(|e| format!("{} 확인 실패: {e}", f.name))?
            .len();
        if size != f.size {
            return Err(format!("{} 크기가 백업과 다릅니다", f.name));
        }
    }
    let conn =
        Connection::open_with_flags(data_dir.join(DB_FILE), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| format!("복원한 DB 를 열 수 없습니다: {e}"))?;
    read_schema_version(&conn).map_err(|e| format!("복원한 DB 확인 실패: {e}"))?;
    Ok(())
}

fn roll_back(data_dir: &Path, staging: &Path) -> Result<(), String> {
    // MOVED_OUT 전이면 라이브 자리에 있는 것은 아직 원본이다 — `.bak` 만 되돌린다.
    // 그 뒤면 라이브 자리의 파일은 전부 복원본이라 지우고 `.bak` 을 되돌린다.
    let moved_out = staging.join(MOVED_OUT_MARK).exists();
    for name in LIVE_FILES {
        let live = data_dir.join(name);
        let bak = bak_path(data_dir, name);
        if moved_out && live.exists() {
            std::fs::remove_file(&live).map_err(|e| format!("{name} 삭제 실패: {e}"))?;
        }
        // 라이브가 아직 있으면(옮기기 전) 그게 원본이다 — 남은 `.bak` 으로 덮지 않는다
        if bak.exists() && !live.exists() {
            std::fs::rename(&bak, &live).map_err(|e| format!("{name} 되돌리기 실패: {e}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    /// 라이브 데이터 폴더: WAL 모드 DB(+ 행 1개) + 벡터 파일 짝
    fn live_dir() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join(DB_FILE);
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        crate::db::migrate_schema(&conn, &db_path).unwrap();
        conn.execute(
            "INSERT INTO watched_folders (path) VALUES (?1)",
            params![r"Z:\NAS\docs"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO files (path, name, file_type, size, modified_at) VALUES (?1, 'a', 'txt', 1, 1)",
            params![r"Z:\NAS\docs\a.txt"],
        )
        .unwrap();
        std::fs::write(dir.path().join(VECTOR_FILE), b"vectors-v1").unwrap();
        std::fs::write(dir.path().join(VECTOR_MAP_FILE), b"{\"map\":1}").unwrap();
        (dir, conn)
    }

    fn paths_in(db: &Path) -> Vec<String> {
        let conn = Connection::open(db).unwrap();
        let mut stmt = conn.prepare("SELECT path FROM files ORDER BY id").unwrap();
        let rows = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<String>>>()
            .unwrap();
        rows
    }

    fn backup(live: &Path, dest: &Path) -> (PathBuf, BackupManifest) {
        let mut flushed = false;
        let r = create_backup(&live.join(DB_FILE), &live.join(VECTOR_FILE), dest, || {
            flushed = true
        })
        .unwrap();
        assert!(flushed, "벡터 저장 콜백이 불려야 한다");
        r
    }

    /// 백업 → 라이브 변경 → 복원 준비 → 시작 시 적용: 백업 시점으로 돌아가고 `.bak`·준비 폴더는 남지 않는다.
    /// 라이브 커넥션을 연 채(WAL 미체크포인트) 백업해도 WAL 에만 있는 행이 사본에 들어가야 한다.
    #[test]
    fn backup_restore_round_trip() {
        let (live, conn) = live_dir();
        let dest = tempfile::tempdir().unwrap();
        let (bdir, manifest) = backup(live.path(), dest.path());

        assert_eq!(manifest.files.len(), 3);
        assert_eq!(manifest.watched_folders, vec![r"Z:\NAS\docs".to_string()]);
        assert_eq!(manifest.schema_version, crate::db::CURRENT_SCHEMA_VERSION);
        assert!(!bdir.join("docufinder.db-wal").exists());
        assert_eq!(
            paths_in(&bdir.join(DB_FILE)),
            vec![r"Z:\NAS\docs\a.txt".to_string()]
        );

        // 백업 뒤 라이브가 바뀐다
        conn.execute(
            "INSERT INTO files (path, name, file_type, size, modified_at) VALUES ('late', 'b', 'txt', 1, 1)",
            [],
        )
        .unwrap();
        drop(conn);
        std::fs::write(live.path().join(VECTOR_FILE), b"vectors-v2-changed").unwrap();

        let staged = stage_restore(&bdir, live.path()).unwrap();
        assert_eq!(staged, manifest);
        assert_eq!(pending_restore(live.path()), Some(manifest.clone()));
        // 준비만으로는 라이브가 그대로다
        assert_eq!(paths_in(&live.path().join(DB_FILE)).len(), 2);

        let applied = apply_staged_restore(live.path()).unwrap();
        assert_eq!(applied, Some(manifest));
        assert_eq!(
            paths_in(&live.path().join(DB_FILE)),
            vec![r"Z:\NAS\docs\a.txt".to_string()]
        );
        assert_eq!(
            std::fs::read(live.path().join(VECTOR_FILE)).unwrap(),
            b"vectors-v1"
        );
        for name in LIVE_FILES {
            assert!(
                !bak_path(live.path(), name).exists(),
                "{name}.bak 이 남았다"
            );
        }
        assert!(!live.path().join(STAGING_DIR).exists());
        assert_eq!(
            apply_staged_restore(live.path()).unwrap(),
            None,
            "두 번 적용되면 안 된다"
        );
    }

    /// 백업 파일이 손상되면 준비 단계에서 거부하고 라이브·준비 폴더를 건드리지 않는다
    #[test]
    fn tampered_backup_is_refused() {
        let (live, conn) = live_dir();
        let dest = tempfile::tempdir().unwrap();
        let (bdir, _) = backup(live.path(), dest.path());
        drop(conn);
        let mut bytes = std::fs::read(bdir.join(VECTOR_FILE)).unwrap();
        bytes[0] ^= 0xff;
        std::fs::write(bdir.join(VECTOR_FILE), bytes).unwrap();

        let err = stage_restore(&bdir, live.path()).unwrap_err();
        assert!(err.contains(VECTOR_FILE), "{err}");
        assert!(!live.path().join(STAGING_DIR).exists());
        assert_eq!(pending_restore(live.path()), None);
    }

    /// manifest 의 파일 이름으로 데이터 폴더 밖을 가리킬 수 없다
    #[test]
    fn manifest_with_unknown_file_is_refused() {
        let (live, conn) = live_dir();
        let dest = tempfile::tempdir().unwrap();
        let (bdir, mut manifest) = backup(live.path(), dest.path());
        drop(conn);
        manifest.files[0].name = "../evil.db".to_string();
        write_manifest(&bdir, &manifest).unwrap();
        assert!(stage_restore(&bdir, live.path()).is_err());
    }

    /// 교체한 DB 가 열리지 않으면 `.bak` 을 되돌려 이전 색인이 그대로 남는다
    #[test]
    fn failed_swap_rolls_back_to_previous_index() {
        let (live, conn) = live_dir();
        let dest = tempfile::tempdir().unwrap();
        let (bdir, _) = backup(live.path(), dest.path());
        drop(conn);
        stage_restore(&bdir, live.path()).unwrap();
        // 준비해 둔 DB 를 같은 크기의 쓰레기로 바꿔 열기 실패를 만든다
        let staged_db = live.path().join(STAGING_DIR).join(DB_FILE);
        let len = std::fs::metadata(&staged_db).unwrap().len() as usize;
        std::fs::write(&staged_db, vec![0x42u8; len]).unwrap();
        std::fs::write(live.path().join(VECTOR_FILE), b"live-vectors").unwrap();

        let err = apply_staged_restore(live.path()).unwrap_err();
        assert!(err.contains("이전 색인"), "{err}");
        assert_eq!(paths_in(&live.path().join(DB_FILE)).len(), 1);
        assert_eq!(
            std::fs::read(live.path().join(VECTOR_FILE)).unwrap(),
            b"live-vectors"
        );
        for name in LIVE_FILES {
            assert!(!bak_path(live.path(), name).exists());
        }
        assert!(!live.path().join(STAGING_DIR).exists());
    }

    /// 라이브 파일을 `.bak` 으로 옮기던 중 꺼졌어도 다음 시작에서 이어서 끝낸다
    #[test]
    fn interrupted_swap_resumes() {
        let (live, conn) = live_dir();
        let dest = tempfile::tempdir().unwrap();
        let (bdir, _) = backup(live.path(), dest.path());
        conn.execute(
            "INSERT INTO files (path, name, file_type, size, modified_at) VALUES ('late', 'b', 'txt', 1, 1)",
            [],
        )
        .unwrap();
        drop(conn);
        stage_restore(&bdir, live.path()).unwrap();
        let staging = live.path().join(STAGING_DIR);
        std::fs::write(staging.join(SWAPPING_MARK), b"").unwrap();
        std::fs::rename(live.path().join(DB_FILE), bak_path(live.path(), DB_FILE)).unwrap();

        apply_staged_restore(live.path()).unwrap().unwrap();
        assert_eq!(paths_in(&live.path().join(DB_FILE)).len(), 1);
        assert!(!bak_path(live.path(), DB_FILE).exists());
    }

    /// 복사하다 만 준비 폴더(READY 없음)는 적용하지 않고 치운다
    #[test]
    fn incomplete_staging_is_discarded() {
        let (live, conn) = live_dir();
        drop(conn);
        let staging = live.path().join(STAGING_DIR);
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join(DB_FILE), b"partial").unwrap();
        assert_eq!(apply_staged_restore(live.path()).unwrap(), None);
        assert!(!staging.exists());
        assert_eq!(paths_in(&live.path().join(DB_FILE)).len(), 1);
    }
}
