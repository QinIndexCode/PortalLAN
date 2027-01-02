//! Windows remote-control input executor using `SendInput` via `windows-sys`.
//! `unsafe` is limited to the Win32 FFI call sites below.

use portallan_core::remote::RemoteInputExecutor;
use portallan_proto::message::{
    PointerButtonAction, RemoteCommand, RemoteControlCaps, RemoteErrorCode, RemotePointerMsg,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows_sys::Win32::Foundation::{LPARAM, WPARAM};
use windows_sys::Win32::System::Shutdown::LockWorkStation;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, VIRTUAL_KEY, VK_ESCAPE, VK_F11, VK_MEDIA_NEXT_TRACK,
    VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK, VK_NEXT, VK_PRIOR, VK_RETURN, VK_SPACE,
    VK_VOLUME_DOWN, VK_VOLUME_MUTE, VK_VOLUME_UP,
};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, HWND_BROADCAST, SC_MONITORPOWER, SMTO_ABORTIFHUNG, WM_SYSCOMMAND,
};

const MAX_RELEASE_RETRY_ATTEMPTS: u32 = 40;

#[derive(Default)]
struct HeldState {
    left_down: bool,
    generation: u64,
    retry_generation: Option<u64>,
}

pub struct WindowsRemoteExecutor {
    held: Arc<Mutex<HeldState>>,
}

impl Default for WindowsRemoteExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsRemoteExecutor {
    pub fn new() -> Self {
        Self {
            held: Arc::new(Mutex::new(HeldState::default())),
        }
    }

    /// Schedules a bounded background retry for a held button release blocked by UIPI/lock screen.
    fn schedule_release_retry(&self, generation: u64) {
        let weak = Arc::downgrade(&self.held);
        let spawned = std::thread::Builder::new()
            .name("portallan-remote-release".into())
            .spawn(move || {
                for _ in 0..MAX_RELEASE_RETRY_ATTEMPTS {
                    std::thread::sleep(Duration::from_millis(250));
                    let Some(held) = weak.upgrade() else { return };
                    let done = {
                        let mut st = held.lock().unwrap_or_else(|e| e.into_inner());
                        if !st.left_down || st.generation != generation {
                            if st.retry_generation == Some(generation) {
                                st.retry_generation = None;
                            }
                            true
                        } else {
                            match send_single_mouse(0, 0, 0, MOUSEEVENTF_LEFTUP) {
                                Ok(()) => {
                                    st.left_down = false;
                                    if st.retry_generation == Some(generation) {
                                        st.retry_generation = None;
                                    }
                                    true
                                }
                                Err(_) => false,
                            }
                        }
                    };
                    if done {
                        return;
                    }
                }
                if let Some(held) = weak.upgrade() {
                    let mut st = held.lock().unwrap_or_else(|e| e.into_inner());
                    if st.retry_generation == Some(generation) {
                        st.retry_generation = None;
                    }
                    if st.left_down && st.generation == generation {
                        eprintln!(
                            "PortalLAN remote input: giving up release retry after {MAX_RELEASE_RETRY_ATTEMPTS} attempts (generation={generation})"
                        );
                    }
                }
            });
        if let Err(e) = spawned {
            let mut st = self.held.lock().unwrap_or_else(|e| e.into_inner());
            if st.retry_generation == Some(generation) {
                st.retry_generation = None;
            }
            eprintln!("PortalLAN remote input: failed to spawn release retry thread: {e}");
        }
    }
}

impl Drop for WindowsRemoteExecutor {
    fn drop(&mut self) {
        self.release_all_held();
    }
}

/// Maps a whitelisted command to its virtual key. `None` for power commands handled separately.
fn command_to_vk(cmd: RemoteCommand) -> Option<VIRTUAL_KEY> {
    match cmd {
        RemoteCommand::MediaPlayPause => Some(VK_MEDIA_PLAY_PAUSE),
        RemoteCommand::MediaNext => Some(VK_MEDIA_NEXT_TRACK),
        RemoteCommand::MediaPrev => Some(VK_MEDIA_PREV_TRACK),
        RemoteCommand::VolumeMute => Some(VK_VOLUME_MUTE),
        RemoteCommand::VolumeUp => Some(VK_VOLUME_UP),
        RemoteCommand::VolumeDown => Some(VK_VOLUME_DOWN),
        RemoteCommand::SlidePrev => Some(VK_PRIOR),
        RemoteCommand::SlideNext => Some(VK_NEXT),
        RemoteCommand::KeyEsc => Some(VK_ESCAPE),
        RemoteCommand::KeySpace => Some(VK_SPACE),
        RemoteCommand::KeyEnter => Some(VK_RETURN),
        RemoteCommand::KeyFullscreen => Some(VK_F11),
        RemoteCommand::ScreenOff | RemoteCommand::LockWorkStation => None,
    }
}

fn key_needs_extended(vk: VIRTUAL_KEY) -> bool {
    matches!(
        vk,
        VK_MEDIA_PLAY_PAUSE
            | VK_MEDIA_NEXT_TRACK
            | VK_MEDIA_PREV_TRACK
            | VK_VOLUME_MUTE
            | VK_VOLUME_UP
            | VK_VOLUME_DOWN
            | VK_PRIOR
            | VK_NEXT
    )
}

fn keyboard_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
    let mut flags = 0u32;
    if key_needs_extended(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn mouse_input(dx: i32, dy: i32, mouse_data: i32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send_inputs(inputs: &[INPUT]) -> u32 {
    // SAFETY: `inputs` is a valid slice of initialized INPUT structs; cbsize matches the struct.
    unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) }
}

fn send_key(vk: VIRTUAL_KEY) -> Result<(), RemoteErrorCode> {
    let inputs = [keyboard_input(vk, false), keyboard_input(vk, true)];
    match send_inputs(&inputs) {
        2 => Ok(()),
        1 => {
            // Partial injection left KEYDOWN without KEYUP; compensate before reporting failure.
            if send_inputs(&[keyboard_input(vk, true)]) != 1 {
                eprintln!("PortalLAN remote input: failed to compensate partial key down for vk={vk}");
            }
            Err(RemoteErrorCode::UiPrivilegeBlocked)
        }
        _ => Err(RemoteErrorCode::UiPrivilegeBlocked),
    }
}

fn send_single_mouse(dx: i32, dy: i32, mouse_data: i32, flags: u32) -> Result<(), RemoteErrorCode> {
    let input = mouse_input(dx, dy, mouse_data, flags);
    if send_inputs(&[input]) == 1 {
        Ok(())
    } else {
        Err(RemoteErrorCode::UiPrivilegeBlocked)
    }
}

fn send_click(down_flag: u32, up_flag: u32) -> Result<(), RemoteErrorCode> {
    let inputs = [
        mouse_input(0, 0, 0, down_flag),
        mouse_input(0, 0, 0, up_flag),
    ];
    match send_inputs(&inputs) {
        2 => Ok(()),
        1 => {
            // Partial click injected DOWN without UP; release the button before failing.
            if send_single_mouse(0, 0, 0, up_flag).is_err() {
                eprintln!("PortalLAN remote input: failed to compensate partial click (up_flag={up_flag})");
            }
            Err(RemoteErrorCode::UiPrivilegeBlocked)
        }
        _ => Err(RemoteErrorCode::UiPrivilegeBlocked),
    }
}

fn screen_off() -> Result<(), RemoteErrorCode> {
    let mut result: usize = 0;
    // SAFETY: HWND_BROADCAST accepts WM_SYSCOMMAND/SC_MONITORPOWER; SendMessageTimeoutW is
    // bounded (1000 ms) so a hung top-level window cannot block the caller indefinitely.
    let ok = unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST as HWND,
            WM_SYSCOMMAND,
            SC_MONITORPOWER as WPARAM,
            2 as LPARAM,
            SMTO_ABORTIFHUNG,
            1000,
            &mut result,
        )
    };
    if ok == 0 {
        Err(RemoteErrorCode::PlatformError)
    } else {
        Ok(())
    }
}

fn lock_work_station() -> Result<(), RemoteErrorCode> {
    // SAFETY: no pointers are passed; LockWorkStation() is safe to call from a worker thread.
    let ok = unsafe { LockWorkStation() };
    if ok == 0 {
        Err(RemoteErrorCode::PlatformError)
    } else {
        Ok(())
    }
}

impl RemoteInputExecutor for WindowsRemoteExecutor {
    fn capabilities(&self) -> RemoteControlCaps {
        RemoteControlCaps {
            media: true,
            presentation: true,
            power: true,
            pointer: true,
            text_input: false,
        }
    }

    fn execute_cmd(&self, cmd: RemoteCommand) -> Result<(), RemoteErrorCode> {
        match cmd {
            RemoteCommand::ScreenOff => screen_off(),
            RemoteCommand::LockWorkStation => lock_work_station(),
            other => {
                let vk = command_to_vk(other).ok_or(RemoteErrorCode::NotSupported)?;
                send_key(vk)
            }
        }
    }

    fn apply_pointer(&self, event: RemotePointerMsg) -> Result<(), RemoteErrorCode> {
        let ev = event.clamped();
        if ev.dx != 0 || ev.dy != 0 {
            send_single_mouse(ev.dx as i32, ev.dy as i32, 0, MOUSEEVENTF_MOVE)?;
        }
        if ev.scroll_y != 0 {
            send_single_mouse(
                0,
                0,
                ev.scroll_y as i32,
                MOUSEEVENTF_WHEEL,
            )?;
        }
        if ev.scroll_x != 0 {
            send_single_mouse(
                0,
                0,
                ev.scroll_x as i32,
                MOUSEEVENTF_HWHEEL,
            )?;
        }
        match ev.button {
            None => Ok(()),
            Some(PointerButtonAction::LeftDown) => {
                // Hold the same mutex as release_all_held across injection + state update.
                let mut st = self.held.lock().unwrap_or_else(|e| e.into_inner());
                send_single_mouse(0, 0, 0, MOUSEEVENTF_LEFTDOWN)?;
                st.left_down = true;
                st.generation = st.generation.wrapping_add(1);
                Ok(())
            }
            Some(PointerButtonAction::LeftUp) => {
                let mut st = self.held.lock().unwrap_or_else(|e| e.into_inner());
                send_single_mouse(0, 0, 0, MOUSEEVENTF_LEFTUP)?;
                st.left_down = false;
                Ok(())
            }
            Some(PointerButtonAction::LeftClick) => {
                let _st = self.held.lock().unwrap_or_else(|e| e.into_inner());
                send_click(MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
            }
            Some(PointerButtonAction::RightClick) => {
                let _st = self.held.lock().unwrap_or_else(|e| e.into_inner());
                send_click(MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
            }
            Some(PointerButtonAction::MiddleClick) => {
                let _st = self.held.lock().unwrap_or_else(|e| e.into_inner());
                send_click(MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP)
            }
            Some(PointerButtonAction::ReleaseAll) => {
                self.release_all_held();
                Ok(())
            }
        }
    }

    fn release_all_held(&self) {
        let mut retry_generation = None;
        {
            let mut st = self.held.lock().unwrap_or_else(|e| e.into_inner());
            if st.left_down {
                match send_single_mouse(0, 0, 0, MOUSEEVENTF_LEFTUP) {
                    Ok(()) => {
                        st.left_down = false;
                    }
                    Err(e) => {
                        eprintln!(
                            "PortalLAN remote input: failed to release mouse left button: {e:?}; scheduling retry"
                        );
                        if st.retry_generation != Some(st.generation) {
                            st.retry_generation = Some(st.generation);
                            retry_generation = Some(st.generation);
                        }
                    }
                }
            }
        }
        if let Some(generation) = retry_generation {
            self.schedule_release_retry(generation);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitelisted_commands_map_to_fixed_virtual_keys() {
        assert_eq!(command_to_vk(RemoteCommand::MediaPlayPause), Some(VK_MEDIA_PLAY_PAUSE));
        assert_eq!(command_to_vk(RemoteCommand::MediaNext), Some(VK_MEDIA_NEXT_TRACK));
        assert_eq!(command_to_vk(RemoteCommand::MediaPrev), Some(VK_MEDIA_PREV_TRACK));
        assert_eq!(command_to_vk(RemoteCommand::VolumeMute), Some(VK_VOLUME_MUTE));
        assert_eq!(command_to_vk(RemoteCommand::VolumeUp), Some(VK_VOLUME_UP));
        assert_eq!(command_to_vk(RemoteCommand::VolumeDown), Some(VK_VOLUME_DOWN));
        assert_eq!(command_to_vk(RemoteCommand::SlidePrev), Some(VK_PRIOR));
        assert_eq!(command_to_vk(RemoteCommand::SlideNext), Some(VK_NEXT));
        assert_eq!(command_to_vk(RemoteCommand::KeyEsc), Some(VK_ESCAPE));
        assert_eq!(command_to_vk(RemoteCommand::KeySpace), Some(VK_SPACE));
        assert_eq!(command_to_vk(RemoteCommand::KeyEnter), Some(VK_RETURN));
        assert_eq!(command_to_vk(RemoteCommand::KeyFullscreen), Some(VK_F11));
        assert_eq!(command_to_vk(RemoteCommand::ScreenOff), None);
        assert_eq!(command_to_vk(RemoteCommand::LockWorkStation), None);
    }

    #[test]
    fn capabilities_advertise_input_but_not_text() {
        let exec = WindowsRemoteExecutor::new();
        let caps = exec.capabilities();
        assert!(caps.media && caps.presentation && caps.power && caps.pointer);
        assert!(!caps.text_input);
        // Releasing with no held buttons is a safe no-op.
        exec.release_all_held();
    }
}
