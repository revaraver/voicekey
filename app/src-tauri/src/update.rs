//! 应用内更新：定制版已彻底禁用官方自动更新，防止误触覆盖
use serde_json::{json, Value};
use tauri::{AppHandle, Runtime};

pub fn status() -> Value {
    json!({ "state": "latest" })
}

pub fn available() -> Option<String> {
    None
}

pub fn downloading() -> bool {
    false
}

pub fn schedule<R: Runtime>(_app: &AppHandle<R>) {}

pub fn check<R: Runtime>(_app: &AppHandle<R>, _manual: bool) {}

pub fn install<R: Runtime>(_app: &AppHandle<R>) {}
