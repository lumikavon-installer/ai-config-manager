use super::{blocking, error, Core, Sync};
use ai_config_core::{
    model_test::ModelTestResult,
    sync::{BackupTarget, SyncView},
    ChatModelList, EndpointKind, Error, SaveChatModelRequest,
};
use serde::Deserialize;
use tauri::{
    ipc::{CommandArg, CommandItem, InvokeError},
    AppHandle, Emitter, Runtime, State,
};

// Read only the named IPC argument. Serde errors can include submitted values.
pub(super) struct SensitiveCommandArg<T>(T);

impl<'de, R: Runtime, T: Deserialize<'de>> CommandArg<'de, R> for SensitiveCommandArg<T> {
    fn from_command(command: CommandItem<'de, R>) -> Result<Self, InvokeError> {
        T::deserialize(command).map(Self).map_err(|_| {
            error(
                "INVALID_ARGUMENT",
                "The configuration request is malformed.",
            )
            .into()
        })
    }
}

#[tauri::command]
pub(super) async fn chat_models(store: State<'_, Core>) -> Result<ChatModelList, Error> {
    let store = store.inner().clone();
    blocking(move || store.chat_models()).await
}

#[tauri::command]
pub(super) async fn chat_model_save(
    store: State<'_, Core>,
    request: SensitiveCommandArg<SaveChatModelRequest>,
) -> Result<ChatModelList, Error> {
    let store = store.inner().clone();
    blocking(move || store.save_chat_model(request.0, "desktop")).await
}

#[tauri::command]
pub(super) async fn chat_model_remove(
    store: State<'_, Core>,
    id: SensitiveCommandArg<String>,
    revision: SensitiveCommandArg<String>,
) -> Result<ChatModelList, Error> {
    let store = store.inner().clone();
    blocking(move || store.remove_chat_model(&id.0, &revision.0, "desktop")).await
}

#[tauri::command]
pub(super) async fn chat_model_set_default(
    store: State<'_, Core>,
    id: SensitiveCommandArg<String>,
    revision: SensitiveCommandArg<String>,
) -> Result<ChatModelList, Error> {
    let store = store.inner().clone();
    blocking(move || store.set_default_chat_model(&id.0, &revision.0, "desktop")).await
}

#[tauri::command]
pub(super) async fn model_test(
    store: State<'_, Core>,
    endpoint: SensitiveCommandArg<EndpointKind>,
    chat_id: SensitiveCommandArg<Option<String>>,
    voice_consent: SensitiveCommandArg<Option<bool>>,
) -> Result<ModelTestResult, Error> {
    let store = store.inner().clone();
    blocking(move || {
        store.test_model_with_consent(
            endpoint.0,
            chat_id.0.as_deref(),
            voice_consent.0.unwrap_or(false),
        )
    })
    .await
}

#[tauri::command]
pub(super) async fn model_test_all(
    store: State<'_, Core>,
    voice_consent: SensitiveCommandArg<Option<bool>>,
) -> Result<Vec<ModelTestResult>, Error> {
    let store = store.inner().clone();
    blocking(move || store.test_all_models_with_consent(voice_consent.0.unwrap_or(false))).await
}

#[tauri::command]
pub(super) async fn sync_save_backup_targets(
    app: AppHandle,
    sync: State<'_, Sync>,
    targets: SensitiveCommandArg<Vec<BackupTarget>>,
    encryption_secret: SensitiveCommandArg<Option<String>>,
) -> Result<SyncView, Error> {
    let sync = sync.inner().clone();
    blocking(move || {
        let view = sync.save_backup_targets(targets.0, encryption_secret.0)?;
        let _ = app.emit("sync-changed", ());
        Ok(view)
    })
    .await
}
