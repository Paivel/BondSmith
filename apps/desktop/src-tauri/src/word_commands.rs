//! Hands spectrum pictures to the BondSmith tab in Word (Mac).

use std::path::PathBuf;

use bondsmith_engine::word_link;
use tauri::State;

use crate::commands::DesktopState;

/// The folder of Office that the tab and BondSmith share.
fn exchange_dir() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let helper = home.join("Library/Application Scripts/com.microsoft.Word/BondSmith.applescript");
    let office = home.join("Library/Group Containers/UBF8T346G9.Office");
    (cfg!(target_os = "macos") && helper.is_file()).then(|| office.join("BondSmith"))
}

/// Asks Word to take the picture now. When macOS does not allow it, the tab takes the picture
/// when Update is pressed on it.
fn wake_word() {
    #[cfg(target_os = "macos")]
    {
        let script = "tell application \"Microsoft Word\"\nactivate\nrun VB macro macro name \"BondSmithUpdate\"\nend tell";
        let _ = std::process::Command::new("/usr/bin/osascript").args(["-e", script]).output();
    }
}

/// Copies a picture as it is; `false` when the web view should do it.
#[tauri::command(async)]
pub fn clipboard_copy_png(png_base64: String, app: tauri::AppHandle) -> Result<bool, String> {
    let png = crate::v05_dto::decode_base64(&png_base64)?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    app.run_on_main_thread(move || {
        let _ = tx.send(chem_clipboard::copy_png(&png).map_err(|e| e.to_string()));
    })
    .map_err(|e| e.to_string())?;
    rx.recv().map_err(|e| e.to_string())?
}

/// Is the BondSmith tab installed in Word?
#[tauri::command]
pub fn word_tab_installed() -> bool {
    exchange_dir().is_some()
}

/// Sends the picture to Word: in place of the one in `link`, or at the cursor. Returns the link
/// file, for the next change.
#[tauri::command(async)]
pub fn word_send_picture(
    png_base64: String,
    link: Option<String>,
    state: State<'_, DesktopState>,
) -> Result<String, String> {
    let png = crate::v05_dto::decode_base64(&png_base64)?;
    let from_word = link.is_some();
    let link = if let Some(link) = link {
        let link = crate::commands::resolve_doc_path(&link)?;
        word_link::send_back(&link, &png)?;
        link
    } else {
        let dir = exchange_dir().ok_or("The BondSmith tab is not installed in Word.")?;
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        word_link::send_new(&dir, &png)?
    };
    wake_word();
    // What came from Word is whole in the document again, so closing it here loses nothing.
    if from_word
        && let Ok(mut engine) = state.engine.lock()
        && engine.document_path.is_none()
        && engine.slots.len() == 1
    {
        engine.dirty = false;
    }
    Ok(link.to_string_lossy().into_owned())
}

/// `--word-picture <document.docx> <key> <out>`: exit code 0 when that picture has a spectrum in
/// it, and it is now in `out`.
#[must_use]
pub fn run_word_picture(args: &[String]) -> i32 {
    let [docx, key, out] = args else { return 2 };
    let picture = std::fs::read(docx)
        .map_err(|e| e.to_string())
        .and_then(|bytes| word_link::picture_from_docx(&bytes, key));
    match picture {
        Ok(Some(png)) if matches!(chem_render::extract_study_from_png(&png), Ok(Some(_))) => {
            i32::from(std::fs::write(out, png).is_err())
        }
        Ok(_) => 3,
        Err(err) => {
            eprintln!("bondsmith --word-picture: {err}");
            1
        }
    }
}
