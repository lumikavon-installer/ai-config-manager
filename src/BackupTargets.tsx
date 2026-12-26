import { invoke } from "@tauri-apps/api/core";
import { useEffect, useId, useRef, useState } from "react";
import { backupTargetErrorText, backupTargetsCopy, backupTargetStatusText } from "./backupTargetsCopy";
import { messages } from "./i18n";
import type { Language, SyncView } from "./types";
import "./backupTargets.css";

const WINDOWS_DEFAULT_DIRECTORY = "D:\\@aiconfig";

type BackupTargetStatus = NonNullable<SyncView["backup_targets"]>[number];
type BackupTarget = Pick<BackupTargetStatus, "kind" | "location">;
type TargetDraft = BackupTarget & { id: string };

export function backupTargetsOf(sync: SyncView) {
  return sync.backup_targets ?? [];
}

export function canRunDirectoryBackup(sync: SyncView) {
  return sync.encryption_secret_present && backupTargetsOf(sync).length > 0 && sync.items.some((item) => item.enabled);
}

const targetKey = ({ kind, location }: BackupTarget) => `${kind}:${location}`;

function sameTargets(rows: BackupTarget[], saved: BackupTarget[]) {
  return rows.length === saved.length && rows.every((row, index) => targetKey(row) === targetKey(saved[index]));
}

function validSshDirectory(location: string) {
  if (!/^ssh:\/\/[^/]+\/.+$/.test(location) || /[\s?#\\]/.test(location)) return false;
  try {
    const url = new URL(location);
    const authority = location.slice("ssh://".length).split("/", 1)[0];
    return !!url.hostname && !url.password && !authority.includes(":@") &&
      (!authority.includes("@") || /^[A-Za-z0-9._][A-Za-z0-9._-]*$/.test(url.username)) &&
      !authority.endsWith(":") && (url.port === "" || Number(url.port) > 0);
  } catch {
    return false;
  }
}

function savedLocation(target: BackupTarget) {
  return target.kind === "ssh" && !validSshDirectory(target.location) ? "" : target.location;
}

export default function BackupTargets({ sync, language, busy, platform, onSaved, onDirtyChange, onSavingChange }: {
  sync: SyncView;
  language: Language;
  busy: boolean;
  platform?: string;
  onSaved?: (view: SyncView) => void;
  onDirtyChange?: (dirty: boolean) => void;
  onSavingChange?: (saving: boolean) => void;
}) {
  const t = backupTargetsCopy[language];
  const shared = messages[language];
  const fieldId = useId();
  const nextId = useRef(0);
  const savingRef = useRef(false);
  const [draft, setDraft] = useState<TargetDraft[] | null>(null);
  const [secret, setSecret] = useState("");
  const [saving, setSaving] = useState(false);
  const [feedback, setFeedback] = useState<{ text: string; error?: boolean } | null>(null);
  const [response, setResponse] = useState<{ source: SyncView; value: SyncView } | null>(null);
  const current = response?.source === sync ? response.value : sync;
  const saved = backupTargetsOf(current);
  const rows = draft ?? saved.map((target) => ({ ...target, location: savedLocation(target), id: targetKey(target) }));
  const dirty = draft !== null || !!secret;
  const windows = platform ? platform === "windows" : /Windows/.test(navigator.userAgent);
  const disabled = busy || sync.running || saving;

  useEffect(() => onDirtyChange?.(dirty), [dirty, onDirtyChange]);

  function edit(rows: TargetDraft[]) {
    setDraft(sameTargets(rows, saved) ? null : rows);
    setFeedback(null);
  }

  function add(kind: BackupTarget["kind"]) {
    const location = kind === "local" && windows && !rows.some((row) => row.kind === "local") ? WINDOWS_DEFAULT_DIRECTORY : "";
    edit([...rows, { id: `new-${nextId.current++}`, kind, location }]);
  }

  async function save() {
    if (disabled || savingRef.current || !dirty) return;
    const targets = rows.map(({ kind, location }) => ({
      kind, location: location.trim() || (kind === "local" && windows ? WINDOWS_DEFAULT_DIRECTORY : ""),
    }));
    const localAbsolute = windows ? /^(?:\\\\\?\\)?[a-z]:[\\/]/i : /^\//;
    const invalid = targets.find(({ kind, location }) => /[\u0000-\u001f\u007f]/.test(location) ||
      !(kind === "local" ? localAbsolute.test(location) : validSshDirectory(location)));
    const error = invalid ? (invalid.kind === "local" ? t.localInvalid : t.sshInvalid) :
      new Set(targets.map(targetKey)).size !== targets.length ? t.duplicate :
      targets.length && (secret ? Array.from(secret).length < 8 : !current.encryption_secret_present) ? shared.syncPasswordInvalid : null;
    if (error) {
      setFeedback({ text: error, error: true });
      return;
    }
    savingRef.current = true;
    setSaving(true);
    onSavingChange?.(true);
    setFeedback(null);
    try {
      const value = await invoke<SyncView>("sync_save_backup_targets", {
        targets, encryptionSecret: targets.length ? secret || null : null,
      });
      setResponse({ source: sync, value });
      setDraft(null);
      setSecret("");
      setFeedback({ text: t.saved });
      onSaved?.(value);
    } catch (error) {
      const code = typeof error === "object" && error && "code" in error ? error.code : null;
      const backupError = typeof code === "string" ? backupTargetErrorText(code, language) : undefined;
      const text = code === "SYNC_VAULT" ? shared.syncVaultError : code === "SYNC_BUSY" ? shared.syncBusy :
        code === "SYNC_DUPLICATE" ? t.duplicate : code === "SYNC_PASSWORD" ? shared.syncPasswordInvalid : backupError ?? t.saveError;
      setFeedback({ text, error: true });
    } finally {
      savingRef.current = false;
      setSaving(false);
      onSavingChange?.(false);
    }
  }

  return <section className="card sync-card backup-targets" aria-labelledby={`${fieldId}-title`} aria-busy={saving}>
    <div className="card-top">
      <h2 id={`${fieldId}-title`}>{t.title}</h2>
      {dirty && <span className="badge warning">{shared.unsaved}</span>}
    </div>
    <p className="sync-intro">{t.intro}</p>
    {!rows.length && <p className="sync-message">{t.empty}</p>}
    <form noValidate onSubmit={(event) => { event.preventDefault(); void save(); }}>
      <fieldset disabled={disabled}>
        {!!rows.length && <ul className="backup-target-list">
          {rows.map((row, index) => {
            const id = `${fieldId}-${index}`;
            const label = row.kind === "local" ? t.local : t.ssh;
            const status = saved.find((target) => targetKey(target) === targetKey(row));
            const lastSuccess = status?.last_synced_at ? Date.parse(status.last_synced_at) : NaN;
            const timestamp = Number.isFinite(lastSuccess) ? new Date(lastSuccess).toISOString() : null;
            return <li key={row.id}>
              <label htmlFor={id}>{label}</label>
              <div className="backup-target-row">
                <input id={id} value={row.location} autoComplete="off" spellCheck={false}
                  placeholder={row.kind === "local" ? (windows ? WINDOWS_DEFAULT_DIRECTORY : "/path/to/backups") : "ssh://backup@example.com/srv/backups"}
                  aria-describedby={`${id}-help`}
                  onChange={(event) => edit(rows.map((target) => target.id === row.id ? { ...row, location: event.target.value } : target))} />
                <button type="button" aria-label={`${t.remove} (${label} ${index + 1})`}
                  onClick={() => edit(rows.filter((target) => target.id !== row.id))}>{t.remove}</button>
              </div>
              <small id={`${id}-help`}>{row.kind === "local" ? t.localHelp : t.sshHelp}</small>
              {status && <div className="backup-target-status">
                 {timestamp ? <small>{t.lastSuccess} <time dateTime={timestamp}>{timestamp}</time></small>
                   : status.error_code !== "BACKUP_COMMIT_UNCERTAIN" && <small>{t.pending}</small>}
                 {status.error_code && <small className="backup-target-error">{backupTargetStatusText(status.error_code, language)}</small>}
              </div>}
            </li>;
          })}
        </ul>}
        <div className="actions">
          <button type="button" onClick={() => add("local")}>{t.addLocal}</button>
          <button type="button" onClick={() => add("ssh")}>{t.addSsh}</button>
        </div>
        {!!rows.length && <>
          <label htmlFor={`${fieldId}-secret`}>{t.secret}</label>
          <input id={`${fieldId}-secret`} type="password" autoComplete="new-password" spellCheck={false}
            aria-describedby={`${fieldId}-secret-help`} value={secret}
            placeholder={current.encryption_secret_present ? shared.syncPasswordSaved : ""}
            onChange={(event) => { setSecret(event.target.value); setFeedback(null); }} />
          <small id={`${fieldId}-secret-help`}>{t.secretHelp}</small>
        </>}
      </fieldset>
      {feedback && <p className={`status${feedback.error ? " error" : ""}`} role={feedback.error ? "alert" : "status"}>{feedback.text}</p>}
      <div className="actions"><button type="submit" className="primary" disabled={disabled || !dirty}>{saving ? shared.saving : t.save}</button></div>
    </form>
  </section>;
}
