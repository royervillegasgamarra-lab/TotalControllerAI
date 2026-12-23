//! Asking the user, on their own screen, whether something may be done. The answer comes only from
//! here: nothing that a model says or sends counts as permission.
//!
//! While the question is open, input injected by programs is ignored and no desktop action runs, so
//! the engine cannot answer itself. No answer, no screen or no time means no.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use exo_core::task::{self, Phase};

/// Less than what clients usually wait for a call.
const PATIENCE: Duration = Duration::from_secs(50);

#[derive(Debug, Clone, Default)]
pub struct Question {
    /// What makes it need permission, in one line.
    pub why: String,
    /// Exactly what would be done.
    pub detail: String,
    pub note: Option<String>,
    /// Offers to say yes to the following ones like it as well.
    pub offer_session: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Once,
    Session,
    No,
    /// Nobody answered, or there was nowhere to ask.
    Nobody,
}

/// One question at a time in this process.
static TURN: Mutex<()> = Mutex::new(());

pub fn ask(question: &Question) -> Answer {
    let setting = std::env::var("TOTALCONTROLLER_CONFIRM").unwrap_or_default();
    // Set by the user for machines without anyone in front. There is no value that says yes.
    if setting.trim().eq_ignore_ascii_case("deny") {
        return Answer::Nobody;
    }
    let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    if task::is_cancelled() {
        return Answer::Nobody;
    }
    // The Orb already says that it waits; the label says for what.
    task::report(Phase::Waiting, question.why.as_str(), None);
    let close = Arc::new(AtomicBool::new(false));
    let shown = {
        let (question, close) = (question.clone(), close.clone());
        std::thread::spawn(move || screen::show(&question, &close))
    };
    let started = Instant::now();
    while !shown.is_finished() {
        if task::is_cancelled() || started.elapsed() > PATIENCE {
            close.store(true, Ordering::SeqCst);
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let answer = shown.join().unwrap_or(Answer::Nobody);
    if close.load(Ordering::SeqCst) {
        return Answer::Nobody;
    }
    answer
}

/// Whether any session of this user has a question open.
pub fn is_asking() -> bool {
    screen::is_asking()
}

#[cfg(not(windows))]
mod screen {
    use std::process::Command;

    use exo_core::config::find_tool_binary;

    use super::*;

    static ASKING: AtomicBool = AtomicBool::new(false);

    pub fn is_asking() -> bool {
        ASKING.load(Ordering::SeqCst)
    }

    pub fn show(question: &Question, close: &AtomicBool) -> Answer {
        let Some(zenity) = find_tool_binary(&[], &["zenity"]) else {
            return Answer::Nobody;
        };
        let mut text = format!("{}\n\n{}", question.why, question.detail);
        if let Some(note) = &question.note {
            text.push_str(&format!("\n\n{note}"));
        }
        let mut cmd = Command::new(zenity);
        cmd.args(["--question", "--default-cancel", "--no-markup"])
            .args(["--title", "TotalControllerAI necesita tu permiso"])
            .args(["--ok-label", "Permitir", "--cancel-label", "No permitir"])
            .args(["--text", &text]);
        if question.offer_session {
            cmd.args(["--extra-button", "Permitir en esta sesión"]);
        }
        let Ok(mut child) = cmd.stdout(std::process::Stdio::piped()).spawn() else {
            return Answer::Nobody;
        };
        ASKING.store(true, Ordering::SeqCst);
        while matches!(child.try_wait(), Ok(None)) {
            if close.load(Ordering::SeqCst) {
                let _ = child.kill();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        ASKING.store(false, Ordering::SeqCst);
        match child.wait_with_output() {
            Ok(out) if out.status.success() => Answer::Once,
            Ok(out) if !out.stdout.is_empty() => Answer::Session,
            _ => Answer::No,
        }
    }
}

#[cfg(windows)]
mod screen {

    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, S_OK, WPARAM};
    use windows::Win32::System::ApplicationInstallationAndServicing::{
        ACTCTXW, ActivateActCtx, CreateActCtxW, DeactivateActCtx, ReleaseActCtx,
    };
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Threading::{
        CreateMutexW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE,
    };
    use windows::Win32::UI::Controls::{
        TASKDIALOG_BUTTON, TASKDIALOGCONFIG, TASKDIALOGCONFIG_0, TD_SHIELD_ICON,
        TDF_CALLBACK_TIMER, TDF_USE_COMMAND_LINKS, TDM_CLICK_BUTTON, TDN_CREATED, TDN_TIMER,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, HHOOK, HWND_TOPMOST, IDNO, KBDLLHOOKSTRUCT, LLKHF_INJECTED, LLMHF_INJECTED,
        MSLLHOOKSTRUCT, SWP_NOMOVE, SWP_NOSIZE, SendMessageW, SetForegroundWindow, SetWindowPos,
        SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_MOUSEMOVE,
    };
    use windows::core::{BOOL, HRESULT, PCWSTR, s, w};

    use super::*;

    const MUTEX: PCWSTR = w!("Local\\TotalControllerAI-question");
    const RESOURCE_NAME_VALID: u32 = 0x8;
    const YES: i32 = 100;
    const YES_SESSION: i32 = 101;

    pub fn is_asking() -> bool {
        match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, MUTEX) } {
            Ok(handle) => {
                let _ = unsafe { CloseHandle(handle) };
                true
            }
            Err(_) => false,
        }
    }

    unsafe extern "system" fn only_real_keys(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        let injected = code >= 0
            && unsafe { &*(lp.0 as *const KBDLLHOOKSTRUCT) }
                .flags
                .contains(LLKHF_INJECTED);
        if injected {
            return LRESULT(1);
        }
        unsafe { CallNextHookEx(None, code, wp, lp) }
    }

    unsafe extern "system" fn only_real_clicks(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        let injected = code >= 0
            && wp.0 as u32 != WM_MOUSEMOVE
            && unsafe { &*(lp.0 as *const MSLLHOOKSTRUCT) }.flags & LLMHF_INJECTED != 0;
        if injected {
            return LRESULT(1);
        }
        unsafe { CallNextHookEx(None, code, wp, lp) }
    }

    unsafe extern "system" fn on_event(
        window: HWND,
        event: u32,
        _: WPARAM,
        _: LPARAM,
        data: isize,
    ) -> HRESULT {
        // `data` is the flag of `show`, which outlives the dialog.
        let close = unsafe { &*(data as *const AtomicBool) };
        if event == TDN_CREATED.0 as u32 {
            unsafe {
                let _ = SetWindowPos(
                    window,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE,
                );
                let _ = SetForegroundWindow(window);
            }
        } else if event == TDN_TIMER.0 as u32 && close.load(Ordering::SeqCst) {
            unsafe {
                SendMessageW(
                    window,
                    TDM_CLICK_BUTTON.0 as u32,
                    Some(WPARAM(IDNO.0 as usize)),
                    None,
                )
            };
        }
        S_OK
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().filter(|u| *u != 0).chain([0]).collect()
    }

    type Dialog = unsafe extern "system" fn(
        *const TASKDIALOGCONFIG,
        *mut i32,
        *mut i32,
        *mut BOOL,
    ) -> HRESULT;

    /// The current dialogs are only given to programs whose manifest asks for them. The one of
    /// `shell32.dll` does, and it can be borrowed.
    fn with_dialog<T>(run: impl FnOnce(Dialog) -> T) -> Option<T> {
        unsafe {
            let root = std::env::var("SystemRoot").ok()?;
            let source = wide(&format!("{root}\\System32\\shell32.dll"));
            let wanted = ACTCTXW {
                cbSize: size_of::<ACTCTXW>() as u32,
                dwFlags: RESOURCE_NAME_VALID,
                lpSource: PCWSTR(source.as_ptr()),
                lpResourceName: PCWSTR(124 as *const u16),
                ..Default::default()
            };
            let context = CreateActCtxW(&wanted).ok()?;
            let mut cookie = 0;
            ActivateActCtx(Some(context), &mut cookie).ok()?;
            let result = LoadLibraryW(w!("comctl32.dll"))
                .ok()
                .and_then(|lib| GetProcAddress(lib, s!("TaskDialogIndirect")))
                // The documented signature of that function.
                .map(|f| {
                    run(std::mem::transmute::<
                        unsafe extern "system" fn() -> isize,
                        Dialog,
                    >(f))
                });
            let _ = DeactivateActCtx(0, cookie);
            ReleaseActCtx(context);
            result
        }
    }

    pub fn show(question: &Question, close: &AtomicBool) -> Answer {
        let Ok(mutex) = (unsafe { CreateMutexW(None, false, MUTEX) }) else {
            return Answer::Nobody;
        };
        let module = unsafe { GetModuleHandleW(None) }.ok().map(Into::into);
        let hooks: Vec<HHOOK> = unsafe {
            [
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(only_real_keys), module, 0),
                SetWindowsHookExW(WH_MOUSE_LL, Some(only_real_clicks), module, 0),
            ]
        }
        .into_iter()
        .flatten()
        .collect();

        let title = wide("TotalControllerAI necesita tu permiso");
        let why = wide(&question.why);
        let detail: String = question.detail.chars().take(1_200).collect();
        let detail = wide(&detail);
        let note = wide(
            question
                .note
                .as_deref()
                .unwrap_or("Lo pide el asistente. Si no lo esperabas, no lo permitas."),
        );
        let labels = [
            (YES, wide("Permitir esta vez")),
            (
                YES_SESSION,
                wide(
                    "Permitir en esta sesión\nTampoco preguntaré por los comandos corrientes que sigan",
                ),
            ),
            (IDNO.0, wide("No permitir")),
        ];
        let buttons: Vec<TASKDIALOG_BUTTON> = labels
            .iter()
            .filter(|(id, _)| *id != YES_SESSION || question.offer_session)
            .map(|(id, text)| TASKDIALOG_BUTTON {
                nButtonID: *id,
                pszButtonText: PCWSTR(text.as_ptr()),
            })
            .collect();
        let config = TASKDIALOGCONFIG {
            cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
            dwFlags: TDF_CALLBACK_TIMER | TDF_USE_COMMAND_LINKS,
            pszWindowTitle: PCWSTR(title.as_ptr()),
            Anonymous1: TASKDIALOGCONFIG_0 {
                pszMainIcon: TD_SHIELD_ICON,
            },
            pszMainInstruction: PCWSTR(why.as_ptr()),
            pszContent: PCWSTR(detail.as_ptr()),
            pszFooter: PCWSTR(note.as_ptr()),
            cButtons: buttons.len() as u32,
            pButtons: buttons.as_ptr(),
            nDefaultButton: IDNO.0,
            pfCallback: Some(on_event),
            lpCallbackData: std::ptr::from_ref(close) as isize,
            ..Default::default()
        };
        let mut pressed = 0;
        // Without the hooks a program could press the button.
        let shown = if hooks.len() == 2 {
            with_dialog(|dialog| unsafe {
                dialog(
                    &config,
                    &mut pressed,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            })
        } else {
            None
        };
        for hook in hooks {
            let _ = unsafe { UnhookWindowsHookEx(hook) };
        }
        let _ = unsafe { CloseHandle(mutex) };
        match (shown, pressed) {
            (Some(result), YES) if result.is_ok() => Answer::Once,
            (Some(result), YES_SESSION) if result.is_ok() => Answer::Session,
            (Some(result), _) if result.is_ok() => Answer::No,
            _ => Answer::Nobody,
        }
    }
}
