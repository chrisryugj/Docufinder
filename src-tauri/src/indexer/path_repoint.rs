//! 감시 폴더 경로 변경 (이슈 #54).
//!
//! 같은 NAS 폴더가 PC 마다 다른 드라이브 문자(`Z:\docs` ↔ `Y:\docs`)나 UNC(`\\nas\share\docs`)로
//! 보이면, 다른 PC 에서 만든 색인을 가져왔을 때 경로가 맞지 않는다. 여기서는 등록된 감시 폴더
//! 하나의 경로 프리픽스만 새 경로로 바꾼다. 실제 재작성은 표현 수렴과 같은
//! `path_reconcile::rewrite_folder_prefixes` 를 쓰므로 재파싱·재임베딩이 없다.

use crate::db;
use crate::indexer::path_reconcile::rewrite_folder_prefixes;
use crate::search::vector::VectorIndex;
use crate::utils::folder_scope::{normalize_scope_prefix, path_in_scope};
use rusqlite::Connection;

#[derive(Debug, PartialEq, Eq)]
pub enum RepointError {
    /// 옛 경로가 감시 폴더 목록에 없음
    NotWatched(String),
    /// 옛 경로와 새 경로가 완전히 같음
    Unchanged,
    /// 새 경로가 옛 경로 안에 있거나 옛 경로를 품음
    NestedInOld,
    /// 새 경로가 다른 감시 폴더와 겹침 (같음·상위·하위)
    Overlaps(String),
    Db(String),
}

impl std::fmt::Display for RepointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotWatched(p) => write!(f, "등록된 감시 폴더가 아닙니다: {p}"),
            Self::Unchanged => write!(f, "새 경로가 지금 경로와 같습니다"),
            Self::NestedInOld => {
                write!(f, "새 경로가 지금 경로의 상위나 하위 폴더입니다")
            }
            Self::Overlaps(p) => write!(f, "다른 감시 폴더와 겹칩니다: {p}"),
            Self::Db(e) => write!(f, "DB 처리 실패: {e}"),
        }
    }
}

impl From<rusqlite::Error> for RepointError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepointResult {
    pub files_moved: usize,
    pub files_merged: usize,
}

/// 비교용 키: 대소문자·구분자·후행 구분자 무시.
fn scope_key(path: &str) -> Option<String> {
    normalize_scope_prefix(path)
}

/// 감시 폴더 `old_path` 를 `new_path` 로 바꾼다. 디스크 확인(존재·디렉터리·시스템 폴더)은
/// 호출자 몫이고, 여기서는 DB 규칙만 본다.
///
/// - `old_path` 는 watched_folders 에 있어야 한다(원문 일치, 없으면 표현 무시 비교).
/// - 새 경로가 다른 감시 폴더와 같거나 그 상위·하위면 거부한다. 합쳐지면 행이 섞인다.
/// - 옛·새 경로가 표현만 다르면(대소문자·구분자) 허용하고, 상위·하위 관계면 거부한다.
pub fn repoint_watched_folder(
    conn: &Connection,
    old_path: &str,
    new_path: &str,
    vector_index: Option<&VectorIndex>,
) -> Result<RepointResult, RepointError> {
    let folders = db::get_watched_folders(conn)?;
    let stored_old = folders
        .iter()
        .find(|f| f.as_str() == old_path)
        .or_else(|| {
            let key = scope_key(old_path);
            folders.iter().find(|f| scope_key(f) == key)
        })
        .cloned()
        .ok_or_else(|| RepointError::NotWatched(old_path.to_string()))?;

    if stored_old == new_path {
        return Err(RepointError::Unchanged);
    }
    let same_folder = scope_key(&stored_old) == scope_key(new_path);
    if !same_folder
        && (path_in_scope(new_path, &stored_old) || path_in_scope(&stored_old, new_path))
    {
        return Err(RepointError::NestedInOld);
    }
    // path_in_scope 는 하위만 본다(같은 경로는 false) — 같은 폴더는 키로 따로 잡는다
    let new_key = scope_key(new_path);
    for other in folders.iter().filter(|f| **f != stored_old) {
        if scope_key(other) == new_key
            || path_in_scope(new_path, other)
            || path_in_scope(other, new_path)
        {
            return Err(RepointError::Overlaps(other.clone()));
        }
    }

    let (files_moved, files_merged) = rewrite_folder_prefixes(
        conn,
        std::slice::from_ref(&stored_old),
        new_path,
        vector_index,
    )?;
    tracing::info!(
        "[repoint] {} → {}: 이관 {}건, 중복 병합 {}건",
        stored_old,
        new_path,
        files_moved,
        files_merged
    );
    Ok(RepointResult {
        files_moved,
        files_merged,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    fn test_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("t.db");
        let conn = Connection::open(&db_path).unwrap();
        db::migrate_schema(&conn, &db_path).unwrap();
        (dir, conn)
    }

    fn add_folder(conn: &Connection, path: &str) {
        conn.execute(
            "INSERT INTO watched_folders (path, is_favorite, indexing_status, last_synced_at) \
             VALUES (?1, 1, 'completed', 123)",
            params![path],
        )
        .unwrap();
    }

    fn add_file(conn: &Connection, path: &str) -> (i64, i64) {
        conn.execute(
            "INSERT INTO files (path, name, file_type, size, modified_at, fts_indexed_at) \
             VALUES (?1, 'n', 'txt', 1, 1700000000, 1)",
            params![path],
        )
        .unwrap();
        let fid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO chunks (file_id, chunk_index, start_offset, end_offset, content) \
             VALUES (?1, 0, 0, 1, '본문')",
            params![fid],
        )
        .unwrap();
        let cid = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO chunks_fts (rowid, content) VALUES (?1, '본문')",
            params![cid],
        )
        .unwrap();
        (fid, cid)
    }

    fn file_paths(conn: &Connection) -> Vec<String> {
        let mut stmt = conn.prepare("SELECT path FROM files ORDER BY id").unwrap();
        let rows = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<String>>>()
            .unwrap();
        rows
    }

    fn one(conn: &Connection, sql: &str) -> String {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    /// Windows: 다른 드라이브 문자로 바꾸면 files·bookmarks·file_tags·watched_folders 가 함께
    /// 옮겨지고, 청크·FTS·폴더 속성(즐겨찾기·상태)은 그대로다. 다른 폴더는 건드리지 않는다.
    #[test]
    fn repoints_windows_drive_letter_across_tables() {
        let (_d, conn) = test_db();
        add_folder(&conn, r"Z:\NAS\문서");
        add_folder(&conn, r"C:\Local");
        let (fid, cid) = add_file(&conn, r"Z:\NAS\문서\2026\보고서.hwpx");
        add_file(&conn, r"z:\nas\문서\a.txt"); // 대소문자가 다른 옛 표현도 같이 옮긴다
        add_file(&conn, r"C:\Local\keep.txt");
        add_file(&conn, r"Z:\NAS\문서-old\x.txt"); // 이름만 비슷한 옆 폴더는 건드리면 안 된다
        conn.execute(
            "INSERT INTO bookmarks (file_path, file_name, created_at) VALUES (?1, 'b', 1)",
            params![r"Z:\NAS\문서\2026\보고서.hwpx"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO file_tags (file_path, tag) VALUES (?1, '예산')",
            params![r"Z:\NAS\문서\2026\보고서.hwpx"],
        )
        .unwrap();

        let r = repoint_watched_folder(&conn, r"Z:\NAS\문서", r"Y:\NAS\문서", None).unwrap();
        assert_eq!(r.files_moved, 2);

        assert_eq!(
            file_paths(&conn),
            vec![
                r"Y:\NAS\문서\2026\보고서.hwpx".to_string(),
                r"Y:\NAS\문서\a.txt".to_string(),
                r"C:\Local\keep.txt".to_string(),
                r"Z:\NAS\문서-old\x.txt".to_string(),
            ]
        );
        assert_eq!(
            one(&conn, "SELECT file_path FROM bookmarks"),
            r"Y:\NAS\문서\2026\보고서.hwpx"
        );
        assert_eq!(
            one(&conn, "SELECT file_path FROM file_tags"),
            r"Y:\NAS\문서\2026\보고서.hwpx"
        );
        let (fav, status, synced): (i64, String, i64) = conn
            .query_row(
                "SELECT is_favorite, indexing_status, last_synced_at FROM watched_folders WHERE path = ?",
                params![r"Y:\NAS\문서"],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((fav, status.as_str(), synced), (1, "completed", 123));
        let cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM chunks c JOIN chunks_fts f ON f.rowid = c.id \
                 WHERE c.file_id = ?1 AND c.id = ?2",
                params![fid, cid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cnt, 1, "청크·FTS 는 file_id 로 그대로 연결돼야 한다");
    }

    /// Windows: 드라이브 문자 → UNC
    #[test]
    fn repoints_drive_to_unc() {
        let (_d, conn) = test_db();
        add_folder(&conn, r"Z:\docs");
        add_file(&conn, r"Z:\docs\sub\a.pdf");
        repoint_watched_folder(&conn, r"Z:\docs", r"\\nas\share\docs", None).unwrap();
        assert_eq!(
            file_paths(&conn),
            vec![r"\\nas\share\docs\sub\a.pdf".to_string()]
        );
        assert_eq!(
            one(&conn, "SELECT path FROM watched_folders"),
            r"\\nas\share\docs"
        );
    }

    /// macOS: POSIX 경로는 구분자를 그대로 둔다(`\` 는 파일명 문자일 수 있다)
    #[test]
    fn repoints_posix_paths() {
        let (_d, conn) = test_db();
        add_folder(&conn, "/Volumes/NAS/docs");
        add_file(&conn, "/Volumes/NAS/docs/2026/a\\b.txt");
        repoint_watched_folder(&conn, "/Volumes/NAS/docs", "/Users/me/nas/docs", None).unwrap();
        assert_eq!(
            file_paths(&conn),
            vec!["/Users/me/nas/docs/2026/a\\b.txt".to_string()]
        );
        assert_eq!(
            one(&conn, "SELECT path FROM watched_folders"),
            "/Users/me/nas/docs"
        );
    }

    /// Windows 에서 만든 색인을 macOS 경로로 옮기면 하위 경로 구분자도 `/` 로 바뀐다
    #[test]
    fn repoints_windows_index_to_posix() {
        let (_d, conn) = test_db();
        add_folder(&conn, r"Z:\docs");
        add_file(&conn, r"Z:\docs\sub\a.pdf");
        repoint_watched_folder(&conn, r"Z:\docs", "/Volumes/docs", None).unwrap();
        assert_eq!(
            file_paths(&conn),
            vec!["/Volumes/docs/sub/a.pdf".to_string()]
        );
    }

    /// 다른 감시 폴더와 같거나 상위·하위면 거부하고 아무것도 바꾸지 않는다
    #[test]
    fn refuses_overlap_with_other_watched_folder() {
        let (_d, conn) = test_db();
        add_folder(&conn, r"Z:\docs");
        add_folder(&conn, r"Y:\work");
        add_file(&conn, r"Z:\docs\a.txt");

        for target in [r"Y:\work", r"y:/WORK/", r"Y:\work\sub", r"Y:\"] {
            let err = repoint_watched_folder(&conn, r"Z:\docs", target, None).unwrap_err();
            assert_eq!(
                err,
                RepointError::Overlaps(r"Y:\work".to_string()),
                "{target}"
            );
        }
        assert_eq!(file_paths(&conn), vec![r"Z:\docs\a.txt".to_string()]);
        assert_eq!(
            repoint_watched_folder(&conn, r"Z:\docs", r"Z:\docs\inner", None).unwrap_err(),
            RepointError::NestedInOld
        );
        assert_eq!(
            repoint_watched_folder(&conn, r"Z:\docs", r"Z:\docs", None).unwrap_err(),
            RepointError::Unchanged
        );
        assert!(matches!(
            repoint_watched_folder(&conn, r"Q:\none", r"X:\new", None).unwrap_err(),
            RepointError::NotWatched(_)
        ));
        assert_eq!(file_paths(&conn), vec![r"Z:\docs\a.txt".to_string()]);
    }

    /// 표현만 다른 경로(대소문자)로 바꾸는 것은 허용
    #[test]
    fn allows_case_only_change() {
        let (_d, conn) = test_db();
        add_folder(&conn, r"z:\docs");
        add_file(&conn, r"z:\docs\a.txt");
        repoint_watched_folder(&conn, r"z:\docs", r"Z:\Docs", None).unwrap();
        assert_eq!(file_paths(&conn), vec![r"Z:\Docs\a.txt".to_string()]);
    }
}
