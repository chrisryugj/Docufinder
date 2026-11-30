import { useState, useEffect, useCallback } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ask, open } from "@tauri-apps/plugin-dialog";
import { Button } from "../ui/Button";
import { Dropdown } from "../ui/Dropdown";
import { invokeWithTimeout, IPC_TIMEOUT } from "../../utils/invokeWithTimeout";
import { formatFileSize } from "../../utils/formatFileSize";
import { getErrorMessage } from "../../types/error";
import type { WatchedFolderInfo } from "../../types/index";

/** 백엔드 commands::index::backup::IndexBackupInfo */
interface IndexBackupInfo {
  path: string | null;
  created_at: string;
  app_version: string;
  total_bytes: number;
  has_vectors: boolean;
  watched_folders: string[];
}

interface RepointFolderResult {
  old_path: string;
  new_path: string;
  files_moved: number;
  files_merged: number;
}

interface IndexBackupSectionProps {
  setError?: (error: string | null) => void;
}

function formatCreatedAt(iso: string): string {
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? iso : d.toLocaleString("ko-KR");
}

/**
 * 색인 백업·복원·폴더 경로 바꾸기 (이슈 #54).
 * 백업·복원은 시간이 오래 걸릴 수 있어(수 GB DB 해시) 타임아웃 없이 invoke 한다.
 */
export function IndexBackupSection({ setError }: IndexBackupSectionProps) {
  const [busy, setBusy] = useState<"backup" | "restore" | "repoint" | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  const [pending, setPending] = useState<IndexBackupInfo | null>(null);
  const [folders, setFolders] = useState<string[]>([]);
  const [selectedFolder, setSelectedFolder] = useState("");

  const loadFolders = useCallback(async () => {
    try {
      const infos = await invokeWithTimeout<WatchedFolderInfo[]>("get_folders_with_info", undefined, IPC_TIMEOUT.SETTINGS);
      const paths = infos.map((i) => i.path);
      setFolders(paths);
      setSelectedFolder((cur) => (paths.includes(cur) ? cur : paths[0] ?? ""));
    } catch {
      setFolders([]);
    }
  }, []);

  useEffect(() => {
    loadFolders();
    invokeWithTimeout<IndexBackupInfo | null>("get_pending_index_restore", undefined, IPC_TIMEOUT.SETTINGS)
      .then(setPending)
      .catch(() => {});
  }, [loadFolders]);

  const handleBackup = async () => {
    const dest = await open({ directory: true, multiple: false, title: "백업을 저장할 폴더 선택" });
    if (!dest) return;
    setBusy("backup");
    setMessage("백업 중입니다. 색인이 크면 몇 분 걸릴 수 있습니다.");
    try {
      const info = await invoke<IndexBackupInfo>("backup_index", { destDir: dest as string });
      setMessage(`백업했습니다 (${formatFileSize(info.total_bytes)}): ${info.path ?? ""}`);
    } catch (err) {
      setMessage(null);
      setError?.(`백업 실패: ${getErrorMessage(err)}`);
    } finally {
      setBusy(null);
    }
  };

  const handleRestore = async () => {
    const src = await open({ directory: true, multiple: false, title: "복원할 백업 폴더 선택 (Anything-index-...)" });
    if (!src) return;
    const ok = await ask(
      "지금 색인을 이 백업으로 바꿉니다.\n백업을 확인해 준비해 두고, 앱을 다시 시작할 때 적용합니다.\n적용 전까지는 지금 색인을 그대로 씁니다.",
      { title: "색인 복원", kind: "warning", okLabel: "준비", cancelLabel: "취소" },
    );
    if (!ok) return;
    setBusy("restore");
    setMessage("백업 파일을 확인하는 중입니다.");
    try {
      const info = await invoke<IndexBackupInfo>("stage_index_restore", { backupDir: src as string });
      setPending(info);
      setMessage(null);
    } catch (err) {
      setMessage(null);
      setError?.(`복원 준비 실패: ${getErrorMessage(err)}`);
    } finally {
      setBusy(null);
    }
  };

  const handleCancelRestore = async () => {
    try {
      await invokeWithTimeout("cancel_index_restore", undefined, IPC_TIMEOUT.SETTINGS);
      setPending(null);
    } catch (err) {
      setError?.(`복원 취소 실패: ${getErrorMessage(err)}`);
    }
  };

  const handleQuit = async () => {
    try {
      await invoke("quit_app");
    } catch (err) {
      setError?.(`종료 실패: ${getErrorMessage(err)}`);
    }
  };

  const handleRepoint = async () => {
    if (!selectedFolder) return;
    const dest = await open({ directory: true, multiple: false, title: "이 PC에서 같은 폴더의 위치 선택" });
    if (!dest) return;
    const newPath = dest as string;
    const ok = await ask(
      `폴더 경로를 바꿉니다. 다시 인덱싱하지 않고 경로만 바꿉니다.\n\n지금: ${selectedFolder}\n새 경로: ${newPath}\n\n두 경로가 같은 폴더(같은 NAS 공유)여야 합니다.`,
      { title: "폴더 경로 바꾸기", kind: "warning", okLabel: "바꾸기", cancelLabel: "취소" },
    );
    if (!ok) return;
    setBusy("repoint");
    setMessage("경로를 바꾸는 중입니다.");
    try {
      const r = await invoke<RepointFolderResult>("repoint_folder", { oldPath: selectedFolder, newPath });
      setMessage(
        `파일 ${(r.files_moved + r.files_merged).toLocaleString()}개의 경로를 바꿨습니다: ${r.new_path}\n다음 자동 동기화 때 바뀐 파일만 다시 읽습니다.`,
      );
      await loadFolders();
    } catch (err) {
      setMessage(null);
      setError?.(`경로 바꾸기 실패: ${getErrorMessage(err)}`);
    } finally {
      setBusy(null);
    }
  };

  const labelStyle = { color: "var(--color-text-secondary)" };
  const mutedStyle = { color: "var(--color-text-muted)" };

  return (
    <div className="space-y-3">
      <div className="flex items-center justify-between">
        <div>
          <label className="text-sm font-medium" style={labelStyle}>색인 백업</label>
          <p className="text-xs" style={mutedStyle}>색인(DB·벡터)을 폴더에 복사합니다. 원본 문서는 복사하지 않습니다.</p>
        </div>
        <Button variant="ghost" size="sm" isLoading={busy === "backup"} disabled={busy !== null} onClick={handleBackup}>
          백업
        </Button>
      </div>

      <div className="flex items-center justify-between">
        <div>
          <label className="text-sm font-medium" style={labelStyle}>색인 복원</label>
          <p className="text-xs" style={mutedStyle}>백업 폴더를 고르면 앱을 다시 시작할 때 적용합니다.</p>
        </div>
        <Button variant="ghost" size="sm" isLoading={busy === "restore"} disabled={busy !== null} onClick={handleRestore}>
          복원
        </Button>
      </div>

      {pending && (
        <div
          className="p-2.5 rounded-md space-y-2"
          style={{ backgroundColor: "var(--color-bg-primary)", border: "1px solid var(--color-border)" }}
        >
          <p className="text-xs leading-relaxed" style={{ color: "var(--color-text-primary)" }}>
            {formatCreatedAt(pending.created_at)}에 만든 백업(v{pending.app_version}, {formatFileSize(pending.total_bytes)})을
            복원할 준비가 됐습니다. 앱을 종료했다가 다시 열면 적용됩니다.
            {!pending.has_vectors && " 이 백업에는 벡터가 없어 AI 검색용 벡터는 다시 만들어야 합니다."}
          </p>
          {pending.watched_folders.length > 0 && (
            <p className="text-2xs leading-snug whitespace-pre-wrap" style={mutedStyle}>
              {`백업의 감시 폴더:\n${pending.watched_folders.join("\n")}\n이 PC에서 경로가 다르면 복원 뒤 아래 '폴더 경로 바꾸기'로 맞추세요.`}
            </p>
          )}
          <div className="flex justify-end gap-2">
            <Button variant="ghost" size="sm" onClick={handleCancelRestore}>
              복원 취소
            </Button>
            <Button variant="secondary" size="sm" onClick={handleQuit}>
              지금 종료
            </Button>
          </div>
        </div>
      )}

      <div>
        <label className="text-sm font-medium" style={labelStyle}>폴더 경로 바꾸기</label>
        <p className="text-xs mb-1" style={mutedStyle}>
          NAS 드라이브 문자나 공유 경로가 바뀌었을 때 씁니다. 다시 인덱싱하지 않습니다.
        </p>
        <div className="flex items-center gap-2">
          <div className="flex-1 min-w-0">
            <Dropdown
              options={folders.map((f) => ({ value: f, label: f }))}
              value={selectedFolder}
              onChange={setSelectedFolder}
              placeholder="등록된 폴더 없음"
              disabled={folders.length === 0 || busy !== null}
            />
          </div>
          <Button
            variant="ghost"
            size="sm"
            isLoading={busy === "repoint"}
            disabled={!selectedFolder || busy !== null}
            onClick={handleRepoint}
          >
            새 위치 선택
          </Button>
        </div>
      </div>

      {message && (
        <p className="text-2xs whitespace-pre-wrap" style={mutedStyle}>
          {message}
        </p>
      )}
    </div>
  );
}
