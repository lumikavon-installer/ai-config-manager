import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import type { ComponentProps } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import App from "./App";
import BackupTargets from "./BackupTargets";
import SyncPanels, { EMPTY_APPLICATION, policyDraftOf } from "./SyncPanels";
import type { Language, SyncView } from "./types";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke, isTauri: () => true }));
vi.mock("@tauri-apps/api/event", () => ({ listen: async () => () => {} }));

const defaultDirectory = "D:\\@aiconfig";
const sshDirectory = "ssh://backup@backups.example:2222/srv/backup";
const localTarget = { kind: "local", location: defaultDirectory, last_synced_at: null, error_code: null } as const;
const sshTarget = { kind: "ssh", location: sshDirectory, last_synced_at: null, error_code: null } as const;

function view(overrides: Partial<SyncView> = {}): SyncView {
  return {
    repo: "", token_present: false, encryption_secret_present: false, running: false, warnings: [],
    items: [{ id: "ai-config", label: "AI configuration", kind: "ai_config", path: null, enabled: true }],
    status: { state: "never", last_synced_at: null, message: "", item_count: 0, remote_path: "", remote_sha: null, remote_url: null },
    ...overrides,
  };
}

function enter(label: string, value: string) {
  fireEvent.change(screen.getByLabelText(label), { target: { value } });
}

async function openSyncTarget(language: Language, sync: SyncView, overrides: Record<string, unknown>) {
  const user = userEvent.setup();
  const responses: Record<string, unknown> = {
    config_read: { exists: true, base_url: "https://example.com/v1", model: "test", key_present: true, encrypted: true, revision: "test" },
    settings_read: { language, sync, silent_start: false, close_to_tray: false, autostart: false, platform: "windows", version: "test", tray_available: false, warnings: [] },
    window_control: false,
    chat_models: { revision: "test", models: [] },
    ...overrides,
  };
  invoke.mockImplementation(async (command: string) => {
    if (!Object.hasOwn(responses, command)) throw new Error(`Unexpected command: ${command}`);
    return responses[command];
  });
  render(<App />);
  await user.click(await screen.findByRole("button", { name: language === "en" ? "Settings" : "设置" }));
  await user.click(screen.getByRole("tab", { name: language === "en" ? "Sync target" : "同步目标" }));
  return user;
}

beforeEach(() => { invoke.mockReset(); });
afterEach(cleanup);

describe("directory backup settings", () => {
  it("opts into the Windows default and saves local and SSH targets together without Git settings", async () => {
    const user = userEvent.setup();
    const onSaved = vi.fn();
    const result = view({ encryption_secret_present: true, backup_targets: [localTarget, sshTarget] });
    invoke.mockResolvedValueOnce(result);
    render(<BackupTargets sync={view()} language="en" busy={false} platform="windows" onSaved={onSaved} />);

    const save = screen.getByRole("button", { name: "Save backup directories" });
    expect(save).toBeDisabled();
    expect(screen.queryByLabelText("Local directory")).toBeNull();
    await user.click(screen.getByRole("button", { name: "Add local directory" }));
    await user.click(screen.getByRole("button", { name: "Add SSH directory" }));
    expect(screen.getByLabelText("Local directory")).toHaveValue(defaultDirectory);
    enter("SSH directory", sshDirectory);
    expect(invoke).not.toHaveBeenCalled();

    await user.click(save);
    expect(screen.getByRole("alert")).toHaveTextContent("at least 8 characters");
    expect(invoke).not.toHaveBeenCalled();
    const secret = screen.getByLabelText("Backup encryption password");
    enter("Backup encryption password", "test-encryption-value");
    expect(secret).toHaveAttribute("type", "password");
    await user.click(save);

    expect(invoke.mock.calls).toEqual([["sync_save_backup_targets", {
      targets: [{ kind: "local", location: defaultDirectory }, { kind: "ssh", location: sshDirectory }],
      encryptionSecret: "test-encryption-value",
    }]]);
    expect(await screen.findByText("Backup directories saved.")).toBeVisible();
    expect(onSaved).toHaveBeenCalledWith(result);
    expect(screen.getAllByText("No backup yet")).toHaveLength(2);
    expect(screen.getByLabelText("Backup encryption password")).toHaveValue("");
    expect(save).toBeDisabled();
  });

  it("retains a pending edit during status refresh and shows a redacted failure with retry guidance", async () => {
    const user = userEvent.setup();
    const sync = view({ encryption_secret_present: true, backup_targets: [localTarget, sshTarget] });
    const { rerender } = render(<BackupTargets sync={sync} language="zh" busy={false} platform="windows" />);
    enter("本地目录", "D:\\alternate");
    rerender(<BackupTargets sync={view({ encryption_secret_present: true, backup_targets: [localTarget, {
      ...sshTarget, last_synced_at: "2026-12-21T10:00:00Z", error_code: "private-ssh-output",
    }] })} language="zh" busy={false} platform="windows" />);

    expect(screen.getByLabelText("本地目录")).toHaveValue("D:\\alternate");
    const sshRow = screen.getByLabelText("SSH 目录").closest("li")!;
    expect(within(sshRow).getByText("2026-12-21T10:00:00.000Z")).toBeVisible();
    expect(within(sshRow).getByText(/最近一次备份失败/)).toHaveTextContent("立即同步");
    expect(document.body).not.toHaveTextContent("private-ssh-output");

    invoke.mockRejectedValueOnce({ code: "private-error-code", message: "private-ssh-output" });
    const save = screen.getByRole("button", { name: "保存备份目录" });
    await user.click(save);
    expect(await screen.findByRole("alert")).toHaveTextContent("后重试");
    expect(document.body).not.toHaveTextContent(/private-/);
    expect(screen.getByLabelText("本地目录")).toHaveValue("D:\\alternate");
    expect(save).toBeEnabled();

    await user.click(screen.getByRole("button", { name: /移除目录 \(SSH 目录/ }));
    expect(invoke).toHaveBeenCalledTimes(1);
    invoke.mockResolvedValueOnce(view({ encryption_secret_present: true, backup_targets: [{ ...localTarget, location: "D:\\alternate" }] }));
    await user.click(save);
    expect(invoke).toHaveBeenLastCalledWith("sync_save_backup_targets", {
      targets: [{ kind: "local", location: "D:\\alternate" }], encryptionSecret: null,
    });
    expect(await screen.findByText("备份目录已保存。")).toBeVisible();
    expect(screen.queryByLabelText("SSH 目录")).toBeNull();
  });

  it.each([
    ["zh", "本地目录", "SSH 目录", "快照可能已发布。请先检查备份目录中的现有快照。", "SSH 备份超时", /尚未备份|备份失败|重试/],
    ["en", "Local directory", "SSH directory", "The snapshot may already be published. Check the backup directory for existing snapshots first.", "The SSH backup timed out", /No backup yet|backup failed|retry/i],
  ] as const)("shows unconfirmed publication and fixed directory errors in %s", (language, localLabel, sshLabel, uncertain, timeout, misleading) => {
    const sync = view({ backup_targets: [
      { ...localTarget, error_code: "BACKUP_COMMIT_UNCERTAIN" },
      { ...sshTarget, error_code: "BACKUP_SSH_TIMEOUT" },
    ] });
    render(<BackupTargets sync={sync} language={language} busy={false} />);
    const localRow = screen.getByLabelText(localLabel).closest("li");
    expect(localRow).toHaveTextContent(uncertain);
    expect(localRow).not.toHaveTextContent(misleading);
    expect(screen.getByLabelText(sshLabel).closest("li")).toHaveTextContent(timeout);
  });

  it("rejects SSH credentials in the URL and saves removal of the last directory", async () => {
    const user = userEvent.setup();
    const sync = view({ encryption_secret_present: true, backup_targets: [sshTarget] });
    render(<BackupTargets sync={sync} language="en" busy={false} platform="linux" />);
    enter("SSH directory", "ssh://backup:synthetic-credential@backups.example/srv/backup");
    const save = screen.getByRole("button", { name: "Save backup directories" });
    await user.click(save);
    expect(screen.getByRole("alert")).toHaveTextContent("absolute SSH directory address");
    expect(invoke).not.toHaveBeenCalled();

    await user.click(screen.getByRole("button", { name: "Remove directory (SSH directory 1)" }));
    invoke.mockResolvedValueOnce(view({ encryption_secret_present: true, backup_targets: [] }));
    await user.click(save);
    expect(invoke).toHaveBeenCalledWith("sync_save_backup_targets", { targets: [], encryptionSecret: null });
    expect(await screen.findByText("No backup directories configured.")).toBeVisible();
    expect(save).toBeDisabled();
  });
});

it("offers a full backup run with a saved directory and no Git repository or registered application", async () => {
  const onRun = vi.fn();
  const noop = vi.fn();
  const props: ComponentProps<typeof SyncPanels> = {
    tab: "sync", language: "en", sync: view(), busy: false, repo: "", token: "", encryptionSecret: "",
    provider: "github", gitBranch: "main", onProvider: noop, onGitBranch: noop, repositoryProbe: null,
    repositoryTesting: false, onTestRepository: noop, repositoryCreating: false, onCreateRepository: noop,
    targetDirty: false, onRepo: noop, onToken: noop, onPassword: noop, archivePassword: "", onArchivePassword: noop,
    archiveBusy: false, onExportArchive: noop, onImportArchive: noop, onSaveTarget: noop, onRefresh: noop, onRun,
    onAutoSync: noop, onToggle: noop, onRemove: noop, warningText: () => "", application: EMPTY_APPLICATION,
    applicationDirty: false, onApplication: noop, onRegister: async () => null, policy: policyDraftOf(),
    policyDirty: false, onPolicy: noop, onSavePolicy: noop, onCleanup: noop, recordsBusy: false, onRefreshRecords: noop,
  };
  const { rerender } = render(<SyncPanels {...props} />);
  const run = screen.getByRole("button", { name: "Sync now" });
  expect(run).toBeDisabled();

  const sync = view({ encryption_secret_present: true, backup_targets: [localTarget] });
  rerender(<SyncPanels {...props} sync={sync} />);
  expect(run).toBeEnabled();
  expect(screen.getByText(/Back up your enabled configurations/)).toBeVisible();
  await userEvent.click(run);
  expect(onRun).toHaveBeenCalledExactlyOnceWith();
  rerender(<SyncPanels {...props} sync={{ ...sync, running: true }} />);
  expect(run).toBeDisabled();
  rerender(<SyncPanels {...props} sync={{ ...sync, items: sync.items.map((item) => ({ ...item, enabled: false })) }} />);
  expect(run).toBeDisabled();
  expect(screen.getByText("There are no enabled configurations to back up.")).toBeVisible();
});

it("disconnects only the saved primary repository after confirmation and can run a directory backup immediately", async () => {
  const sync = view({ repo: "ssh://git@example.com/team/config.git", provider: "git", git_branch: "saved-branch",
    token_present: true, encryption_secret_present: true, backup_targets: [localTarget, sshTarget] });
  const disconnected = { ...sync, repo: "" };
  const user = await openSyncTarget("en", sync, {
    sync_save_settings: disconnected,
    sync_run: { ...disconnected, status: { ...disconnected.status, state: "success" } },
  });
  const action = "Disconnect primary repository";
  enter("Sync branch", "draft-branch");
  await user.selectOptions(screen.getByLabelText("Repository type"), "github");
  enter("GitHub repository", "draft/repository");
  enter("GitHub token", "draft-token");
  fireEvent.change(screen.getByLabelText(/^Encryption\b/), { target: { value: "draft-secret" } });

  await user.click(screen.getByRole("button", { name: action }));
  const dialog = within(screen.getByRole("dialog"));
  expect(dialog.getByText(/keeps the remote repository and its contents, saved credentials, and backup directories/)).toBeVisible();
  expect(dialog.getByText(/discard unsaved changes in the primary repository form/)).toBeVisible();
  await user.click(dialog.getByRole("button", { name: "Go back" }));
  expect(invoke).not.toHaveBeenCalledWith("sync_save_settings", expect.anything());
  expect(screen.getByLabelText("GitHub repository")).toHaveValue("draft/repository");
  expect(screen.getByLabelText("GitHub token")).toHaveValue("draft-token");

  await user.click(screen.getByRole("button", { name: action }));
  await user.click(within(screen.getByRole("dialog")).getByRole("button", { name: action }));
  expect(invoke.mock.calls.filter(([command]) => command === "sync_save_settings")).toEqual([["sync_save_settings", {
    provider: "git", gitBranch: "saved-branch", repo: "", githubToken: null, encryptionSecret: null,
  }]]);
  expect(await screen.findByText("Directory backups only")).toBeVisible();
  expect(screen.queryByRole("button", { name: action })).not.toBeInTheDocument();
  expect(screen.getByLabelText("Repository type")).toHaveValue("git");
  expect(screen.getByLabelText("Git repository")).toHaveValue("");
  expect(screen.getByLabelText("Sync branch")).toHaveValue("saved-branch");
  expect(screen.getByLabelText(/^Encryption\b/)).toHaveValue("");
  expect(screen.getByLabelText("Local directory")).toHaveValue(defaultDirectory);
  expect(screen.getByLabelText("SSH directory")).toHaveValue(sshDirectory);

  await user.click(screen.getByRole("button", { name: "Sync list" }));
  expect(screen.getByText(/Back up your enabled configurations/)).toBeVisible();
  const run = screen.getByRole("button", { name: "Sync now" });
  expect(run).toBeEnabled();
  await user.click(run);
  expect(invoke).toHaveBeenCalledWith("sync_run");
});

it("requires a saved directory and the dedicated disconnect action, and keeps the directory draft", async () => {
  const sync = view({ repo: "owner/repo", token_present: true, encryption_secret_present: true });
  const withDirectory = { ...sync, backup_targets: [localTarget] };
  const user = await openSyncTarget("zh", sync, {
    sync_save_backup_targets: withDirectory,
    sync_save_settings: { ...withDirectory, repo: "" },
  });
  const action = "断开主仓";
  expect(screen.queryByRole("button", { name: action })).not.toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "添加本地目录" }));
  expect(screen.queryByRole("button", { name: action })).not.toBeInTheDocument();
  await user.click(screen.getByRole("button", { name: "保存备份目录" }));
  const disconnect = await screen.findByRole("button", { name: action });

  enter("GitHub 仓库", "");
  await user.click(screen.getByRole("button", { name: "保存同步配置" }));
  expect(screen.getByRole("alert")).toHaveTextContent("请选择“断开主仓”");
  expect(invoke).not.toHaveBeenCalledWith("sync_save_settings", expect.anything());
  enter("本地目录", "D:\\draft-backup");
  await user.click(disconnect);
  const dialog = within(screen.getByRole("dialog"));
  expect(dialog.getByText(/远端仓库及其内容、已保存的凭据和备份目录都会保留/)).toBeVisible();
  await user.click(dialog.getByRole("button", { name: action }));
  expect(await screen.findByText("仅目录备份")).toBeVisible();
  expect(screen.getByLabelText("本地目录")).toHaveValue("D:\\draft-backup");
  expect(screen.getByRole("button", { name: "保存备份目录" })).toBeEnabled();
});
