//! The terminal pane's Tauri bridge
//! (`docs/omnix.md` 4.10's terminal section): five thin commands over `client.rs`'s terminal
//! methods, plus `terminal_events`, which spawns the same "read SSE on its
//! own thread, forward as a Tauri event" pattern `events.rs::spawn` already
//! uses for a session's own stream, since a terminal's output outlives one
//! command call the same way a turn's does.

use std::io::BufReader;

use serde_json::{Value, json};
use tauri::{AppHandle, Emitter, State};

use crate::client::Client;
use crate::commands::blocking;
use crate::events::next_event;
use crate::state::AppState;

#[tauri::command]
pub async fn terminal_open(state: State<'_, AppState>, id: String) -> Result<Value, String> {
    blocking(&state, move |c| c.open_terminal(&id)).await
}

#[tauri::command]
pub async fn terminal_input(
    state: State<'_, AppState>,
    app_key: String,
    id: String,
    data: String,
) -> Result<(), String> {
    // Keystrokes into a shell: the app's own key only (`desk::Gate`).
    state.gate.check(&app_key)?;
    blocking(&state, move |c| c.terminal_input(&id, &data)).await
}

#[tauri::command]
pub async fn terminal_resize(
    state: State<'_, AppState>,
    id: String,
    cols: u16,
    rows: u16,
) -> Result<(), String> {
    blocking(&state, move |c| c.terminal_resize(&id, cols, rows)).await
}

#[tauri::command]
pub async fn terminal_close(state: State<'_, AppState>, id: String) -> Result<(), String> {
    blocking(&state, move |c| c.terminal_close(&id)).await
}

/// Opens `id`'s SSE output stream on its own thread; the bytes themselves
/// arrive at the webview as `omnix://terminal` (`{id, type, data}`), not as
/// this command's return value, the same split `events(id)` already makes
/// for a session's own stream.
#[tauri::command]
pub async fn terminal_events(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    let client = state.client()?;
    spawn(app, client, id);
    Ok(())
}

fn spawn(app: AppHandle, client: Client, terminal_id: String) {
    std::thread::spawn(move || {
        let resp = match client.open_terminal_events(&terminal_id) {
            Ok(resp) => resp,
            Err(err) => {
                let _ = app.emit(
                    "omnix://terminal",
                    json!({"id": terminal_id, "type": "error", "data": {"message": err.to_string()}}),
                );
                return;
            }
        };
        let mut reader = BufReader::new(resp);
        loop {
            match next_event(&mut reader) {
                Ok(Some(event)) => {
                    let data: Value = serde_json::from_str(&event.data).unwrap_or(Value::Null);
                    let _ = app.emit(
                        "omnix://terminal",
                        json!({"id": terminal_id, "type": event.event, "data": data}),
                    );
                    if event.event == "closed" {
                        break;
                    }
                }
                Ok(None) => break,
                Err(_) => break,
            }
        }
    });
}
