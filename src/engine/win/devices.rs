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

pub fn list_shareable() -> ShareableContent {
    ShareableContent::default()
}

pub fn display_names() -> HashMap<u32, String> {
    HashMap::new()
}

pub fn main_display_id() -> u32 {
    0
}

pub fn list_cameras() -> Vec<DeviceInfo> {
    Vec::new()
}

pub fn list_microphones() -> Vec<DeviceInfo> {
    Vec::new()
}

pub fn default_microphone() -> Option<DeviceInfo> {
    None
}

pub fn name_from_unique_id(_id: &str) -> Option<String> {
    None
}

pub fn set_hide_notifications(_on: bool) {}
