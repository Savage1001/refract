use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::PathBuf};
use windows::{
    Win32::{
        Foundation::{ERROR_CANCELLED, HWND},
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoTaskMemFree, CoUninitialize,
        },
        UI::Shell::{
            Common::COMDLG_FILTERSPEC, FileSaveDialog, IFileSaveDialog, SIGDN_FILESYSPATH,
        },
    },
    core::{HRESULT, HSTRING, Result, w},
};

#[derive(Clone, Copy)]
pub(super) enum FileType {
    Zip,
    Pdf,
}

pub(super) fn prompt(
    owner: windows_sys::Win32::Foundation::HWND,
    suggested_name: &str,
    kind: FileType,
) -> impl Future<Output = std::result::Result<Option<PathBuf>, String>> + use<> {
    let (sender, receiver) = async_channel::bounded(1);
    let owner = owner as isize;
    let suggested_name = suggested_name.to_owned();
    // Keep GPUI's message pump responsive while the native modal dialog is open.
    let thread = std::thread::Builder::new()
        .name("refract-save-dialog".into())
        .spawn(move || {
            let result = save_file(HWND(owner as *mut _), &suggested_name, kind);
            let _ = sender.try_send(result);
        });
    async move {
        thread.map_err(|error| error.to_string())?;
        receiver
            .recv()
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())
    }
}

fn save_file(owner: HWND, suggested_name: &str, kind: FileType) -> Result<Option<PathBuf>> {
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? };
    let result = show_save_dialog(owner, suggested_name, kind);
    unsafe { CoUninitialize() };
    result
}

fn show_save_dialog(owner: HWND, suggested_name: &str, kind: FileType) -> Result<Option<PathBuf>> {
    // The dialog and result are used on the COM apartment that created them.
    unsafe {
        let dialog: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
        let (name, spec, extension) = match kind {
            FileType::Zip => (w!("ZIP archive (*.zip)"), w!("*.zip"), w!("zip")),
            FileType::Pdf => (w!("PDF document (*.pdf)"), w!("*.pdf"), w!("pdf")),
        };
        dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
            pszName: name,
            pszSpec: spec,
        }])?;
        dialog.SetDefaultExtension(extension)?;
        dialog.SetFileName(&HSTRING::from(suggested_name))?;
        if let Err(error) = dialog.Show(Some(owner)) {
            if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(error);
        }
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let name = OsString::from_wide(path.as_wide());
        CoTaskMemFree(Some(path.0.cast()));
        Ok(Some(PathBuf::from(name)))
    }
}
