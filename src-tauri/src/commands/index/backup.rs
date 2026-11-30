//! Index Backup Commands - 색인 백업·복원 준비·감시 폴더 경로 변경 (이슈 #54)
//!
//! 실제 작업은 `db::index_backup`(파일)과 `indexer::path_repoint`(DB 경로 재작성)에 있다.

use super::*;
use crate::db::index_backup::{self, BackupManifest};

#[derive(Debug, Serialize)]
pub struct IndexBackupInfo {
    /// 백업 폴더(백업 직후) 또는 원본 백업의 생성 시각 정보(복원 준비)
    pub path: Option<String>,
    pub created_at: String,
    pub app_version: String,
    pub total_bytes: u64,
    pub has_vectors: bool,
    pub watched_folders: Vec<String>,
}

impl IndexBackupInfo {
    fn from_manifest(m: BackupManifest, path: Option<String>) -> Self {
        Self {
            path,
            total_bytes: m.files.iter().map(|f| f.size).sum(),
            has_vectors: m.files.iter().any(|f| f.name == index_backup::VECTOR_FILE),
            created_at: m.created_at,
            app_version: m.app_version,
            watched_folders: m.watched_folders,
        }
    }
}

fn data_dir_of(db_path: &Path) -> ApiResult<PathBuf> {
    db_path
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| ApiError::InvalidPath(db_path.display().to_string()))
}

/// 색인을 `dest_dir` 아래 새 폴더에 백업한다. 인덱싱 중이면 거부한다.
#[tauri::command]
pub async fn backup_index(
    dest_dir: String,
    state: State<'_, RwLock<AppContainer>>,
) -> ApiResult<IndexBackupInfo> {
    let (db_path, vector_index_path, vector_index, busy) = {
        let c = state.read()?;
        (
            c.db_path.clone(),
            c.vector_index_path.clone(),
            c.get_vector_index().ok(),
            c.is_indexing_busy(),
        )
    };
    if busy {
        return Err(ApiError::Validation(
            "인덱싱 중에는 백업할 수 없습니다. 끝난 뒤 다시 시도하세요.".into(),
        ));
    }

    // 감시가 쓰는 증분 변경이 스냅샷과 벡터 복사 사이에 끼지 않게 잠시 멈춘다
    pause_watching(&state);
    let db_for_task = db_path.clone();
    let result = tokio::task::spawn_blocking(move || {
        index_backup::create_backup(
            &db_for_task,
            &vector_index_path,
            Path::new(&dest_dir),
            || {
                if let Some(vi) = vector_index {
                    if let Err(e) = vi.save() {
                        tracing::warn!("[backup] 벡터 인덱스 저장 실패: {}", e);
                    }
                }
            },
        )
    })
    .await;
    resume_watching(&state, &db_path);

    let (dir, manifest) = result?.map_err(ApiError::Validation)?;
    tracing::info!("[backup] 색인 백업 완료: {}", dir.display());
    Ok(IndexBackupInfo::from_manifest(
        manifest,
        Some(dir.to_string_lossy().into_owned()),
    ))
}

/// 백업 폴더를 검증해 복원을 준비한다. 앱을 다시 시작하면 적용된다.
#[tauri::command]
pub async fn stage_index_restore(
    backup_dir: String,
    state: State<'_, RwLock<AppContainer>>,
) -> ApiResult<IndexBackupInfo> {
    let data_dir = data_dir_of(&state.read()?.db_path)?;
    let manifest = tokio::task::spawn_blocking(move || {
        index_backup::stage_restore(Path::new(&backup_dir), &data_dir)
    })
    .await?
    .map_err(ApiError::Validation)?;
    Ok(IndexBackupInfo::from_manifest(manifest, None))
}

/// 다음 시작 때 적용될 복원 정보 (없으면 null)
#[tauri::command]
pub async fn get_pending_index_restore(
    state: State<'_, RwLock<AppContainer>>,
) -> ApiResult<Option<IndexBackupInfo>> {
    let data_dir = data_dir_of(&state.read()?.db_path)?;
    Ok(index_backup::pending_restore(&data_dir).map(|m| IndexBackupInfo::from_manifest(m, None)))
}

/// 준비해 둔 복원 취소
#[tauri::command]
pub async fn cancel_index_restore(state: State<'_, RwLock<AppContainer>>) -> ApiResult<bool> {
    let data_dir = data_dir_of(&state.read()?.db_path)?;
    Ok(index_backup::cancel_restore(&data_dir)?)
}

/// 앱 종료 (복원 적용을 위해) — 트레이 '종료'와 같은 절차
#[tauri::command]
pub async fn quit_app(app_handle: AppHandle) -> ApiResult<()> {
    tokio::task::spawn_blocking(move || crate::shutdown::graceful_shutdown(&app_handle)).await?;
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct RepointFolderResult {
    pub old_path: String,
    pub new_path: String,
    pub files_moved: usize,
    pub files_merged: usize,
}

/// 감시 폴더 경로 변경 — 색인 내용은 그대로 두고 경로만 바꾼다(재파싱·재임베딩 없음).
/// 다른 PC 에서 가져온 색인의 NAS 경로(드라이브 문자·UNC)를 이 PC 경로로 맞출 때 쓴다.
#[tauri::command]
pub async fn repoint_folder(
    old_path: String,
    new_path: String,
    app_handle: AppHandle,
    state: State<'_, RwLock<AppContainer>>,
) -> ApiResult<RepointFolderResult> {
    let new = Path::new(&new_path);
    if !new.is_dir() {
        return Err(ApiError::PathNotFound(new_path));
    }
    let canonical = canonicalize_best_effort(new);
    crate::constants::validate_watch_path(&canonical)
        .map_err(|msg| ApiError::AccessDenied(msg.to_string()))?;
    probe_network_path(&canonical).await?;
    let new_str = canonical.to_string_lossy().into_owned();

    let (db_path, vector_index, busy) = {
        let c = state.read()?;
        (
            c.db_path.clone(),
            c.get_vector_index().ok(),
            c.is_indexing_busy(),
        )
    };
    if busy {
        return Err(ApiError::Validation(
            "인덱싱 중에는 경로를 바꿀 수 없습니다. 끝난 뒤 다시 시도하세요.".into(),
        ));
    }

    stop_file_watching(&state, Path::new(&old_path))?;
    pause_watching(&state);
    let (db_for_task, old_for_task, new_for_task) =
        (db_path.clone(), old_path.clone(), new_str.clone());
    let result = tokio::task::spawn_blocking(move || {
        let conn = crate::db::get_connection(&db_for_task)?;
        let r = crate::indexer::path_repoint::repoint_watched_folder(
            &conn,
            &old_for_task,
            &new_for_task,
            vector_index.as_deref(),
        )
        .map_err(|e| ApiError::Validation(e.to_string()))?;
        // 중복 병합으로 지운 행의 벡터 제거분을 디스크에 남긴다
        if r.files_merged > 0 {
            if let Some(vi) = &vector_index {
                if let Err(e) = vi.save() {
                    tracing::warn!("[repoint] 벡터 인덱스 저장 실패: {}", e);
                }
            }
        }
        Ok::<_, ApiError>(r)
    })
    .await;
    // 성공·실패와 무관하게 DB 의 감시 폴더 목록(새 경로 또는 옛 경로)으로 감시를 되살린다
    resume_watching(&state, &db_path);
    let r = result??;

    refresh_filename_cache(&state);
    let _ = app_handle.emit("folders-changed", &new_str);
    Ok(RepointFolderResult {
        old_path,
        new_path: new_str,
        files_moved: r.files_moved,
        files_merged: r.files_merged,
    })
}
