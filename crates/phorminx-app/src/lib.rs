//! Application orchestration for Phorminx.

pub mod ai_connect;
pub mod ai_link;
pub mod ai_setup;
pub mod benchmarks;
pub mod builtin_prompts;
pub mod feedback;
pub mod feedback_status;
#[cfg(test)]
mod frontend_tests;
mod history_loader;
pub mod incremental;
pub mod integrations;
pub mod investigation_assistant;
pub mod investigation_links;
pub mod investigation_ocr;
pub mod investigations;
pub mod launcher_investigations;
pub mod launcher_messaging;
pub mod launcher_tree;
mod library_search;
pub mod lifecycle;
pub mod meeting_audio;
pub mod meeting_documents;
pub mod meeting_export;
pub mod meeting_final;
pub mod meeting_memory;
pub mod meeting_prep;
pub mod meeting_recording;
pub mod meeting_workspace;
pub mod message_arrival;
pub mod model;
pub mod model_registry;
pub mod ollama_onboarding;
pub mod ollama_recovery;
pub mod performance;
pub mod performance_runtime;
pub mod product_shell;
pub mod prompts;
pub mod reinstall;
pub mod repair;
pub mod review;
pub mod runtime;
pub mod settings;
pub mod setup_center;
pub mod setup_features;
pub mod setup_host;
pub mod tauri_contract;
#[cfg(feature = "tauri-shell")]
mod tauri_integrations;
#[cfg(feature = "tauri-shell")]
pub mod tauri_investigations;
#[cfg(feature = "tauri-shell")]
mod tauri_home;
#[cfg(feature = "tauri-shell")]
mod tauri_keep_awake;
#[cfg(feature = "tauri-shell")]
mod tauri_launcher;
#[cfg(feature = "tauri-shell")]
pub mod tauri_meeting_plans;
#[cfg(feature = "tauri-preview")]
pub mod tauri_meetings;
#[cfg(feature = "tauri-shell")]
mod tauri_messaging;
#[cfg(feature = "tauri-shell")]
pub mod tauri_reinstall;
#[cfg(feature = "tauri-shell")]
pub mod tauri_shell;
pub mod text_recovery;
pub mod ui_bridge;
pub mod update_center;
pub mod updates;
pub mod vosk_models;
