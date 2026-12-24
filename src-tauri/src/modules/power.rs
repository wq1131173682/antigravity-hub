//! Windows-only idle memory reclaim for the tray-resident app.
//!
//! While the main window is hidden the WebView2 process tree keeps its full
//! working set. On hide we ask WebView2 to suspend and drop caches
//! (MemoryUsageTargetLevel Low + TrySuspend) and trim the working sets of our
//! process tree; on show everything is resumed before the window appears.
//! All failures are non-fatal: the worst case is the pre-existing memory use.

/// Hide the window, then reclaim memory in the background.
pub fn hide_window(window: &tauri::WebviewWindow) {
    let _ = window.hide();
    #[cfg(windows)]
    {
        let window = window.clone();
        let _ = std::thread::Builder::new()
            .name("idle-reclaim".into())
            .spawn(move || suspend_webview(&window));
    }
}

/// Resume the WebView before showing so the first painted frame is live.
pub fn show_window(window: &tauri::WebviewWindow) {
    #[cfg(windows)]
    resume_webview(window);
    let _ = window.show();
    let _ = window.set_focus();
}

#[cfg(windows)]
fn suspend_webview(window: &tauri::WebviewWindow) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_19, ICoreWebView2_3, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
    };
    use windows::core::Interface;

    let _ = window.with_webview(move |platform| unsafe {
        let controller = platform.controller();
        if let Ok(webview) = controller.CoreWebView2() {
            if let Ok(webview19) = webview.cast::<ICoreWebView2_19>() {
                let _ = webview19.SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW);
            }
            if let Ok(webview3) = webview.cast::<ICoreWebView2_3>() {
                let handler = webview2_com::TrySuspendCompletedHandler::create(Box::new(
                    |result, _is_suspended| {
                        if let Err(err) = result {
                            tracing::debug!("WebView2 TrySuspend failed: {err}");
                        }
                        Ok(())
                    },
                ));
                let _ = webview3.TrySuspend(&handler);
            }
        }
        trim_process_tree_working_set();
    });
}

#[cfg(windows)]
fn resume_webview(window: &tauri::WebviewWindow) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_19, ICoreWebView2_3, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    };
    use windows::core::Interface;

    // with_webview dispatches to the main thread; block until it ran so the
    // window never becomes visible against a still-suspended renderer.
    let (tx, rx) = std::sync::mpsc::channel();
    let dispatched = window.with_webview(move |platform| unsafe {
        let controller = platform.controller();
        if let Ok(webview) = controller.CoreWebView2() {
            if let Ok(webview3) = webview.cast::<ICoreWebView2_3>() {
                let _ = webview3.Resume();
            }
            if let Ok(webview19) = webview.cast::<ICoreWebView2_19>() {
                let _ = webview19
                    .SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL);
            }
        }
        let _ = tx.send(());
    });
    if dispatched.is_ok() {
        let _ = rx.recv_timeout(std::time::Duration::from_secs(2));
    }
}

/// EmptyWorkingSet on this process and its descendants (the msedgewebview2.exe
/// tree shares our job object). Pages are paged out and fault back on demand.
#[cfg(windows)]
unsafe fn trim_process_tree_working_set() {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SET_QUOTA,
    };

    unsafe fn trim(handle: HANDLE) {
        use windows::Win32::System::ProcessStatus::EmptyWorkingSet;
        let _ = EmptyWorkingSet(handle);
    }

    let pid = GetCurrentProcessId();
    trim(GetCurrentProcess());

    let snapshot = match CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
        Ok(handle) => handle,
        Err(_) => return,
    };
    let mut children: Vec<u32> = Vec::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if Process32FirstW(snapshot, &mut entry).is_ok() {
        loop {
            if entry.th32ParentProcessID == pid {
                children.push(entry.th32ProcessID);
            }
            if Process32NextW(snapshot, &mut entry).is_err() {
                break;
            }
        }
    }
    let _ = CloseHandle(snapshot);

    for child in children {
        if let Ok(handle) = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_QUOTA,
            false,
            child,
        ) {
            trim(handle);
            let _ = CloseHandle(handle);
        }
    }
}