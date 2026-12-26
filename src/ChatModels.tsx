import { useEffect, useState, type FormEvent } from "react";
import { invoke } from "@tauri-apps/api/core";
import { messages } from "./i18n";
import type { ChatModelsView, ChatModelSaveRequest, ChatModelView, Language } from "./types";

const newModel = { base_url: "", model: "", pricing: "paid", size: "large", encrypted: true } as const;
const LEGACY_CHAT_MODEL_ID = "default";
type ModelFields = Pick<ChatModelView, keyof typeof newModel>;
type Draft = {
  id: string;
  baseline: ChatModelView | null;
  revision: string;
  fields: ModelFields;
  apiKey: string;
};

function editorModel(model: ChatModelView) {
  return model.has_api_key ? model : { ...model, encrypted: true };
}

function newModelId() {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  return `chat-${Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("")}`;
}

type Props = {
  language: Language;
  version: string;
  disabled: boolean;
  confirm: (message: string) => Promise<boolean>;
  errorText: (error: unknown) => string;
  scrubValue: (value: string) => string;
  onDirtyChange: (dirty: boolean) => void;
  onTest: (id: string) => void;
  onRefresh: () => void;
  onSaved: () => Promise<void>;
  begin: () => boolean;
  end: () => void;
};

export default function ChatModels({
  language, version, disabled, confirm, errorText, scrubValue, onDirtyChange,
  onTest, onRefresh, onSaved, begin, end,
}: Props) {
  const t = messages[language];
  const [refresh, setRefresh] = useState(0);
  const readVersion = `${version}:${refresh}`;
  const [read, setRead] = useState<{ version: string; view: ChatModelsView | null }>();
  const [draft, setDraft] = useState<Draft | null>(null);
  const [writing, setWriting] = useState(false);
  const [notice, setNotice] = useState<{ text: string; error?: boolean }>();
  const currentRead = read?.version === readVersion ? read : null;
  const view = currentRead?.view;
  const baselineFields = draft?.baseline ?? newModel;
  const dirty = !!draft && (!!draft.apiKey.trim() ||
    draft.fields.base_url !== baselineFields.base_url || draft.fields.model !== baselineFields.model ||
    draft.fields.pricing !== baselineFields.pricing || draft.fields.size !== baselineFields.size ||
    draft.fields.encrypted !== baselineFields.encrypted);
  const stale = !!draft && !!view && draft.revision !== view.revision;
  const feedback = stale && !notice?.error ? { text: t.chatModelConflict, error: true } : notice;

  useEffect(() => onDirtyChange(dirty), [dirty, onDirtyChange]);
  useEffect(() => {
    if (writing) return;
    let current = true;
    void invoke<ChatModelsView>("chat_models").then((value) => {
      if (current) setRead({ version: readVersion,
        view: typeof value?.revision === "string" && Array.isArray(value.models) ? value : null });
    }).catch(() => {
      if (current) setRead({ version: readVersion, view: null });
    });
    return () => { current = false; };
  }, [readVersion, writing]);

  function edit(model: ChatModelView | null) {
    if (!view || disabled || dirty) return;
    setNotice(undefined);
    const baseline = model && editorModel(model);
    setDraft({ id: model?.id ?? newModelId(), baseline, fields: baseline ?? newModel,
      apiKey: "", revision: view.revision });
  }

  function updateField<Field extends keyof ModelFields>(field: Field, value: ModelFields[Field]) {
    setDraft((current) => current && { ...current, fields: { ...current.fields, [field]: value } });
    setNotice(undefined);
  }

  function keepEdits() {
    if (!draft || !view) return;
    const saved = view.models.find(({ id }) => id === draft.id);
    const latest = saved && editorModel(saved);
    // Only carry fields the user edited forward when the saved model still exists.
    const fields = latest && draft.baseline ? {
      base_url: draft.fields.base_url === baselineFields.base_url ? latest.base_url : draft.fields.base_url,
      model: draft.fields.model === baselineFields.model ? latest.model : draft.fields.model,
      pricing: draft.fields.pricing === baselineFields.pricing ? latest.pricing : draft.fields.pricing,
      size: draft.fields.size === baselineFields.size ? latest.size : draft.fields.size,
      encrypted: draft.fields.encrypted === baselineFields.encrypted ? latest.encrypted : draft.fields.encrypted,
    } : draft.fields;
    setDraft({ ...draft, id: latest ? draft.id : newModelId(), baseline: latest ?? null,
      revision: view.revision, fields });
    setNotice(undefined);
  }

  async function write(command: string, args: Record<string, unknown>, message: string) {
    if (!begin()) return;
    setWriting(true);
    setNotice(undefined);
    try {
      const updated = await invoke<ChatModelsView>(command, args);
      setRead({ version: readVersion, view: updated });
      setDraft(null);
      setNotice({ text: message });
      await onSaved();
    } catch (error) {
      const code = typeof error === "object" && error && "code" in error ? String(error.code).toUpperCase() : "";
      if (code === "HISTORY_PENDING" || code === "COMMIT_UNCERTAIN") {
        setDraft((current) => current && { ...current, apiKey: "" });
        await onSaved();
        const text = command === "chat_model_save" ? t.chatModelKeyCleared : t.commitUncertain;
        try {
          await invoke("history_list");
          setNotice({ text, error: true });
        } catch (historyError) {
          setNotice({ text: `${text} ${errorText(historyError)}`, error: true });
        }
      } else {
        if (code === "CONFLICT") await onSaved();
        const text = code === "CONFLICT" && draft ? t.chatModelConflict :
          code === "CHAT_MODEL_DEFAULT" ? t.chatModelCannotRemove : errorText(error);
        setNotice({ text, error: true });
      }
      setRefresh((attempt) => attempt + 1);
    } finally {
      setWriting(false);
      end();
    }
  }

  function save(event: FormEvent) {
    event.preventDefault();
    if (!draft || !view || stale || !dirty || disabled) return;
    const { base_url, model, pricing, size, encrypted } = draft.fields;
    const apiKey = draft.apiKey.trim();
    if (draft.id === LEGACY_CHAT_MODEL_ID && !draft.baseline?.has_api_key && !apiKey) {
      setNotice({ text: t.required, error: true });
      return;
    }
    if (!base_url.trim() || !model.replace(/[\s\u200b-\u200d\ufeff]/g, "")) {
      setNotice({ text: t.chatModelRequired, error: true });
      return;
    }
    try {
      const url = new URL(base_url.trim());
      if ((url.protocol !== "http:" && url.protocol !== "https:") || url.username || url.password || /[?#]/.test(base_url)) throw new Error();
    } catch {
      setNotice({ text: t.urlInvalid, error: true });
      return;
    }
    const request: ChatModelSaveRequest = {
      id: draft.id, base_url: base_url.trim(), model: model.trim(), pricing, size,
      api_key: apiKey || null, revision: draft.revision, encrypt: encrypted,
    };
    void write("chat_model_save", { request }, t.saved);
  }

  async function remove(model: ChatModelView) {
    if (!view || dirty || disabled || !(await confirm(t.chatModelRemoveConfirm(scrubValue(model.model))))) return;
    await write("chat_model_remove", { id: model.id, revision: view.revision }, t.chatModelRemoved);
  }

  return (
    <section aria-labelledby="chat-models-title">
      <div className="card-top">
        <h2 id="chat-models-title">{t.chatModels}</h2>
        <div className="model-actions">
          <button type="button" disabled={disabled || !currentRead}
            onClick={() => { onRefresh(); setNotice(undefined); setRefresh((attempt) => attempt + 1); }}>
            {t.chatModelsReload}
          </button>
          <button className="primary" type="button" disabled={disabled || !view || dirty} onClick={() => edit(null)}>
            {t.chatModelAdd}
          </button>
        </div>
      </div>
      {!currentRead ? <p role="status">{t.loading}</p> : !view ? (
        <p className="status error" role="alert">{t.chatModelsReadFailed}</p>
      ) : view.models.length === 0 ? <p className="model-empty">{t.chatModelsEmpty}</p> : (
        <ul className="model-list">
          {view.models.map((model) => {
            const name = scrubValue(model.model) || t.chatModelUnconfigured;
            const configured = !!model.model && !!model.base_url && (model.id !== LEGACY_CHAT_MODEL_ID || model.has_api_key);
            return (
              <li className="model-row" key={model.id}>
                <div className="model-identity">
                  <strong>{name}</strong>
                  <small>{scrubValue(model.base_url)}</small>
                  <div className="model-badges">
                    {model.is_default && <span className="badge">{t.chatModelDefault}</span>}
                    <span className="badge">{model.pricing === "free" ? t.chatModelFree : t.chatModelPaid}</span>
                    <span className="badge">{model.size === "large" ? t.chatModelLarge : t.chatModelSmall}</span>
                    <span className={`badge ${model.has_api_key && !model.encrypted ? "warning" : ""}`}>
                      {!model.has_api_key ? t.endpointNoKey : model.encrypted ? t.protected : t.plaintext}
                    </span>
                  </div>
                </div>
                <div className="model-actions">
                  <button aria-label={`${t.modelTest} · ${name}`} disabled={disabled || dirty || !configured} onClick={() => onTest(model.id)}>
                    {t.modelTest}
                  </button>
                  <button aria-label={`${t.chatModelEdit} · ${name}`} disabled={disabled || dirty} onClick={() => edit(model)}>
                    {t.chatModelEdit}
                  </button>
                  {!model.is_default && (
                    <>
                      <button aria-label={`${t.chatModelSetDefault} · ${name}`} disabled={disabled || dirty || !configured}
                        onClick={() => void write("chat_model_set_default", { id: model.id, revision: view.revision }, t.chatModelDefaultSaved)}>
                        {t.chatModelSetDefault}
                      </button>
                      <button aria-label={`${t.chatModelRemove} · ${name}`} disabled={disabled || dirty} onClick={() => void remove(model)}>
                        {t.chatModelRemove}
                      </button>
                    </>
                  )}
                </div>
              </li>
            );
          })}
        </ul>
      )}
      {feedback && <p className={`status ${feedback.error ? "error" : ""}`} role={feedback.error ? "alert" : "status"}>{feedback.text}</p>}
      {draft && (
        <form className="model-form" onSubmit={save} noValidate aria-labelledby="chat-model-form-title">
          <h3 id="chat-model-form-title">{draft.baseline ? t.chatModelEditTitle : t.chatModelAdd}</h3>
          <fieldset disabled={disabled}>
            <label htmlFor="chat-model-name">{t.model}</label>
            <input id="chat-model-name" value={draft.fields.model} autoComplete="off" spellCheck={false}
              onChange={(event) => updateField("model", event.target.value)} />
            <label htmlFor="chat-model-base-url">{t.baseUrl}</label>
            <input id="chat-model-base-url" type="url" value={draft.fields.base_url} autoComplete="off" spellCheck={false}
              onChange={(event) => updateField("base_url", event.target.value)} />
            <label htmlFor="chat-model-api-key">{t.key}</label>
            <input id="chat-model-api-key" type="password" value={draft.apiKey} autoComplete="new-password" spellCheck={false}
              aria-describedby="chat-model-key-help"
              onChange={(event) => { setDraft({ ...draft, apiKey: event.target.value }); setNotice(undefined); }} />
            <small id="chat-model-key-help">{draft.baseline?.has_api_key ? t.keySaved : draft.id === LEGACY_CHAT_MODEL_ID ? t.keyNew : t.chatModelKeyHelp}</small>
            <div className="model-fields">
              <div>
                <label htmlFor="chat-model-pricing">{t.chatModelPricing}</label>
                <select id="chat-model-pricing" value={draft.fields.pricing}
                  onChange={(event) => updateField("pricing", event.target.value as ModelFields["pricing"])}>
                  <option value="free">{t.chatModelFree}</option>
                  <option value="paid">{t.chatModelPaid}</option>
                </select>
              </div>
              <div>
                <label htmlFor="chat-model-size">{t.chatModelSize}</label>
                <select id="chat-model-size" value={draft.fields.size}
                  onChange={(event) => updateField("size", event.target.value as ModelFields["size"])}>
                  <option value="small">{t.chatModelSmall}</option>
                  <option value="large">{t.chatModelLarge}</option>
                </select>
              </div>
            </div>
            <label className="toggle-row">
              <span><strong>{t.encrypt}</strong><small>{t.encryptHelp}</small></span>
              <input type="checkbox" role="switch" checked={draft.fields.encrypted} onChange={async (event) => {
                const enabled = event.target.checked;
                if (enabled || await confirm(t.plainPrompt)) updateField("encrypted", enabled);
              }} />
            </label>
          </fieldset>
          <div className="model-actions">
            {stale && (
              <button type="button" disabled={disabled} onClick={keepEdits}>
                {draft.baseline && !view?.models.some(({ id }) => id === draft.id) ? t.chatModelSaveAsNew : t.chatModelKeepDraft}
              </button>
            )}
            <button type="submit" className="primary" disabled={disabled || !view || !dirty || stale}>
              {writing ? t.saving : t.chatModelSave}
            </button>
            <button type="button" disabled={disabled} onClick={async () => {
              if (!dirty || await confirm(t.dirtyPrompt)) { setDraft(null); setNotice(undefined); }
            }}>{t.cancel}</button>
          </div>
        </form>
      )}
    </section>
  );
}
