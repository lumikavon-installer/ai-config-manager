import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import App from "./App";
import type { ChatModelSaveRequest, ChatModelsView, Language, ModelTestResult } from "./types";

const ipc = vi.hoisted(() => ({ invoke: vi.fn(), isTauri: () => true, listen: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ipc);
vi.mock("@tauri-apps/api/event", () => ipc);

const defaultChat = {
  id: "default", model: "primary-model", base_url: "https://primary.example/v1", pricing: "paid",
  size: "large", has_api_key: true, encrypted: true, is_default: true,
} as const;
const voiceResult: ModelTestResult = {
  endpoint: "cosyvoice", chat_id: null, model: "test-voice", ok: true, code: "ok", status: 200,
  latency_ms: 32, audio_base64: "UklGRg==", audio_mime: "audio/wav",
};
const voiceSkipped: ModelTestResult = {
  ...voiceResult, ok: false, code: "voice_consent_required", status: null,
  latency_ms: 0, audio_base64: null, audio_mime: null,
};
let catalog: ChatModelsView;
let language: Language;
let configChanged: () => void;
let modelWriteAfterCommitError: string | undefined;
const testModel = vi.fn();
const testAll = vi.fn();

beforeEach(() => {
  catalog = { revision: "rev-1", models: [defaultChat] };
  language = "zh";
  modelWriteAfterCommitError = undefined;
  testModel.mockReset();
  testAll.mockReset();
  ipc.listen.mockReset().mockImplementation(async (event: string, listener: () => void) => {
    if (event === "config-changed") configChanged = listener;
    return () => {};
  });
  ipc.invoke.mockReset().mockImplementation(async (command: string, args?: {
    request?: ChatModelSaveRequest; id?: string; revision?: string;
  }) => {
    const active = catalog.models.find(({ is_default }) => is_default)!;
    switch (command) {
      case "settings_read":
        return { language, silent_start: false, close_to_tray: false, autostart: false, tray_available: true };
      case "config_read":
        return { ...active, exists: true, key_present: active.has_api_key, configured: true, revision: catalog.revision };
      case "endpoint_read":
        return { exists: true, configured: true, key_present: false, base_url: "https://voice.example/v1",
          model: voiceResult.model, encrypted: false, revision: catalog.revision };
      case "chat_models": return catalog;
      case "history_list": return [];
      case "chat_model_save": {
        const { id, model, base_url, pricing, size, api_key, encrypt, revision } = args!.request!;
        if (revision !== catalog.revision) throw { code: "CONFLICT", detail: "synthetic-private-detail" };
        const previous = catalog.models.find((entry) => entry.id === id);
        const hasKey = !!api_key || !!previous?.has_api_key;
        catalog = { revision: `${revision}-saved`, models: [
          ...catalog.models.filter((entry) => entry.id !== id),
          { id, model, base_url, pricing, size, has_api_key: hasKey,
            encrypted: hasKey && encrypt, is_default: !!previous?.is_default },
        ] };
        if (modelWriteAfterCommitError) throw { code: modelWriteAfterCommitError };
        return catalog;
      }
      case "chat_model_set_default":
        if (args?.revision !== catalog.revision) throw { code: "CONFLICT" };
        catalog = { revision: "rev-default", models: catalog.models.map((entry) => ({ ...entry, is_default: entry.id === args.id })) };
        return catalog;
      case "chat_model_remove":
        if (args?.revision !== catalog.revision) throw { code: "CONFLICT" };
        catalog = { revision: "rev-removed", models: catalog.models.filter(({ id }) => id !== args.id) };
        return catalog;
      case "model_test": return testModel(args);
      case "model_test_all": return testAll(args);
      case "config_test": return { ok: true, code: "ok", endpoint: "models", status: 200, latency_ms: 4 };
      default: throw new Error(`unexpected IPC: ${command}`);
    }
  });
});

afterEach(() => { cleanup(); vi.unstubAllGlobals(); });

async function openChatModels(user: ReturnType<typeof userEvent.setup>) {
  const button = await screen.findByRole("button", { name: "对话模型管理" });
  await waitFor(() => expect(button).toBeEnabled());
  await user.click(button);
  await screen.findByRole("button", { name: "编辑 · primary-model" });
}

it("saves a keyless model, switches the default, and deletes a non-default model", async () => {
  const user = userEvent.setup();
  render(<App />);
  await openChatModels(user);
  await user.click(screen.getByRole("button", { name: "添加对话模型" }));
  const form = within(screen.getByRole("form", { name: "添加对话模型" }));
  fireEvent.change(form.getByLabelText("模型名称"), { target: { value: "secondary-model" } });
  fireEvent.change(form.getByLabelText("API 地址"), { target: { value: "https://secondary.example/v1" } });
  fireEvent.change(form.getByLabelText("API 密钥"), { target: { value: " \t " } });
  await user.selectOptions(form.getByLabelText("计费类型"), "free");
  await user.selectOptions(form.getByLabelText("模型规模"), "large");
  await user.click(form.getByRole("button", { name: "保存模型" }));

  await screen.findByRole("button", { name: "编辑 · secondary-model" });
  const saved = catalog.models.find(({ model }) => model === "secondary-model")!;
  expect(saved.id).toMatch(/^[a-zA-Z0-9_-]{1,64}$/);
  expect(ipc.invoke).toHaveBeenCalledWith("chat_model_save", { request: {
    id: saved.id, base_url: saved.base_url, model: saved.model, pricing: "free", size: "large",
    api_key: null, revision: "rev-1", encrypt: true,
  } });
  await waitFor(() => expect(screen.getByRole("button", { name: "编辑 · secondary-model" })).toBeEnabled());
  await user.click(screen.getByRole("button", { name: "编辑 · secondary-model" }));
  const edit = within(screen.getByRole("form", { name: "编辑对话模型" }));
  expect(edit.getByLabelText("API 密钥")).toHaveValue("");
  await user.selectOptions(edit.getByLabelText("模型规模"), "small");
  expect(edit.getByLabelText("API 密钥")).toHaveAccessibleDescription(/服务要求认证/);
  await user.click(edit.getByRole("button", { name: "保存模型" }));
  await waitFor(() => expect(ipc.invoke).toHaveBeenCalledWith("chat_model_save", { request: expect.objectContaining({
    id: saved.id, size: "small", api_key: null, revision: "rev-1-saved",
  }) }));

  await waitFor(() => expect(screen.getByRole("button", { name: "设为默认 · secondary-model" })).toBeEnabled());
  await user.click(screen.getByRole("button", { name: "设为默认 · secondary-model" }));
  await waitFor(() => expect(screen.getByText("默认模型").closest("li")).toHaveTextContent("secondary-model"));
  expect(ipc.invoke).toHaveBeenCalledWith("chat_model_set_default", { id: saved.id, revision: "rev-1-saved-saved" });
  expect(screen.queryByRole("button", { name: "删除模型 · secondary-model" })).not.toBeInTheDocument();
  expect(screen.getByDisplayValue("secondary-model")).toHaveAttribute("id", "model");
  expect(screen.getByRole("button", { name: "测试 AI 连接" })).toBeEnabled();

  await waitFor(() => expect(screen.getByRole("button", { name: "删除模型 · primary-model" })).toBeEnabled());
  await user.click(screen.getByRole("button", { name: "删除模型 · primary-model" }));
  await user.click(within(screen.getByRole("dialog")).getByRole("button", { name: "继续" }));
  await waitFor(() => {
    expect(screen.getByRole("button", { name: "编辑 · secondary-model" })).toBeEnabled();
    expect(screen.queryByText("primary-model")).not.toBeInTheDocument();
  });
  expect(ipc.invoke).toHaveBeenCalledWith("chat_model_remove", { id: "default", revision: "rev-default" });
  expect(ipc.invoke.mock.calls.filter(([command]) => command.startsWith("model_test"))).toHaveLength(0);
});

it("requires a key only for the legacy ID and keeps an existing key on a whitespace-only edit", async () => {
  const user = userEvent.setup();
  catalog = { ...catalog, models: [{ ...defaultChat, has_api_key: false, encrypted: false }] };
  render(<App />);
  await openChatModels(user);
  await user.click(screen.getByRole("button", { name: "编辑 · primary-model" }));
  const form = within(screen.getByRole("form", { name: "编辑对话模型" }));
  const key = form.getByLabelText("API 密钥");
  const save = form.getByRole("button", { name: "保存模型" });
  fireEvent.change(key, { target: { value: " \t " } });
  expect(save).toBeDisabled();
  await user.selectOptions(form.getByLabelText("模型规模"), "small");
  await user.click(save);
  expect(ipc.invoke.mock.calls.some(([command]) => command === "chat_model_save")).toBe(false);
  fireEvent.change(key, { target: { value: "synthetic-test-key" } });
  await user.click(save);
  await waitFor(() => expect(screen.getByRole("button", { name: "编辑 · primary-model" })).toBeEnabled());
  expect(document.body).not.toHaveTextContent("synthetic-test-key");

  await user.click(screen.getByRole("button", { name: "编辑 · primary-model" }));
  const updatedForm = within(screen.getByRole("form", { name: "编辑对话模型" }));
  fireEvent.change(updatedForm.getByLabelText("API 密钥"), { target: { value: " \t " } });
  await user.selectOptions(updatedForm.getByLabelText("模型规模"), "large");
  await user.click(updatedForm.getByRole("button", { name: "保存模型" }));
  expect(ipc.invoke).toHaveBeenCalledWith("chat_model_save", { request: expect.objectContaining({
    id: "default", api_key: null, revision: "rev-1-saved",
  }) });
  expect(catalog.models[0].has_api_key).toBe(true);
});

it("keeps a conflicted draft and requires a fresh revision before saving it", async () => {
  const user = userEvent.setup();
  render(<App />);
  await openChatModels(user);
  await user.click(screen.getByRole("button", { name: "编辑 · primary-model" }));
  const form = within(screen.getByRole("form", { name: "编辑对话模型" }));
  const model = form.getByLabelText("模型名称");
  const key = form.getByLabelText("API 密钥");
  fireEvent.change(model, { target: { value: "pending-model" } });
  fireEvent.change(key, { target: { value: "synthetic-draft-key" } });
  expect(screen.getByRole("button", { name: "测试全部已配置模型" })).toBeDisabled();
  catalog = { revision: "rev-external", models: [{ ...defaultChat, base_url: "https://changed.example/v1" }] };
  await user.click(form.getByRole("button", { name: "保存模型" }));
  const rebase = await form.findByRole("button", { name: "使用最新版本并保留编辑" });
  expect(form.getByRole("button", { name: "保存模型" })).toBeDisabled();
  expect(model).toHaveValue("pending-model");
  expect(key).toHaveValue("synthetic-draft-key");
  expect(document.body).not.toHaveTextContent("synthetic-private-detail");
  expect(within(screen.getByRole("region", { name: "对话模型管理" })).getAllByRole("alert")).toHaveLength(1);
  expect(screen.getByDisplayValue("https://changed.example/v1")).toHaveAttribute("id", "base-url");
  await user.click(rebase);
  expect(form.getByLabelText("API 地址")).toHaveValue("https://changed.example/v1");
  await user.click(form.getByRole("button", { name: "保存模型" }));
  expect(ipc.invoke).toHaveBeenCalledWith("chat_model_save", { request: expect.objectContaining({
    revision: "rev-external", model: "pending-model", api_key: "synthetic-draft-key",
  }) });
});

it("reconciles an uncertain model write and keeps the metadata draft without retaining its key", async () => {
  const user = userEvent.setup();
  modelWriteAfterCommitError = "HISTORY_PENDING";
  render(<App />);
  await openChatModels(user);
  await user.click(screen.getByRole("button", { name: "编辑 · primary-model" }));
  const form = within(screen.getByRole("form", { name: "编辑对话模型" }));
  fireEvent.change(form.getByLabelText("模型名称"), { target: { value: "saved-model" } });
  fireEvent.change(form.getByLabelText("API 密钥"), { target: { value: "synthetic-uncertain-key" } });
  await user.click(form.getByRole("button", { name: "保存模型" }));
  await form.findByRole("button", { name: "使用最新版本并保留编辑" });
  expect(form.getByLabelText("模型名称")).toHaveValue("saved-model");
  expect(form.getByLabelText("API 密钥")).toHaveValue("");
  expect(form.getByRole("button", { name: "保存模型" })).toBeDisabled();
  expect(screen.getByText(/无法确认写入结果，已清空密钥输入框/)).toBeVisible();
  expect(document.getElementById("model")).toHaveValue("saved-model");
  expect(ipc.invoke).toHaveBeenCalledWith("history_list");
  expect(ipc.invoke.mock.calls.filter(([command]) => command === "chat_model_save")).toHaveLength(1);
});

it("discards an in-flight result after a configuration event and keeps the old connection probe", async () => {
  const user = userEvent.setup();
  type Finish = (result: ModelTestResult) => void;
  let finish!: Finish;
  testModel.mockReturnValue(new Promise<ModelTestResult>((resolve) => { finish = resolve; }));
  render(<App />);
  await openChatModels(user);
  expect(screen.getByText(/可能收费/)).toBeInTheDocument();
  const consent = screen.getByRole("checkbox", { name: /我有权使用 CosyVoice 内置参考音色/ });
  await user.click(consent);
  await user.click(screen.getByRole("button", { name: "测试模型 · primary-model" }));
  expect(ipc.invoke).toHaveBeenCalledWith("model_test", { endpoint: "openai", chatId: "default", voiceConsent: false });
  expect(consent).toBeChecked();
  expect(screen.getByRole("button", { name: "测试全部已配置模型" })).toBeDisabled();

  await act(async () => {
    catalog = { revision: "rev-external", models: [{ ...defaultChat, model: "new-model" }] };
    configChanged();
  });
  await act(async () => finish({ ...voiceResult, endpoint: "openai", chat_id: "default", model: "primary-model", latency_ms: 789 }));
  expect(screen.queryByText("789 ms")).not.toBeInTheDocument();
  expect(consent).not.toBeChecked();
  await screen.findByRole("button", { name: "测试模型 · new-model" });
  await user.click(screen.getByRole("button", { name: "测试 AI 连接" }));
  expect(ipc.invoke).toHaveBeenCalledWith("config_test");
});

it("continues a batch without speech permission and plays approved single-test speech on request", async () => {
  language = "en";
  const user = userEvent.setup();
  const source = { buffer: undefined, connect: vi.fn(), start: vi.fn(), onended: () => {} };
  const close = vi.fn().mockResolvedValue(undefined);
  const decodeAudioData = vi.fn().mockResolvedValue({});
  const context = vi.fn(function () {
    return { destination: {}, decodeAudioData, resume: vi.fn().mockResolvedValue(undefined), createBufferSource: () => source, close };
  });
  vi.stubGlobal("AudioContext", context);
  testModel.mockImplementation(({ voiceConsent }) => voiceConsent ? voiceResult : voiceSkipped);
  testAll.mockImplementation(({ voiceConsent }) => [voiceConsent ? voiceResult : voiceSkipped, {
    ...voiceResult, endpoint: "embedding", model: "test-embedding", latency_ms: 81,
  }]);
  render(<App />);
  const speechTab = await screen.findByRole("tab", { name: "CosyVoice speech" });
  expect(testAll).not.toHaveBeenCalled();
  expect(testModel).not.toHaveBeenCalled();

  const batch = screen.getByRole("button", { name: "Test all configured models" });
  const consent = () => screen.getByRole("checkbox", { name: /I have permission to use the built-in CosyVoice reference voice/ });
  expect(consent()).not.toBeChecked();
  await user.click(batch);
  expect(ipc.invoke).toHaveBeenCalledWith("model_test_all", { voiceConsent: false });
  expect(await screen.findByText("81 ms")).toBeInTheDocument();
  expect(screen.getByText("HTTP 200")).toBeInTheDocument();
  const skipped = await screen.findByText(/Speech request skipped/);
  expect(skipped.closest("li")).toHaveTextContent("test-voice");
  expect(skipped.closest("li")).not.toHaveTextContent("0 ms");
  expect(screen.queryByRole("button", { name: "Play test speech" })).not.toBeInTheDocument();

  await user.click(consent());
  expect(testAll).toHaveBeenCalledTimes(1);
  await user.click(batch);
  expect(ipc.invoke).toHaveBeenCalledWith("model_test_all", { voiceConsent: true });
  expect(consent()).not.toBeChecked();
  expect(screen.queryByRole("button", { name: "Play test speech" })).not.toBeInTheDocument();
  await user.click(speechTab);
  const test = screen.getByRole("button", { name: "Test model" });
  await waitFor(() => expect(test).toBeEnabled());
  await user.click(test);
  expect(ipc.invoke).toHaveBeenCalledWith("model_test", { endpoint: "cosyvoice", chatId: null, voiceConsent: false });
  expect(await screen.findByText(/Speech request skipped/)).toBeInTheDocument();
  await user.click(consent());
  expect(testModel).toHaveBeenCalledTimes(1);
  await user.click(test);
  expect(ipc.invoke).toHaveBeenCalledWith("model_test", { endpoint: "cosyvoice", chatId: null, voiceConsent: true });
  expect(consent()).not.toBeChecked();
  const play = await screen.findByRole("button", { name: "Play test speech" });
  expect(context).not.toHaveBeenCalled();
  await user.click(play);
  expect(source.start).toHaveBeenCalledTimes(1);
  expect(new Uint8Array(decodeAudioData.mock.calls[0][0])).toEqual(Uint8Array.of(82, 73, 70, 70));
  expect(play).toBeDisabled();
  await act(async () => source.onended());
  expect(screen.getByRole("button", { name: "Played" })).toBeDisabled();
  expect(close).toHaveBeenCalledTimes(1);
});
