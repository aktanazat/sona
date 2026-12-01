use crate::settings::{update_settings, ModelUnloadTimeout};
use tauri::AppHandle;

#[tauri::command]
#[specta::specta]
pub fn set_model_unload_timeout(app: AppHandle, timeout: ModelUnloadTimeout) -> Result<(), String> {
    update_settings(&app, |settings| {
        settings.model_unload_timeout = timeout;
    })?;
    Ok(())
}
