//! Progress on Arke's taskbar buttons, as File Explorer shows its copies there: a green bar while
//! files are copied, moved or deleted, a moving one while Windows is still counting, yellow while
//! the queue is paused, and red when an operation failed, until its error is seen in the progress
//! list. Every Arke window's button shows it, since a job keeps going whichever window is open.

use std::cell::RefCell;
use std::collections::HashMap;

use gpui::App;
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Shell::{
    ITaskbarList3, TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED,
    TBPFLAG, TaskbarList,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow, GetWindowLongPtrW, GetWindowThreadProcessId,
    IsWindowVisible, WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;

use crate::op_center::{Job, OpCenter};

/// Steps of the bar: fine enough to move smoothly, coarse enough not to redraw the taskbar for
/// every byte.
const STEPS: u64 = 1000;

/// What the taskbar buttons show.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Progress {
    /// Nothing running.
    None,
    /// Running, total still unknown: the moving bar.
    Counting,
    /// Running (green), done so far out of [`STEPS`].
    Normal(u64),
    /// Paused queue (yellow).
    Paused(u64),
    /// An operation failed and its error hasn't been seen (red).
    Error(u64),
}

/// The progress for `jobs`: the running ones' average, as the progress ring has it (a queued job
/// counts as not started), yellow while `paused`, red while a failure is `failed_unseen`.
pub(crate) fn progress_of(jobs: &[Job], paused: bool, failed_unseen: bool) -> Progress {
    let running: Vec<&Job> = jobs.iter().filter(|job| job.running()).collect();
    let fraction = |job: &&Job| {
        if job.queued() {
            Some(0.)
        } else {
            job.fraction()
        }
    };
    let overall = running
        .iter()
        .map(fraction)
        .sum::<Option<f32>>()
        .map(|sum| sum / running.len().max(1) as f32);
    let steps = |f: f32| (f64::from(f.clamp(0., 1.)) * STEPS as f64).round() as u64;
    if failed_unseen {
        // Nothing left running: a full red bar, like File Explorer's while its error is shown.
        return Progress::Error(if running.is_empty() {
            STEPS
        } else {
            overall.map_or(STEPS, steps)
        });
    }
    if running.is_empty() {
        return Progress::None;
    }
    if paused {
        return Progress::Paused(overall.map_or(0, steps));
    }
    overall.map_or(Progress::Counting, |f| Progress::Normal(steps(f)))
}

thread_local! {
    /// The taskbar's interface (made on first use) and what each button shows now.
    static TASKBAR: RefCell<Option<ITaskbarList3>> = const { RefCell::new(None) };
    static SHOWN: RefCell<HashMap<isize, Progress>> = RefCell::new(HashMap::new());
}

/// Shows the current progress (`OpCenter`, the queue) on every Arke taskbar button. UI thread;
/// cheap when nothing changed.
pub(crate) fn sync(cx: &App) {
    let jobs = OpCenter::jobs(cx);
    let failed_unseen = OpCenter::unseen(cx) == Some(true);
    let progress = progress_of(jobs, crate::op_queue::paused(), failed_unseen);
    let windows = taskbar_windows();
    SHOWN.with_borrow_mut(|shown| {
        shown.retain(|hwnd, _| windows.contains(hwnd));
        for hwnd in windows {
            if shown.get(&hwnd) != Some(&progress) && show(HWND(hwnd as _), progress) {
                shown.insert(hwnd, progress);
            }
        }
    });
}

/// Sets one button; `false` if the taskbar couldn't be reached (tried again next time).
fn show(hwnd: HWND, progress: Progress) -> bool {
    TASKBAR.with_borrow_mut(|taskbar| {
        if taskbar.is_none() {
            // SAFETY: the UI thread has COM initialized (GPUI's OLE drag and drop needs it).
            let made: windows::core::Result<ITaskbarList3> =
                unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER) };
            // SAFETY: HrInit must be called once before the other methods.
            *taskbar = made.ok().filter(|list| unsafe { list.HrInit() }.is_ok());
        }
        let Some(list) = taskbar.as_ref() else {
            return false;
        };
        let (state, value): (TBPFLAG, Option<u64>) = match progress {
            Progress::None => (TBPF_NOPROGRESS, None),
            Progress::Counting => (TBPF_INDETERMINATE, None),
            Progress::Normal(v) => (TBPF_NORMAL, Some(v)),
            Progress::Paused(v) => (TBPF_PAUSED, Some(v)),
            Progress::Error(v) => (TBPF_ERROR, Some(v)),
        };
        // SAFETY: hwnd is a live top-level window of this process (just enumerated).
        unsafe {
            // The value first: setting it switches an empty or moving bar to normal.
            if let Some(v) = value {
                let _ = list.SetProgressValue(hwnd, v, STEPS);
            }
            list.SetProgressState(hwnd, state).is_ok()
        }
    })
}

/// Arke's windows that have a taskbar button: visible, top-level, not owned (menus and popups
/// are) and not tool windows.
fn taskbar_windows() -> Vec<isize> {
    unsafe extern "system" fn each(hwnd: HWND, found: LPARAM) -> BOOL {
        let mut pid = 0u32;
        // SAFETY: hwnd comes from EnumWindows; pid is a valid out pointer.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
        // SAFETY: plain queries on a window handle from EnumWindows.
        let has_button = pid == std::process::id()
            && unsafe { IsWindowVisible(hwnd) }.as_bool()
            && unsafe { GetWindow(hwnd, GW_OWNER) }.is_err()
            && unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) }
                & isize::try_from(WS_EX_TOOLWINDOW.0).unwrap_or(0)
                == 0;
        if has_button {
            // SAFETY: found is the Vec passed to EnumWindows below, alive for the whole call.
            unsafe { (*(found.0 as *mut Vec<isize>)).push(hwnd.0 as isize) };
        }
        true.into()
    }
    let mut found: Vec<isize> = Vec::new();
    // SAFETY: the callback only runs during this call, while `found` lives.
    let _ = unsafe { EnumWindows(Some(each), LPARAM(&raw mut found as isize)) };
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_running_shows_nothing() {
        assert_eq!(progress_of(&[], false, false), Progress::None);
        assert_eq!(
            progress_of(&[], true, false),
            Progress::None,
            "a paused empty queue"
        );
    }

    #[test]
    fn an_unseen_failure_is_a_full_red_bar_once_nothing_runs() {
        assert_eq!(progress_of(&[], false, true), Progress::Error(STEPS));
        assert_eq!(progress_of(&[], true, true), Progress::Error(STEPS));
    }

    /// Opens a window (not activated) and steps its taskbar button through every state, three
    /// seconds each, to look at: `cargo test -p arke-app -- --ignored taskbar_states_on_screen`.
    #[test]
    #[ignore = "shows a window on the taskbar"]
    fn taskbar_states_on_screen() {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
            SW_SHOWNOACTIVATE, ShowWindow, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW,
        };
        use windows::core::w;
        // SAFETY: a plain window on this thread, pumped below and destroyed at the end.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("Arke taskbar test"),
                WS_OVERLAPPEDWINDOW,
                -32000,
                -32000,
                300,
                200,
                None,
                None,
                None,
                None,
            )
            .expect("window");
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            assert!(
                taskbar_windows().contains(&(hwnd.0 as isize)),
                "found as a button"
            );
            let states = [
                Progress::Counting,
                Progress::Normal(400),
                Progress::Paused(600),
                Progress::Error(STEPS),
                Progress::None,
            ];
            for state in states {
                assert!(show(hwnd, state), "{state:?}");
                let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
                while std::time::Instant::now() < until {
                    let mut msg = MSG::default();
                    while PeekMessageW(&raw mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&raw const msg);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
            let _ = DestroyWindow(hwnd);
        }
    }
}
