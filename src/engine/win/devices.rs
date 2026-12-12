//! Dispositivos en Windows: todavía sin enumerar (llega con la captura).
//!
//! La interfaz ve la misma API que en macOS; las listas salen vacías hasta que
//! existan Windows.Graphics.Capture (pantallas y ventanas) y Media Foundation
//! o WASAPI (cámaras y micrófonos).

use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    /// Vacío si el sistema no lo da.
    pub uuid: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShareableContent {
    pub displays: Vec<DisplayInfo>,
    pub windows: Vec<WindowInfo>,
}

/// En Windows la captura de pantalla no pide permiso.
pub fn screen_permission() -> bool {
    true
}

pub fn request_screen_permission() -> bool {
    true
}

/// Pantallas conectadas. El `id` es el número de pantalla de Windows (1, 2…) y
/// el `uuid` el nombre del dispositivo (`\\.\DISPLAY1`), que sirve para volver
/// a encontrarla si cambia el orden.
#[cfg(windows)]
fn monitors() -> Vec<DisplayInfo> {
    use windows_capture::monitor::Monitor;
    let Ok(all) = Monitor::enumerate() else { return Vec::new() };
    all.iter()
        .enumerate()
        .map(|(i, m)| DisplayInfo {
            id: i as u32 + 1,
            uuid: m.device_name().unwrap_or_default(),
            width: m.width().unwrap_or(0),
            height: m.height().unwrap_or(0),
        })
        .collect()
}

#[cfg(not(windows))]
fn monitors() -> Vec<DisplayInfo> {
    Vec::new()
}

pub fn list_shareable() -> ShareableContent {
    ShareableContent { displays: monitors(), windows: Vec::new() }
}

pub fn display_names() -> HashMap<u32, String> {
    #[cfg(windows)]
    {
        use windows_capture::monitor::Monitor;
        let Ok(all) = Monitor::enumerate() else { return HashMap::new() };
        return all
            .iter()
            .enumerate()
            .filter_map(|(i, m)| Some((i as u32 + 1, m.name().ok()?)))
            .collect();
    }
    #[cfg(not(windows))]
    HashMap::new()
}

pub fn main_display_id() -> u32 {
    #[cfg(windows)]
    {
        use windows_capture::monitor::Monitor;
        if let Ok(primary) = Monitor::primary()
            && let Ok(name) = primary.device_name()
            && let Some(found) = monitors().into_iter().find(|d| d.uuid == name)
        {
            return found.id;
        }
    }
    1
}

/// Número de pantalla actual de una fuente: por el `uuid` si se conserva, y si no por el `id` guardado.
pub fn resolve_display(display_id: u32, uuid: Option<&str>) -> u32 {
    let all = monitors();
    uuid.filter(|u| !u.is_empty())
        .and_then(|u| all.iter().find(|d| d.uuid == u))
        .map_or(display_id, |d| d.id)
}

pub fn list_cameras() -> Vec<DeviceInfo> {
    Vec::new()
}

fn describe(device: &cpal::Device) -> Option<DeviceInfo> {
    use cpal::traits::DeviceTrait;
    Some(DeviceInfo { id: device.id().ok()?.to_string(), name: device.description().ok()?.name().to_string() })
}

pub fn list_microphones() -> Vec<DeviceInfo> {
    use cpal::traits::HostTrait;
    cpal::default_host()
        .input_devices()
        .map(|devices| devices.filter_map(|d| describe(&d)).collect())
        .unwrap_or_default()
}

pub fn default_microphone() -> Option<DeviceInfo> {
    use cpal::traits::HostTrait;
    cpal::default_host().default_input_device().and_then(|d| describe(&d))
}

pub fn name_from_unique_id(id: &str) -> Option<String> {
    list_microphones().into_iter().find(|d| d.id == id).map(|d| d.name)
}

pub fn set_hide_notifications(_on: bool) {}
